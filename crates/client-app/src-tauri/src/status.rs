use std::time::Duration;

use serde::{Deserialize, Serialize};
use shared_protocol::manifest::DEFAULT_HORIZON_REV;
use shared_protocol::wire::extract_player_names_from_json;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::tunnel::{ConnectionPathKind, TunnelStatusSnapshot};

/// Parsed live server status returned by HTTP status APIs or Minecraft SLP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveStatusPayload {
    pub online: bool,
    pub players_online: u32,
    pub max_players: u32,
    #[serde(default)]
    pub player_names: Vec<String>,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub motd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tps: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizon_rev: Option<String>,
}

/// Typed errors for HTTP and Minecraft SLP status queries.
#[derive(Debug, Error)]
pub enum StatusError {
    #[error("invalid status URL '{0}'")]
    InvalidUrl(String),
    #[error("status request timed out")]
    Timeout,
    #[error("network I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("HTTP status {0}")]
    HttpStatus(u16),
    #[error("malformed response payload: {0}")]
    InvalidPayload(String),
}

/// Parses either a flat status JSON (`online`, `players_online`, `max_players`, `player_names`)
/// or a Minecraft Server List Ping JSON (`players.online`, `players.max`, `players.sample`).
pub fn parse_status_json(raw: &str) -> Result<LiveStatusPayload, StatusError> {
    let json: serde_json::Value =
        serde_json::from_str(raw).map_err(|e| StatusError::InvalidPayload(e.to_string()))?;

    let online = json
        .get("online")
        .and_then(serde_json::Value::as_bool)
        .or_else(|| {
            json.pointer("/omen/live/online")
                .and_then(serde_json::Value::as_bool)
        })
        .unwrap_or_else(|| json.pointer("/players/online").is_some());

    let players_online = json
        .get("players_online")
        .or_else(|| json.pointer("/players/online"))
        .or_else(|| json.pointer("/omen/live/players_online"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);

    let max_players = json
        .get("max_players")
        .or_else(|| json.pointer("/players/max"))
        .or_else(|| json.pointer("/omen/live/max_players"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(20);

    let player_names = extract_player_names_from_json(&json);

    let version = json
        .get("version")
        .and_then(|v| {
            v.as_str()
                .or_else(|| v.get("name").and_then(serde_json::Value::as_str))
        })
        .or_else(|| {
            json.get("horizon_version")
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or("26.4.1")
        .to_owned();

    let motd = json
        .get("motd")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            json.get("description").and_then(|d| {
                d.as_str()
                    .or_else(|| d.get("text").and_then(serde_json::Value::as_str))
            })
        })
        .unwrap_or(if online {
            "Dukes Horizon"
        } else {
            "Server Offline"
        })
        .to_owned();

    let tps = json
        .get("tps")
        .or_else(|| json.pointer("/performance/tps"))
        .and_then(serde_json::Value::as_f64);

    let horizon_rev = json
        .get("horizon_rev")
        .or_else(|| json.get("rev"))
        .and_then(serde_json::Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| Some(DEFAULT_HORIZON_REV.to_owned()));

    Ok(LiveStatusPayload {
        online,
        players_online,
        max_players,
        player_names,
        version,
        motd,
        tps,
        horizon_rev,
    })
}

/// Builds a standardized offline [`TunnelStatusSnapshot`] fallback.
pub fn offline_status_snapshot(
    local_bind_addr: String,
    server_name: String,
    server_endpoint_id: String,
    client_endpoint_id: String,
    motd: &str,
    last_error: Option<String>,
) -> TunnelStatusSnapshot {
    TunnelStatusSnapshot {
        connected: false,
        local_bind_addr,
        server_name,
        server_endpoint_id,
        client_endpoint_id,
        path_kind: ConnectionPathKind::Unknown,
        rtt_ms: None,
        server_online: false,
        players_online: 0,
        max_players: 0,
        player_names: Vec::new(),
        motd: motd.to_owned(),
        tps: None,
        horizon_rev: Some(DEFAULT_HORIZON_REV.to_owned()),
        last_error,
    }
}

/// Converts a [`LiveStatusPayload`] into a [`TunnelStatusSnapshot`].
pub fn snapshot_from_live_payload(
    payload: LiveStatusPayload,
    local_bind_addr: String,
    server_name: String,
    server_endpoint_id: String,
    client_endpoint_id: String,
    path_kind: ConnectionPathKind,
    rtt_ms: Option<u64>,
) -> TunnelStatusSnapshot {
    TunnelStatusSnapshot {
        connected: payload.online,
        local_bind_addr,
        server_name,
        server_endpoint_id,
        client_endpoint_id,
        path_kind,
        rtt_ms,
        server_online: payload.online,
        players_online: payload.players_online,
        max_players: payload.max_players,
        player_names: payload.player_names,
        motd: payload.motd,
        tps: payload.tps,
        horizon_rev: payload
            .horizon_rev
            .or_else(|| Some(DEFAULT_HORIZON_REV.to_owned())),
        last_error: None,
    }
}

/// Fetches a JSON status payload from a plain HTTP/1.1 URL (`http://host:port/path`).
pub async fn fetch_http_status(
    url: &str,
    timeout: Duration,
) -> Result<LiveStatusPayload, StatusError> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .ok_or_else(|| StatusError::InvalidUrl(trimmed.to_owned()))?;
    let (authority, path) = match rest.split_once('/') {
        Some((auth, p)) => (auth, format!("/{p}")),
        None => (rest, "/".to_owned()),
    };
    if authority.is_empty() {
        return Err(StatusError::InvalidUrl(trimmed.to_owned()));
    }
    let addr = if authority.contains(':') {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };

    let fetch = async {
        let mut stream = TcpStream::connect(&addr).await?;
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\nAccept: application/json\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await?;
        stream.flush().await?;

        let mut resp = Vec::new();
        let mut limited = stream.take(256 * 1024);
        limited.read_to_end(&mut resp).await?;

        let header_end = resp
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| StatusError::InvalidPayload("missing HTTP header terminator".into()))?;
        let header_str = std::str::from_utf8(&resp[..header_end])
            .map_err(|e| StatusError::InvalidPayload(e.to_string()))?;
        let status_code = header_str
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| StatusError::InvalidPayload("missing HTTP status code".into()))?;
        if !(200..300).contains(&status_code) {
            return Err(StatusError::HttpStatus(status_code));
        }

        let body_str = std::str::from_utf8(&resp[header_end + 4..])
            .map_err(|e| StatusError::InvalidPayload(e.to_string()))?;
        parse_status_json(body_str)
    };

    tokio::time::timeout(timeout, fetch)
        .await
        .map_err(|_| StatusError::Timeout)?
}

