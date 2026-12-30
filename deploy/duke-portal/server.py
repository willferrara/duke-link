#!/usr/bin/env python3
"""
duke-portal — Lightweight friend landing page, binary download server,
Tauri v2 updater manifest (/api/version), and Omen server status summary (/api/status).

Security invariants:
- Binds ONLY to explicitly configured host:port pairs (DUKE_PORTAL_BIND_ADDRS).
- Refuses to bind 0.0.0.0 or :: (zero campus Wi-Fi exposure).
- Uses Python 3 standard library only (zero third-party runtime dependencies).
"""

from __future__ import annotations

import datetime
import hashlib
import html
import json
import os
import signal
import socket
import sys
import threading
import urllib.error
import urllib.request
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import parse_qs, urlparse

PORTAL_VERSION = "0.1.0"
DEFAULT_HORIZON_VERSION = "26.4.1"
DEFAULT_HORIZON_REV = "fbf1ec3"

DATA_DIR = Path(os.environ.get("DUKE_PORTAL_DATA_DIR", "/srv/duke-portal"))
RELEASES_DIR = DATA_DIR / "releases"
CONFIG_DIR = DATA_DIR / "config"
PUBLIC_BASE_URL = os.environ.get("DUKE_PORTAL_PUBLIC_URL", "https://portal.dukelink.org").rstrip("/")

OMEN_HOST = os.environ.get("DUKE_OMEN_HOST", "127.0.0.1").strip()
OMEN_STAGING_PORT = int(os.environ.get("DUKE_OMEN_STAGING_PORT", "25566"))
OMEN_LIVE_PORT = int(os.environ.get("DUKE_OMEN_LIVE_PORT", "25565"))
OMEN_STAGING_API_PORT = int(os.environ.get("DUKE_OMEN_STAGING_API_PORT", "8790"))
OMEN_STAGING_API_TOKEN = os.environ.get("DUKE_OMEN_STAGING_API_TOKEN", "").strip()


def parse_bind_addrs(raw: str) -> list[tuple[str, int]]:
    addrs: list[tuple[str, int]] = []
    for item in raw.split(","):
        cleaned = item.strip()
        if not cleaned:
            continue
        if ":" not in cleaned:
            raise ValueError(f"Invalid bind address (expected host:port): {cleaned}")
        host, port_s = cleaned.rsplit(":", 1)
        host = host.strip()
        if host in ("0.0.0.0", "::", "*", ""):
            raise ValueError(f"Refusing wildcard bind address: {cleaned}")
        port = int(port_s)
        addrs.append((host, port))
    if not addrs:
        raise ValueError("DUKE_PORTAL_BIND_ADDRS must contain at least one explicit host:port")
    return addrs


def tcp_probe(host: str, port: int, timeout: float = 1.0) -> bool:
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError:
        return False


def probe_staging_api() -> dict[str, Any]:
    url = f"http://{OMEN_HOST}:{OMEN_STAGING_API_PORT}/api/v1/status"
    headers = {"Accept": "application/json"}
    if OMEN_STAGING_API_TOKEN:
        headers["Authorization"] = f"Bearer {OMEN_STAGING_API_TOKEN}"
    req = urllib.request.Request(url, headers=headers, method="GET")
    try:
        with urllib.request.urlopen(req, timeout=1.5) as resp:
            payload = json.loads(resp.read().decode("utf-8"))
            return {"reachable": True, "http_status": resp.status, "summary": payload}
    except urllib.error.HTTPError as err:
        return {"reachable": True, "http_status": err.code, "auth_required": err.code == 401}
    except Exception as err:
        return {"reachable": False, "error": str(err)}


def read_default_ticket() -> str:
    ticket_path = CONFIG_DIR / "default-ticket.txt"
    if ticket_path.is_file():
        return ticket_path.read_text(encoding="utf-8").strip()
    return os.environ.get("DUKE_DEFAULT_INVITE_TICKET", "").strip()


