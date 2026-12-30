import { useCallback, useEffect, useMemo, useState } from "react";
import worldMapPreview from "./assets/world-map-preview.png";
import "./launcher.css";

import {
  type ClientBootstrapState,
  type HorizonLayout,
  type PlayResult,
  type SyncProgressEvent,
  type TunnelStatusSnapshot,
  invokeCommand,
  isTauriAvailable,
  listenDeepLinkJoin,
  listenSyncProgress,
} from "./tauri";

const DEFAULT_REV = "fbf1ec3";
const POLL_INTERVAL_MS = 10_000;
const MAX_VISIBLE_PLAYERS = 5;
const USERNAME_PATTERN = /^[A-Za-z0-9_]{3,16}$/;
const RESOURCES_NOT_PREPARED_TOKEN = "RESOURCES_NOT_PREPARED";
const HORIZON_LAUNCHER_URL = "https://playhorizon.dev";

interface ToastMessage {
  id: number;
  text: string;
  type: "info" | "error";
}

function GearIcon() {
  return (
    <svg
      width="17"
      height="17"
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      strokeWidth="2"
      strokeLinecap="round"
      strokeLinejoin="round"
      aria-hidden="true"
    >
      <circle cx="12" cy="12" r="3" />
      <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" />
    </svg>
  );
}