fn encode_varint(mut val: u32, out: &mut Vec<u8>) {
    loop {
        let mut byte = (val & 0x7F) as u8;
        val >>= 7;
        if val != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if val == 0 {
            break;
        }
    }
}

async fn read_varint<R: tokio::io::AsyncRead + Unpin>(reader: &mut R) -> Result<u32, StatusError> {
    let mut num = 0u32;
    for shift in (0..35).step_by(7) {
        let mut b = [0u8; 1];
        reader.read_exact(&mut b).await?;
        num |= u32::from(b[0] & 0x7F) << shift;
        if (b[0] & 0x80) == 0 {
            return Ok(num);
        }
    }
    Err(StatusError::InvalidPayload("varint too long".into()))
}

/// Performs a direct Minecraft Server List Ping (SLP) against `host:port`.
pub async fn query_direct_mc_slp(
    server_addr: &str,
    timeout: Duration,
) -> Result<LiveStatusPayload, StatusError> {
    let trimmed = server_addr.trim();
    if trimmed.is_empty() {
        return Err(StatusError::InvalidUrl("empty server address".into()));
    }
    let (host, port) = match trimmed.rsplit_once(':') {
        Some((h, p)) => (
            h.trim(),
            p.trim()
                .parse::<u16>()
                .map_err(|_| StatusError::InvalidUrl(trimmed.to_owned()))?,
        ),
        None => (trimmed, 25565),
    };

    let fetch = async {
        let mut stream = TcpStream::connect((host, port)).await?;
        let mut hs = Vec::with_capacity(32 + host.len());
        encode_varint(0, &mut hs);
        encode_varint(779, &mut hs);
        let host_len = u32::try_from(host.len())
            .map_err(|_| StatusError::InvalidPayload("hostname too long".into()))?;
        encode_varint(host_len, &mut hs);
        hs.extend_from_slice(host.as_bytes());
        hs.extend_from_slice(&port.to_be_bytes());
        encode_varint(1, &mut hs);

        let mut wire = Vec::with_capacity(hs.len() + 8);
        let hs_len = u32::try_from(hs.len())
            .map_err(|_| StatusError::InvalidPayload("handshake too long".into()))?;
        encode_varint(hs_len, &mut wire);
        wire.extend_from_slice(&hs);
        wire.push(1);
        wire.push(0);

        stream.write_all(&wire).await?;
        stream.flush().await?;

        let _pkt_len = read_varint(&mut stream).await?;
        let pkt_id = read_varint(&mut stream).await?;
        if pkt_id != 0 {
            return Err(StatusError::InvalidPayload(format!(
                "unexpected SLP packet id {pkt_id}"
            )));
        }
        let str_len = read_varint(&mut stream).await? as usize;
        if str_len == 0 || str_len > 256 * 1024 {
            return Err(StatusError::InvalidPayload(format!(
                "invalid SLP string length {str_len}"
            )));
        }
        let mut buf = vec![0u8; str_len];
        stream.read_exact(&mut buf).await?;
        let body =
            std::str::from_utf8(&buf).map_err(|e| StatusError::InvalidPayload(e.to_string()))?;
        let mut parsed = parse_status_json(body)?;
        parsed.online = true;
        Ok(parsed)
    };

    tokio::time::timeout(timeout, fetch)
        .await
        .map_err(|_| StatusError::Timeout)?
}