def compute_sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def get_release_binary_info() -> dict[str, Any]:
    exe_path = RELEASES_DIR / "duke-link.exe"
    sha_path = RELEASES_DIR / "duke-link.exe.sha256"
    if not exe_path.is_file():
        return {"available": False, "filename": "duke-link.exe", "size_bytes": 0, "sha256": None}

    sha_value: str | None = None
    if sha_path.is_file():
        raw = sha_path.read_text(encoding="utf-8").strip()
        if raw:
            sha_value = raw.split()[0].lower()
    if not sha_value:
        sha_value = compute_sha256(exe_path)

    return {
        "available": True,
        "filename": "duke-link.exe",
        "size_bytes": exe_path.stat().st_size,
        "sha256": sha_value,
    }


def load_updater_manifest() -> dict[str, Any]:
    version_path = RELEASES_DIR / "version.json"
    if version_path.is_file():
        try:
            data = json.loads(version_path.read_text(encoding="utf-8"))
            if isinstance(data, dict) and "version" in data and "platforms" in data:
                return data
        except Exception:
            pass

    now_iso = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    return {
        "version": PORTAL_VERSION,
        "notes": (
            f"Duke Link for Horizon MC {DEFAULT_HORIZON_VERSION} ({DEFAULT_HORIZON_REV}) "
            "— self-updating 1-click launcher with BLAKE3 delta-sync and dukelink:// join."
        ),
        "pub_date": now_iso,
        "platforms": {
            "windows-x86_64": {
                "signature": "",
                "url": f"{PUBLIC_BASE_URL}/download/duke-link.exe",
            }
        },
    }


def render_landing_page(bind_addrs: list[tuple[str, int]]) -> bytes:
    rel = get_release_binary_info()
    manifest = load_updater_manifest()
    ticket = read_default_ticket()
    version = html.escape(str(manifest.get("version", PORTAL_VERSION)))
    sha_text = html.escape(rel["sha256"] or "Pending first release upload")
    size_mb = f"{rel['size_bytes'] / (1024 * 1024):.2f} MB" if rel["available"] else "Not yet uploaded"
    join_href = f"dukelink://join/{html.escape(ticket)}" if ticket else "#"
    join_btn = (
        f'<a class="btn secondary" href="{join_href}">1-Click Join (dukelink://)</a>'
        if ticket
        else '<span class="muted">Deep-link ticket will appear here once configured in default-ticket.txt.</span>'
    )
    binds_label = html.escape(", ".join(f"{h}:{p}" for h, p in bind_addrs))

    doc = f"""<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Duke Link — Horizon MC {DEFAULT_HORIZON_VERSION}</title>
  <style>
    :root {{ color-scheme: dark; }}
    body {{
      margin: 0; font-family: system-ui, -apple-system, Segoe UI, sans-serif;
      background: #0e1116; color: #e6edf3; line-height: 1.5;
      display: flex; justify-content: center; padding: 2rem 1rem;
    }}
    main {{ max-width: 720px; width: 100%; }}
    .card {{
      background: #161b22; border: 1px solid #30363d; border-radius: 12px;
      padding: 1.5rem; margin-bottom: 1rem;
    }}
    h1, h2 {{ margin-top: 0; }}
    .row {{ display: flex; gap: 0.75rem; flex-wrap: wrap; align-items: center; }}
    .btn {{
      display: inline-block; padding: 0.7rem 1.2rem; border-radius: 8px;
      text-decoration: none; font-weight: 600;
      background: #2f81f7; color: #ffffff;
    }}
    .btn.secondary {{ background: #21262d; color: #e6edf3; border: 1px solid #30363d; }}
    code {{
      background: #0d1117; padding: 0.15rem 0.4rem; border-radius: 6px;
      font-size: 0.9rem; word-break: break-all;
    }}
    .muted {{ color: #8b949e; font-size: 0.92rem; }}
    ol {{ padding-left: 1.25rem; }}
  </style>
</head>
<body>
  <main>
    <div class="card">
      <h1>Duke Link <span class="muted">v{version}</span></h1>
      <p class="muted">Self-updating 1-click friend launcher for Dukes Horizon MC {DEFAULT_HORIZON_VERSION} ({DEFAULT_HORIZON_REV}). Zero Microsoft login required.</p>
      <div class="row">
        <a class="btn" href="/download/duke-link.exe">Download duke-link.exe</a>
        {join_btn}
      </div>
      <p class="muted" style="margin-top:1rem;">
        Binary size: <strong>{size_mb}</strong><br>
        SHA-256: <code>{sha_text}</code> (<a href="/download/duke-link.exe.sha256" style="color:#58a6ff;">.sha256</a>)
      </p>
    </div>

    <div class="card">
      <h2>3-Step Install</h2>
      <ol>
        <li>Download and run <code>duke-link.exe</code> (updates automatically via <code>/api/version</code>).</li>
        <li>Enter your Minecraft username (3–16 characters, no Microsoft account needed).</li>
        <li>Click <strong>Sync &amp; Play</strong> (or click the <code>dukelink://join/...</code> link above) to delta-sync Horizon {DEFAULT_HORIZON_VERSION} and join immediately.</li>
      </ol>
    </div>

    <div class="card">
      <h2>Endpoints</h2>
      <p class="muted">
        <a href="/api/status" style="color:#58a6ff;">/api/status</a> &middot;
        <a href="/api/version" style="color:#58a6ff;">/api/version</a> &middot;
        <a href="/download/duke-link.exe" style="color:#58a6ff;">/download/duke-link.exe</a> &middot;
        <a href="/download/duke-link.exe.sha256" style="color:#58a6ff;">/download/duke-link.exe.sha256</a>
      </p>
      <p class="muted">Bound strictly to: <code>{binds_label}</code></p>
    </div>
  </main>
</body>
</html>
"""
    return doc.encode("utf-8")