export function App() {
  const [bootstrap, setBootstrap] = useState<ClientBootstrapState | null>(null);
  const [status, setStatus] = useState<TunnelStatusSnapshot | null>(null);
  const [inviteTicket, setInviteTicket] = useState("");
  const [playerName, setPlayerName] = useState("");
  const [nameError, setNameError] = useState<string | null>(null);
  const [installDir, setInstallDir] = useState("");
  const [directServer, setDirectServer] = useState("");
  const [syncProgress, setSyncProgress] = useState<SyncProgressEvent | null>(
    null
  );
  const [logs, setLogs] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const [savingAdv, setSavingAdv] = useState(false);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [needsResourceSetup, setNeedsResourceSetup] = useState(false);
  const [toast, setToast] = useState<ToastMessage | null>(null);

  const showToast = useCallback(
    (text: string, type: "info" | "error" = "info") => {
      setToast({ id: Date.now(), text, type });
    },
    []
  );

  useEffect(() => {
    if (!toast) {
      return;
    }
    const timer = window.setTimeout(() => setToast(null), 4200);
    return () => window.clearTimeout(timer);
  }, [toast]);

  const refreshLogs = useCallback(async () => {
    if (!isTauriAvailable()) {
      return;
    }
    try {
      const next = await invokeCommand<string[]>("get_diagnostic_logs");
      setLogs(next);
    } catch {
      // Keep existing logs if IPC fails.
    }
  }, []);

  const refreshStatus = useCallback(async () => {
    if (!isTauriAvailable()) {
      return;
    }
    try {
      const snap = await invokeCommand<TunnelStatusSnapshot>(
        "poll_server_status"
      );
      setStatus(snap);
      await refreshLogs();
    } catch {
      // Leave status in offline state on transient poll error.
    }
  }, [refreshLogs]);

  useEffect(() => {
    let unlistenSync: (() => void) | null = null;
    let unlistenDeepLink: (() => void) | null = null;
    let pollTimer: number | null = null;

    async function init() {
      if (!isTauriAvailable()) {
        return;
      }
      try {
        const state = await invokeCommand<ClientBootstrapState>(
          "get_client_state"
        );
        setBootstrap(state);
        setInviteTicket(state.settings.invite_ticket ?? "");
        const savedName =
          state.profile.player_name || state.settings.username || "";
        setPlayerName(savedName === "Player" ? "" : savedName);
        const preferredInstall =
          state.profile.horizon_install_dir ??
          state.settings.instance_dir ??
          state.detected_horizon_installs[0]?.install_root ??
          "";
        setInstallDir(preferredInstall);
        setDirectServer(
          state.profile.direct_server_addr ??
            state.settings.direct_server_addr ??
            ""
        );
        setLogs(state.diagnostic_logs);

        unlistenSync = await listenSyncProgress((evt) => {
          setSyncProgress(evt);
        });

        unlistenDeepLink = await listenDeepLinkJoin((evt) => {
          setInviteTicket(evt.ticket);
          showToast(`Server updated to ${evt.server_name}.`, "info");
          void refreshStatus();
        });

        await refreshStatus();
        pollTimer = window.setInterval(() => {
          void refreshStatus();
        }, POLL_INTERVAL_MS);
      } catch (err) {
        showToast(String(err), "error");
      }
    }

    const onWindowFocus = () => {
      void refreshStatus();
    };
    window.addEventListener("focus", onWindowFocus);

    void init();
    return () => {
      window.removeEventListener("focus", onWindowFocus);
      if (unlistenSync) {
        unlistenSync();
      }
      if (unlistenDeepLink) {
        unlistenDeepLink();
      }
      if (pollTimer !== null) {
        window.clearInterval(pollTimer);
      }
    };
  }, [refreshStatus, showToast]);

  const isOnline = Boolean(status?.server_online);
  const onlinePlayers = useMemo(
    () =>
      (status?.player_names ?? [])
        .map((n) => n.trim())
        .filter((n) => n.length > 0),
    [status?.player_names]
  );
  const visiblePlayers = onlinePlayers.slice(0, MAX_VISIBLE_PLAYERS);
  const overflowPlayers = Math.max(
    0,
    onlinePlayers.length - MAX_VISIBLE_PLAYERS
  );
  const horizonRev =
    status?.horizon_rev ?? bootstrap?.horizon_rev ?? DEFAULT_REV;
  const tpsText =
    typeof status?.tps === "number" ? status.tps.toFixed(1) : "--";
  const pingText =
    typeof status?.rtt_ms === "number" ? `${status.rtt_ms} ms` : "--";
  const transportText =
    status?.path_kind === "direct"
      ? "Direct"
      : status?.path_kind === "relay"
        ? "Relay"
        : status?.connected
          ? "QUIC"
          : "Idle";

  const syncPercent = useMemo(() => {
    if (!syncProgress) {
      return 0;
    }
    if (syncProgress.bytes_total > 0) {
      return Math.min(
        100,
        Math.round((syncProgress.bytes_done / syncProgress.bytes_total) * 100)
      );
    }
    return syncProgress.stage === "complete" ? 100 : 0;
  }, [syncProgress]);

  const showSyncBar = Boolean(
    busy && syncProgress && syncProgress.stage !== "complete"
  );

  const validateName = useCallback((raw: string): string | null => {
    const trimmed = raw.trim();
    if (!trimmed) {
      return "Please enter your in-game name.";
    }
    if (!USERNAME_PATTERN.test(trimmed)) {
      return "Use 3–16 letters, numbers, or underscores.";
    }
    return null;
  }, []);

  const handleJoinServer = useCallback(async () => {
    if (busy) {
      return;
    }
    const validationErr = validateName(playerName);
    if (validationErr) {
      setNameError(validationErr);
      return;
    }
    setNameError(null);

    if (!isTauriAvailable()) {
      showToast("Desktop launcher IPC unavailable in preview.", "error");
      return;
    }

    setBusy(true);
    setNeedsResourceSetup(false);
    setSyncProgress(null);
    try {
      await invokeCommand<ClientBootstrapState>("save_config", {
        inviteTicket: inviteTicket.trim(),
        username: playerName.trim(),
        horizonInstallDir: installDir.trim() || null,
        directServerAddr: directServer.trim() || null,
      });

      const result = await invokeCommand<PlayResult>("sync_and_play");
      if (result.launch.crash_log_uploaded) {
        showToast("Session ended unexpectedly; crash report uploaded.", "error");
      }
    } catch (err) {
      const message = String(err);
      if (message.includes(RESOURCES_NOT_PREPARED_TOKEN)) {
        setNeedsResourceSetup(true);
      } else {
        showToast(message, "error");
      }
    } finally {
      setBusy(false);
      setSyncProgress(null);
      await refreshStatus();
    }
  }, [
    busy,
    directServer,
    installDir,
    inviteTicket,
    playerName,
    refreshStatus,
    showToast,
    validateName,
  ]);

  const handleSaveAdvanced = useCallback(async () => {
    if (!isTauriAvailable()) {
      showToast("Desktop IPC unavailable in preview.", "error");
      return;
    }
    const effectiveName = playerName.trim() || "Player";
    const validationErr = validateName(effectiveName);
    if (validationErr) {
      showToast(validationErr, "error");
      return;
    }
    setSavingAdv(true);
    try {
      const updated = await invokeCommand<ClientBootstrapState>("save_config", {
        inviteTicket: inviteTicket.trim(),
        username: effectiveName,
        horizonInstallDir: installDir.trim() || null,
        directServerAddr: directServer.trim() || null,
      });
      setBootstrap(updated);
      setLogs(updated.diagnostic_logs);
      showToast("Advanced settings saved.", "info");
      await refreshStatus();
    } catch (err) {
      showToast(String(err), "error");
    } finally {
      setSavingAdv(false);
    }
  }, [
    directServer,
    installDir,
    inviteTicket,
    playerName,
    refreshStatus,
    showToast,
    validateName,
  ]);

  const diagnosticBundle = useMemo(() => {
    const lines = [
      `Duke Link Diagnostics (Horizon ${horizonRev})`,
      `Client Endpoint ID: ${bootstrap?.client_endpoint_id ?? "unavailable"}`,
      `Server Endpoint ID: ${status?.server_endpoint_id || "baked-default"}`,
      `Local Tunnel Bind:  ${status?.local_bind_addr ?? "127.0.0.1:25565"}`,
      `Transport Path:     ${transportText} (RTT: ${pingText}, TPS: ${tpsText})`,
      `Player Name:        ${playerName || "unset"}`,
      `Horizon Install:    ${installDir || "auto"}`,
      `Data Dir:           ${bootstrap?.data_dir ?? "portable ./data"}`,
      "--- Recent Events ---",
      ...(logs.length > 0 ? logs : ["No events recorded yet."]),
    ];
    return lines.join("\n");
  }, [
    bootstrap,
    horizonRev,
    installDir,
    logs,
    pingText,
    playerName,
    status,
    tpsText,
    transportText,
  ]);

  const handleCopyText = useCallback(
    async (content: string, label: string) => {
      if (!navigator.clipboard) {
        showToast("Clipboard unavailable.", "error");
        return;
      }
      try {
        await navigator.clipboard.writeText(content);
        showToast(`${label} copied.`, "info");
      } catch {
        showToast(`Failed to copy ${label}.`, "error");
      }
    },
    [showToast]
  );

  const detectedInstalls: HorizonLayout[] =
    bootstrap?.detected_horizon_installs ?? [];

  const statusText = isOnline
    ? `ONLINE • ${status?.players_online ?? 0}/${status?.max_players ?? 20}`
    : "OFFLINE";

  return (
    <div className="launcher-root">
      {/* Hero 5,000m World Map Banner */}
      <header className="hero-banner">
        <img
          src={worldMapPreview}
          alt="Dukes Horizon 5,000m World Map"
          className="hero-map-img"
          draggable={false}
        />
        <div className="hero-gradient" />

        <div
          className={`status-pill top-left ${isOnline ? "online" : "offline"}`}
          role="status"
          aria-live="polite"
        >
          <span className={`status-dot ${isOnline ? "online" : "offline"}`} />
          <span>{statusText}</span>
        </div>

        <button
          type="button"
          className="gear-btn"
          title="Advanced settings"
          aria-label="Advanced settings"
          onClick={() => setAdvancedOpen(true)}
        >
          <GearIcon />
        </button>

        <div className="hero-overlay-content">
          <h1 className="hero-title">Dukes Horizon</h1>
          {isOnline && (
            <div className="roster-strip" aria-label="Online players">
              {visiblePlayers.length > 0 ? (
                <>
                  {visiblePlayers.map((name) => (
                    <span key={name} className="player-chip">
                      <span className="player-chip-dot" />
                      <span>{name}</span>
                    </span>
                  ))}
                  {overflowPlayers > 0 && (
                    <span className="player-chip overflow">
                      +{overflowPlayers} more
                    </span>
                  )}
                </>
              ) : (
                <span className="roster-empty">
                  Server Online • Ready for first player
                </span>
              )}
            </div>
          )}
        </div>
      </header>

      {/* Focused 1-Click Join Body */}
      <main className="launcher-body">
        <div className="field-group">
          <label htmlFor="in-game-name" className="field-label">
            In-Game Name
          </label>
          <input
            id="in-game-name"
            type="text"
            className={`username-input${nameError ? " has-error" : ""}`}
            placeholder="Enter your username"
            value={playerName}
            maxLength={16}
            autoComplete="off"
            spellCheck={false}
            disabled={busy}
            onChange={(e) => {
              setPlayerName(e.target.value);
              if (nameError) {
                setNameError(null);
              }
            }}
            onKeyDown={(e) => {
              if (e.key === "Enter") {
                void handleJoinServer();
              }
            }}
          />
          {nameError && <div className="inline-error">{nameError}</div>}
        </div>

        {showSyncBar && syncProgress && (
          <div className="sync-strip">
            <div className="sync-strip-header">
              <span>
                {syncProgress.stage === "prepare"
                  ? syncProgress.current_file ||
                    "Preparing Minecraft 26.4.1 resources..."
                  : syncProgress.current_file
                    ? `Updating ${syncProgress.current_file}`
                    : "Updating game files..."}
              </span>
              <span className="sync-strip-meta">
                {syncProgress.stage === "prepare"
                  ? `${syncPercent}%`
                  : `${syncProgress.files_done}/${syncProgress.files_total} · ${syncProgress.mbps.toFixed(1)} MB/s`}
              </span>
            </div>
            <div className="sync-track">
              <div
                className="sync-fill"
                style={{ width: `${Math.max(4, syncPercent)}%` }}
              />
            </div>
          </div>
        )}

        {needsResourceSetup && (
          <div className="setup-banner" role="alert">
            <span>
              First-time setup: Open Horizon Launcher once to prepare Minecraft
              26.4.1, then click JOIN SERVER again.
            </span>
            <a
              className="setup-banner-link"
              href={HORIZON_LAUNCHER_URL}
              target="_blank"
              rel="noopener noreferrer"
            >
              Get Horizon Launcher
            </a>
          </div>
        )}

        <button
          type="button"
          className="join-btn"
          disabled={busy}
          onClick={() => void handleJoinServer()}
        >
          {busy && <span className="spinner" />}
          <span>{busy ? "JOINING SERVER..." : "JOIN SERVER"}</span>
        </button>
      </main>

      {/* Collapsed Advanced Modal */}
      {advancedOpen && (
        <div
          className="modal-backdrop"
          onClick={(e) => {
            if (e.target === e.currentTarget) {
              setAdvancedOpen(false);
            }
          }}
        >
          <div className="modal-card" role="dialog" aria-label="Advanced settings">
            <div className="modal-header">
              <h2 className="modal-title">Advanced &amp; Diagnostics</h2>
              <button
                type="button"
                className="modal-close"
                aria-label="Close"
                onClick={() => setAdvancedOpen(false)}
              >
                ×
              </button>
            </div>

            <div className="modal-body">
              {/* Live Telemetry + Manual Refresh */}
              <div className="metrics-grid">
                <div className="metric-box">
                  <span className="metric-label">TPS</span>
                  <span className="metric-value">{tpsText}</span>
                </div>
                <div className="metric-box">
                  <span className="metric-label">Ping</span>
                  <span className="metric-value">{pingText}</span>
                </div>
                <div className="metric-box">
                  <span className="metric-label">Transport</span>
                  <span className="metric-value">{transportText}</span>
                </div>
              </div>

              <div className="adv-row">
                <button
                  type="button"
                  className="adv-btn"
                  onClick={() => void refreshStatus()}
                >
                  Refresh Status
                </button>
                <button
                  type="button"
                  className="adv-btn"
                  onClick={() =>
                    void handleCopyText(
                      bootstrap?.client_endpoint_id ?? "",
                      "Endpoint ID"
                    )
                  }
                >
                  Copy Client ID
                </button>
                <button
                  type="button"
                  className="adv-btn"
                  onClick={() =>
                    void handleCopyText(diagnosticBundle, "Diagnostics")
                  }
                >
                  Copy Logs
                </button>
              </div>

              {/* Invite Ticket Override */}
              <div className="field-group">
                <label htmlFor="adv-ticket" className="adv-label">
                  Invite Ticket Override
                </label>
                <input
                  id="adv-ticket"
                  type="text"
                  className="adv-input"
                  value={inviteTicket}
                  onChange={(e) => setInviteTicket(e.target.value)}
                  placeholder="Leave blank to use default Dukes Horizon ticket"
                />
                <span className="adv-hint">
                  Supports dukelink://join/&lt;ticket&gt; deep-link overrides.
                </span>
              </div>

              {/* Horizon Install Folder */}
              <div className="field-group">
                <label htmlFor="adv-install" className="adv-label">
                  Horizon Install Folder
                </label>
                <input
                  id="adv-install"
                  type="text"
                  className="adv-input"
                  value={installDir}
                  onChange={(e) => setInstallDir(e.target.value)}
                  placeholder="Auto-detected Horizon folder"
                />
                {detectedInstalls.length > 0 && (
                  <div className="adv-row">
                    {detectedInstalls.map((inst) => (
                      <button
                        key={inst.install_root}
                        type="button"
                        className="adv-btn"
                        onClick={() => setInstallDir(inst.install_root)}
                      >
                        {inst.install_root}
                      </button>
                    ))}
                  </div>
                )}
              </div>

              {/* Direct Server Override */}
              <div className="field-group">
                <label htmlFor="adv-direct" className="adv-label">
                  Direct Server Override (Optional)
                </label>
                <input
                  id="adv-direct"
                  type="text"
                  className="adv-input"
                  value={directServer}
                  onChange={(e) => setDirectServer(e.target.value)}
                  placeholder="Leave blank to use P2P tunnel"
                />
              </div>

              <div className="adv-row">
                <button
                  type="button"
                  className="adv-btn primary"
                  disabled={savingAdv}
                  onClick={() => void handleSaveAdvanced()}
                >
                  {savingAdv ? "Saving..." : "Save Settings"}
                </button>
              </div>

              {/* Diagnostics & Tunnel Logs */}
              <div className="field-group">
                <span className="adv-label">
                  Diagnostics &amp; Tunnel Logs (Horizon {horizonRev})
                </span>
                <div className="log-box">{diagnosticBundle}</div>
              </div>
            </div>
          </div>
        </div>
      )}

      {toast && (
        <div className={`toast-banner${toast.type === "error" ? " error" : ""}`}>
          <span>{toast.text}</span>
        </div>
      )}
    </div>
  );
}
