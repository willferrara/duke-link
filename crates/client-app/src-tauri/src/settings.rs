use std::fs;
use std::path::{Path, PathBuf};

use iroh::SecretKey;
use serde::{Deserialize, Serialize};
use shared_protocol::manifest::{atomic_write_bytes, ManifestError};
use thiserror::Error;

/// Persisted user configuration for the `duke-link` client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientSettings {
    #[serde(default)]
    pub invite_ticket: Option<String>,
    #[serde(default = "default_username")]
    pub username: String,
    #[serde(default = "default_mc_port")]
    pub local_mc_port: u16,
    #[serde(default)]
    pub instance_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_server_addr: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_url: Option<String>,
}

/// Portable player profile persisted in `./data/profile.toml` (zero Microsoft login).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayerProfile {
    #[serde(default = "default_username")]
    pub player_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizon_install_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_server_addr: Option<String>,
}

impl Default for PlayerProfile {
    fn default() -> Self {
        Self {
            player_name: default_username(),
            horizon_install_dir: None,
            direct_server_addr: None,
        }
    }
}

fn default_username() -> String {
    "Player".to_owned()
}

fn default_mc_port() -> u16 {
    25565
}

impl Default for ClientSettings {
    fn default() -> Self {
        Self {
            invite_ticket: None,
            username: default_username(),
            local_mc_port: default_mc_port(),
            instance_dir: None,
            direct_server_addr: None,
            status_url: None,
        }
    }
}

/// Typed errors for client settings and identity key persistence.
#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("JSON error at {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("TOML parse error at {path}: {source}")]
    TomlDe {
        path: PathBuf,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("TOML encode error at {path}: {source}")]
    TomlSer {
        path: PathBuf,
        #[source]
        source: toml::ser::Error,
    },
    #[error("atomic write failed: {0}")]
    Manifest(#[from] ManifestError),
    #[error("invalid client key length at {path}: expected 32 bytes, found {len}")]
    InvalidKeyLength { path: PathBuf, len: usize },
}

/// Resolves the client data directory.
///
/// Uses `<exe_dir>/data` in portable mode when `portable.txt` or `data/` exists beside the
/// executable; otherwise falls back to `%LOCALAPPDATA%\duke-link` (or `~/.local/share/duke-link`).
pub fn resolve_data_dir() -> PathBuf {
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let portable_marker = exe_dir.join("portable.txt");
            let portable_data = exe_dir.join("data");
            if portable_marker.exists() || portable_data.is_dir() {
                return portable_data;
            }
        }
    }

    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        if !local_app_data.trim().is_empty() {
            return PathBuf::from(local_app_data).join("duke-link");
        }
    }

    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("duke-link");
        }
    }

    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join("duke-link");
        }
    }

    PathBuf::from("data")
}

/// Baked live Omen 16 relay invite ticket (`duke1:...`) so friends have zero
/// "Not configured" setup state out of the box.
pub const DEFAULT_OMEN_RELAY_TICKET: &str = "duke1:eyJzZXJ2ZXJfZW5kcG9pbnRfaWQiOiI3MzYyN2E1MDhkMjE1NjVhZDVhMWVhODUxMThhY2I1ZmNkMjUzOTMyMjU5ZDAxNWRmYjc0ODZlZTE1N2FhM2E1Iiwic2VydmVyX25hbWUiOiJEdWtlcyBIb3Jpem9uIiwicmVsYXlfdXJsIjoiaHR0cHM6Ly91c2UxLTEucmVsYXkubjAuaXJvaC5saW5rLi8ifQ";

/// Optional compile-time override for the baked default Omen relay invite ticket (`duke1:...`).
/// Can be set at release build time via `DUKE_DEFAULT_INVITE_TICKET` or overridden at runtime
/// by `default-ticket.txt`, `settings.json`, or a `dukelink://join/<ticket>` deep link.
pub const BAKED_DEFAULT_RELAY_TICKET: Option<&str> = option_env!("DUKE_DEFAULT_INVITE_TICKET");

