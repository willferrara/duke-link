use std::path::Path;

use serde::{Deserialize, Serialize};
use shared_protocol::allowlist::{AllowlistError, InviteTicket};
use thiserror::Error;

use crate::settings::{save_settings_atomic, ClientSettings, SettingsError};

/// Supported `dukelink://` deep-link actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeepLinkAction {
    JoinTicket { ticket: String, server_name: String },
}

/// Frontend event payload emitted when a `dukelink://join/<ticket>` URL is handled.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeepLinkJoinEvent {
    pub ticket: String,
    pub server_name: String,
}

/// Typed errors for `dukelink://` URL parsing and persistence.
#[derive(Debug, Error)]
pub enum DeepLinkError {
    #[error("unsupported deep-link URL scheme or action: {0}")]
    UnsupportedUrl(String),
    #[error("missing invite ticket in deep-link URL: {0}")]
    MissingTicket(String),
    #[error("invalid invite ticket in deep-link URL: {0}")]
    InvalidTicket(#[from] AllowlistError),
    #[error("failed to persist updated settings: {0}")]
    Settings(#[from] SettingsError),
}

/// Parses and validates a `dukelink://join/<ticket>` URL.
pub fn parse_dukelink_url(raw: &str) -> Result<DeepLinkAction, DeepLinkError> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("dukelink://") {
        return Err(DeepLinkError::UnsupportedUrl(trimmed.to_owned()));
    }

    let rest = &trimmed["dukelink://".len()..];
    let rest_no_query = rest.split(['?', '#']).next().unwrap_or(rest);
    let mut segments = rest_no_query.splitn(2, '/');
    let action = segments.next().unwrap_or_default().to_ascii_lowercase();
    if action != "join" {
        return Err(DeepLinkError::UnsupportedUrl(trimmed.to_owned()));
    }

    let raw_ticket = segments.next().unwrap_or_default().trim_matches('/').trim();
    if raw_ticket.is_empty() {
        return Err(DeepLinkError::MissingTicket(trimmed.to_owned()));
    }

    let decoded = InviteTicket::decode(raw_ticket)?;
    let normalized = decoded.encode()?;

    Ok(DeepLinkAction::JoinTicket {
        ticket: normalized,
        server_name: decoded.server_name,
    })
}

/// Parses a `dukelink://join/<ticket>` URL, updates `settings.invite_ticket`, and saves
/// `settings.json` atomically to `data_dir`.
pub fn apply_deep_link_ticket(
    data_dir: &Path,
    settings: &mut ClientSettings,
    raw_url: &str,
) -> Result<DeepLinkAction, DeepLinkError> {
    let action = parse_dukelink_url(raw_url)?;
    match &action {
        DeepLinkAction::JoinTicket { ticket, .. } => {
            settings.invite_ticket = Some(ticket.clone());
            save_settings_atomic(data_dir, settings)?;
        }
    }
    Ok(action)
}