def make_handler(bind_addrs: list[tuple[str, int]]) -> type[BaseHTTPRequestHandler]:
    bind_labels = [f"{h}:{p}" for h, p in bind_addrs]

    class PortalHandler(BaseHTTPRequestHandler):
        server_version = f"duke-portal/{PORTAL_VERSION}"

        def log_message(self, fmt: str, *args: Any) -> None:
            sys.stdout.write(f"[duke-portal] {self.client_address[0]} - {fmt % args}\n")
            sys.stdout.flush()

        def send_json(self, status: int, payload: dict[str, Any]) -> None:
            raw = (json.dumps(payload, indent=2) + "\n").encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(raw)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(raw)

        def do_GET(self) -> None:  # noqa: N802
            parsed = urlparse(self.path)
            route = parsed.path
            query = parse_qs(parsed.query)

            if route in ("/", "/index.html"):
                body = render_landing_page(bind_addrs)
                self.send_response(HTTPStatus.OK)
                self.send_header("Content-Type", "text/html; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return

            if route == "/api/status":
                staging_tcp = tcp_probe(OMEN_HOST, OMEN_STAGING_PORT)
                live_tcp = tcp_probe(OMEN_HOST, OMEN_LIVE_PORT)
                staging_api = probe_staging_api()
                payload = {
                    "ok": True,
                    "service": "duke-portal",
                    "version": PORTAL_VERSION,
                    "horizon_version": DEFAULT_HORIZON_VERSION,
                    "horizon_rev": DEFAULT_HORIZON_REV,
                    "bind_addrs": bind_labels,
                    "release": get_release_binary_info(),
                    "omen": {
                        "staging": {
                            "game_port_open": staging_tcp,
                            "status_api": staging_api,
                        },
                        "live": {
                            "game_port_open": live_tcp,
                        },
                    },
                    "timestamp": datetime.datetime.now(datetime.timezone.utc).strftime(
                        "%Y-%m-%dT%H:%M:%SZ"
                    ),
                }
                self.send_json(HTTPStatus.OK, payload)
                return

            if route == "/api/version":
                manifest = load_updater_manifest()
                self.send_json(HTTPStatus.OK, manifest)
                return

            if route == "/download/duke-link.exe.sha256":
                info = get_release_binary_info()
                if "json" in query.get("format", []):
                    self.send_json(HTTPStatus.OK, info)
                    return
                if not info["available"] or not info["sha256"]:
                    self.send_json(
                        HTTPStatus.NOT_FOUND,
                        {"ok": False, "error": "duke-link.exe has not been uploaded yet"},
                    )
                    return
                line = f"{info['sha256']}  duke-link.exe\n".encode("utf-8")
                self.send_response(HTTPStatus.OK)
                self.send_header("Content-Type", "text/plain; charset=utf-8")
                self.send_header("Content-Length", str(len(line)))
                self.end_headers()
                self.wfile.write(line)
                return

            if route == "/download/duke-link.exe":
                exe_path = RELEASES_DIR / "duke-link.exe"
                if not exe_path.is_file():
                    self.send_json(
                        HTTPStatus.NOT_FOUND,
                        {
                            "ok": False,
                            "error": "duke-link.exe has not been uploaded yet. Run release.ps1 to publish.",
                        },
                    )
                    return
                info = get_release_binary_info()
                self.send_response(HTTPStatus.OK)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Disposition", 'attachment; filename="duke-link.exe"')
                self.send_header("Content-Length", str(info["size_bytes"]))
                if info["sha256"]:
                    self.send_header("X-Checksum-SHA256", str(info["sha256"]))
                self.end_headers()
                with exe_path.open("rb") as fh:
                    while True:
                        chunk = fh.read(256 * 1024)
                        if not chunk:
                            break
                        self.wfile.write(chunk)
                return

            self.send_json(HTTPStatus.NOT_FOUND, {"ok": False, "error": "not found"})

    return PortalHandler


class FastThreadingHTTPServer(ThreadingHTTPServer):
    """Avoids slow reverse-DNS socket.getfqdn() delays during startup bind."""

    allow_reuse_address = True

    def server_bind(self) -> None:
        socket.socket.setsockopt(self.socket, socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.socket.bind(self.server_address)
        host, port = self.server_address[:2]
        self.server_name = str(host)
        self.server_port = int(port)


def main() -> int:
    raw_binds = os.environ.get("DUKE_PORTAL_BIND_ADDRS", "127.0.0.1:8098")
    bind_addrs = parse_bind_addrs(raw_binds)
    RELEASES_DIR.mkdir(parents=True, exist_ok=True)
    CONFIG_DIR.mkdir(parents=True, exist_ok=True)

    handler_cls = make_handler(bind_addrs)
    servers: list[ThreadingHTTPServer] = []
    threads: list[threading.Thread] = []

    for host, port in bind_addrs:
        srv = FastThreadingHTTPServer((host, port), handler_cls)
        srv.daemon_threads = True
        servers.append(srv)
        t = threading.Thread(target=srv.serve_forever, name=f"portal-{host}:{port}", daemon=True)
        t.start()
        threads.append(t)
        sys.stdout.write(f"[duke-portal] listening strictly on http://{host}:{port}\n")
    sys.stdout.flush()

    stop_event = threading.Event()

    def _handle_sig(_signum: int, _frame: Any) -> None:
        stop_event.set()

    signal.signal(signal.SIGTERM, _handle_sig)
    signal.signal(signal.SIGINT, _handle_sig)

    try:
        while not stop_event.is_set():
            stop_event.wait(0.5)
    finally:
        for srv in servers:
            srv.shutdown()
            srv.server_close()

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