/// Resolves the default Omen relay invite ticket from (in order):
/// 1. `<data_dir>/default-ticket.txt`
/// 2. `<exe_dir>/default-ticket.txt`
/// 3. Compile-time `DUKE_DEFAULT_INVITE_TICKET`
/// 4. Baked live Omen 16 relay ticket (`DEFAULT_OMEN_RELAY_TICKET`)
pub fn default_relay_ticket(data_dir: &Path) -> Option<String> {
    let data_ticket = data_dir.join("default-ticket.txt");
    if let Ok(raw) = fs::read_to_string(&data_ticket) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }

    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            let exe_ticket = exe_dir.join("default-ticket.txt");
            if let Ok(raw) = fs::read_to_string(&exe_ticket) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }

    BAKED_DEFAULT_RELAY_TICKET
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(Some(DEFAULT_OMEN_RELAY_TICKET))
        .map(ToOwned::to_owned)
}

impl ClientSettings {
    /// Returns the active invite ticket: explicit user/deep-link override first,
    /// falling back to the baked/configured default Omen relay ticket.
    pub fn effective_invite_ticket(&self, data_dir: &Path) -> Option<String> {
        self.invite_ticket
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| default_relay_ticket(data_dir))
    }
}

/// Loads `settings.json` from `data_dir`, returning defaults if absent.
pub fn load_settings(data_dir: &Path) -> Result<ClientSettings, SettingsError> {
    let path = data_dir.join("settings.json");
    if !path.exists() {
        return Ok(ClientSettings {
            invite_ticket: default_relay_ticket(data_dir),
            ..Default::default()
        });
    }
    let bytes = fs::read(&path).map_err(|source| SettingsError::Io {
        path: path.clone(),
        source,
    })?;
    let mut settings: ClientSettings =
        serde_json::from_slice(&bytes).map_err(|source| SettingsError::Json { path, source })?;
    if settings
        .invite_ticket
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        settings.invite_ticket = default_relay_ticket(data_dir);
    }
    Ok(settings)
}

/// Atomically persists `settings.json` inside `data_dir`.
pub fn save_settings_atomic(
    data_dir: &Path,
    settings: &ClientSettings,
) -> Result<(), SettingsError> {
    let path = data_dir.join("settings.json");
    let bytes = serde_json::to_vec_pretty(settings).map_err(|source| SettingsError::Json {
        path: path.clone(),
        source,
    })?;
    atomic_write_bytes(&path, &bytes)?;
    Ok(())
}

/// Loads portable `profile.toml` from `data_dir`, returning defaults if absent.
pub fn load_profile(data_dir: &Path) -> Result<PlayerProfile, SettingsError> {
    let path = data_dir.join("profile.toml");
    if !path.exists() {
        return Ok(PlayerProfile::default());
    }
    let raw = fs::read_to_string(&path).map_err(|source| SettingsError::Io {
        path: path.clone(),
        source,
    })?;
    toml::from_str(&raw).map_err(|source| SettingsError::TomlDe {
        path,
        source: Box::new(source),
    })
}

/// Atomically persists portable `profile.toml` inside `data_dir`.
pub fn save_profile_atomic(data_dir: &Path, profile: &PlayerProfile) -> Result<(), SettingsError> {
    let path = data_dir.join("profile.toml");
    let encoded = toml::to_string_pretty(profile).map_err(|source| SettingsError::TomlSer {
        path: path.clone(),
        source,
    })?;
    atomic_write_bytes(&path, encoded.as_bytes())?;
    Ok(())
}

/// Loads or generates the client's persistent 32-byte Ed25519 identity key.
pub fn load_or_create_client_key(data_dir: &Path) -> Result<SecretKey, SettingsError> {
    let key_path = data_dir.join("client.key");
    if key_path.exists() {
        let bytes = fs::read(&key_path).map_err(|source| SettingsError::Io {
            path: key_path.clone(),
            source,
        })?;
        let arr: [u8; 32] =
            bytes
                .as_slice()
                .try_into()
                .map_err(|_| SettingsError::InvalidKeyLength {
                    path: key_path.clone(),
                    len: bytes.len(),
                })?;
        return Ok(SecretKey::from_bytes(&arr));
    }

    let key = SecretKey::generate();
    atomic_write_bytes(&key_path, &key.to_bytes())?;
    Ok(key)
}
