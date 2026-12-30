#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use duke_link_client::deeplink::{apply_deep_link_ticket, DeepLinkAction, DeepLinkJoinEvent};
use duke_link_client::launcher::{
    detect_horizon_installs, detect_minecraft_installs, launch_and_watch_horizon,
    resolve_horizon_layout, resolve_or_prepare_resources, spawn_horizon_client_with_resources,
    validate_username, DetectedInstall, HorizonLayout, LaunchOutcome, ResourcePrepareProgress,
    SpawnedHorizon,
};
use duke_link_client::settings::{
    load_or_create_client_key, load_profile, load_settings, resolve_data_dir, save_profile_atomic,
    save_settings_atomic, ClientSettings, PlayerProfile,
};
use duke_link_client::status::{
    fetch_http_status, offline_status_snapshot, query_direct_mc_slp, snapshot_from_live_payload,
};
use duke_link_client::sync::{sync_pack_over_quic, SyncProgressEvent, SyncSummary};
use duke_link_client::tunnel::{
    build_endpoint_addr, poll_status, start_tunnel_to_addr, ConnectionPathKind, TunnelHandle,
    TunnelStatusSnapshot,
};
use iroh::SecretKey;
use serde::Serialize;
use shared_protocol::allowlist::InviteTicket;
use shared_protocol::manifest::{DEFAULT_HORIZON_RELEASE_TAG, DEFAULT_HORIZON_REV};
use tauri::{AppHandle, Emitter, Manager, RunEvent, State};
use tauri_plugin_deep_link::DeepLinkExt;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

#[cfg(windows)]
mod win_crash {
    use std::ffi::c_void;

    type ExceptionHandler = unsafe extern "system" fn(*mut c_void) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn SetUnhandledExceptionFilter(
            lp_top_level_exception_filter: Option<ExceptionHandler>,
        ) -> Option<ExceptionHandler>;
    }

    unsafe extern "system" fn unhandled_exception_handler(info: *mut c_void) -> i32 {
        let msg = format!(
            "Unhandled Win32 SEH exception (EXCEPTION_POINTERS={:?})\n",
            info
        );
        crate::append_crash_log(&msg);
        // EXCEPTION_CONTINUE_SEARCH = 0
        0
    }

    pub fn install() {
        // SAFETY: Registers a process-wide Win32 SEH top-level exception filter.
        unsafe {
            SetUnhandledExceptionFilter(Some(unhandled_exception_handler));
        }
    }
}

fn crash_log_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("duke-link-crash.log"));
        }
    }
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        if !local_app_data.trim().is_empty() {
            paths.push(
                PathBuf::from(local_app_data)
                    .join("duke-link")
                    .join("crash.log"),
            );
        }
    }
    paths
}

pub(crate) fn append_crash_log(message: &str) {
    for path in crash_log_paths() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = file.write_all(message.as_bytes());
            let _ = file.flush();
        }
    }
}

fn install_crash_handlers() {
    std::panic::set_hook(Box::new(|panic_info| {
        let loc = panic_info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_owned());
        let msg = format!("PANIC at {loc}: {panic_info}\n");
        append_crash_log(&msg);
    }));

    #[cfg(windows)]
    win_crash::install();
}

struct AppState {
    data_dir: PathBuf,
    secret_key: SecretKey,
    settings: Mutex<ClientSettings>,
    profile: Mutex<PlayerProfile>,
    diagnostic_logs: Mutex<Vec<String>>,
    tunnel: Arc<AsyncMutex<Option<TunnelHandle>>>,
}

#[derive(Debug, Clone, Serialize)]
struct ClientBootstrapState {
    client_endpoint_id: String,
    data_dir: String,
    settings: ClientSettings,
    profile: PlayerProfile,
    server_name: Option<String>,
    horizon_rev: String,
    horizon_release_tag: String,
    detected_installs: Vec<DetectedInstall>,
    detected_horizon_installs: Vec<HorizonLayout>,
    tunnel_active: bool,
    diagnostic_logs: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PlayResult {
    sync: SyncSummary,
    launch: LaunchOutcome,
}

fn push_diag_log(state: &AppState, line: impl Into<String>) {
    if let Ok(mut logs) = state.diagnostic_logs.lock() {
        logs.push(line.into());
        if logs.len() > 200 {
            let overflow = logs.len() - 200;
            logs.drain(0..overflow);
        }
    }
}

fn snapshot_settings(state: &AppState) -> Result<ClientSettings, String> {
    let guard = state
        .settings
        .lock()
        .map_err(|_| "settings lock poisoned".to_owned())?;
    Ok(guard.clone())
}

fn snapshot_profile(state: &AppState) -> Result<PlayerProfile, String> {
    let guard = state
        .profile
        .lock()
        .map_err(|_| "profile lock poisoned".to_owned())?;
    Ok(guard.clone())
}

fn snapshot_logs(state: &AppState) -> Vec<String> {
    state
        .diagnostic_logs
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

#[tauri::command]
async fn get_client_state(state: State<'_, AppState>) -> Result<ClientBootstrapState, String> {
    let settings = snapshot_settings(&state)?;
    let profile = snapshot_profile(&state)?;
    let server_name = settings
        .effective_invite_ticket(&state.data_dir)
        .as_deref()
        .and_then(|raw| InviteTicket::decode(raw).ok())
        .map(|t| t.server_name);
    let tunnel_active = state.tunnel.lock().await.is_some();

    Ok(ClientBootstrapState {
        client_endpoint_id: state.secret_key.public().to_string(),
        data_dir: state.data_dir.display().to_string(),
        settings,
        profile,
        server_name,
        horizon_rev: DEFAULT_HORIZON_REV.to_owned(),
        horizon_release_tag: DEFAULT_HORIZON_RELEASE_TAG.to_owned(),
        detected_installs: detect_minecraft_installs(),
        detected_horizon_installs: detect_horizon_installs(&state.data_dir),
        tunnel_active,
        diagnostic_logs: snapshot_logs(&state),
    })
}

#[tauri::command]
fn save_config(
    invite_ticket: String,
    username: String,
    horizon_install_dir: Option<String>,
    direct_server_addr: Option<String>,
    state: State<'_, AppState>,
) -> Result<ClientBootstrapState, String> {
    let trimmed_ticket = invite_ticket.trim();
    if !trimmed_ticket.is_empty() {
        InviteTicket::decode(trimmed_ticket).map_err(|e| e.to_string())?;
    }
    validate_username(&username).map_err(|e| e.to_string())?;

    let cleaned_install = horizon_install_dir
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let cleaned_direct = direct_server_addr
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let updated_settings = {
        let mut guard = state
            .settings
            .lock()
            .map_err(|_| "settings lock poisoned".to_owned())?;
        guard.invite_ticket = if trimmed_ticket.is_empty() {
            None
        } else {
            Some(trimmed_ticket.to_owned())
        };
        guard.username = username.trim().to_owned();
        guard.instance_dir = cleaned_install.clone();
        guard.direct_server_addr = cleaned_direct.clone();
        guard.clone()
    };

    let server_name = updated_settings
        .effective_invite_ticket(&state.data_dir)
        .as_deref()
        .and_then(|raw| InviteTicket::decode(raw).ok())
        .map(|t| t.server_name);

    let updated_profile = {
        let mut guard = state
            .profile
            .lock()
            .map_err(|_| "profile lock poisoned".to_owned())?;
        guard.player_name = username.trim().to_owned();
        guard.horizon_install_dir = cleaned_install;
        guard.direct_server_addr = cleaned_direct;
        guard.clone()
    };

    save_settings_atomic(&state.data_dir, &updated_settings).map_err(|e| e.to_string())?;
    save_profile_atomic(&state.data_dir, &updated_profile).map_err(|e| e.to_string())?;
    push_diag_log(
        &state,
        format!(
            "Saved profile.toml (player_name={}) and settings.json",
            updated_profile.player_name
        ),
    );

    Ok(ClientBootstrapState {
        client_endpoint_id: state.secret_key.public().to_string(),
        data_dir: state.data_dir.display().to_string(),
        settings: updated_settings,
        profile: updated_profile,
        server_name,
        horizon_rev: DEFAULT_HORIZON_REV.to_owned(),
        horizon_release_tag: DEFAULT_HORIZON_RELEASE_TAG.to_owned(),
        detected_installs: detect_minecraft_installs(),
        detected_horizon_installs: detect_horizon_installs(&state.data_dir),
        tunnel_active: false,
        diagnostic_logs: snapshot_logs(&state),
    })
}

async fn ensure_tunnel_started(
    state: &AppState,
    ticket: &InviteTicket,
    local_port: u16,
) -> Result<(iroh::Endpoint, iroh::EndpointAddr, String), String> {
    let server_addr = build_endpoint_addr(ticket).map_err(|e| e.to_string())?;
    let mut guard = state.tunnel.lock().await;

    if let Some(ref handle) = *guard {
        if handle.server_addr().id == server_addr.id {
            return Ok((
                handle.endpoint().clone(),
                handle.server_addr().clone(),
                handle.local_addr().to_string(),
            ));
        }
    }

    if let Some(old_handle) = guard.take() {
        old_handle.stop().await;
    }

    let bind_addr = format!("127.0.0.1:{local_port}");
    let handle = start_tunnel_to_addr(state.secret_key.clone(), server_addr, &bind_addr)
        .await
        .map_err(|e| e.to_string())?;

    let ep = handle.endpoint().clone();
    let addr = handle.server_addr().clone();
    let local_str = handle.local_addr().to_string();
    *guard = Some(handle);
    Ok((ep, addr, local_str))
}

fn handle_deep_link_url_internal(
    app: &AppHandle,
    state: &AppState,
    raw_url: &str,
) -> Result<DeepLinkJoinEvent, String> {
    let mut guard = state
        .settings
        .lock()
        .map_err(|_| "settings lock poisoned".to_owned())?;
    let action = apply_deep_link_ticket(&state.data_dir, &mut guard, raw_url)
        .map_err(|err| err.to_string())?;
    drop(guard);

    match action {
        DeepLinkAction::JoinTicket {
            ticket,
            server_name,
        } => {
            push_diag_log(
                state,
                format!("Deep-link joined server '{server_name}' via dukelink://"),
            );
            let evt = DeepLinkJoinEvent {
                ticket,
                server_name,
            };
            let _ = app.emit("deep-link-join", evt.clone());
            Ok(evt)
        }
    }
}

#[tauri::command]
fn apply_deep_link_url(
    url: String,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<DeepLinkJoinEvent, String> {
    handle_deep_link_url_internal(&app, &state, &url)
}

#[tauri::command]
async fn poll_server_status(state: State<'_, AppState>) -> Result<TunnelStatusSnapshot, String> {
    let settings = snapshot_settings(&state)?;
    let profile = snapshot_profile(&state)?;
    let client_id = state.secret_key.public().to_string();
    let default_local_bind = format!("127.0.0.1:{}", settings.local_mc_port);

    let effective_ticket = settings.effective_invite_ticket(&state.data_dir);
    let mut last_error: Option<String> = None;
    let mut server_name = "Dukes Horizon".to_owned();
    let mut server_endpoint_id = String::new();
    let mut local_bind_addr = default_local_bind.clone();

    // 1. Primary: Iroh QUIC relay status/1 (works on LAN, Home mode, and external friends)
    if let Some(raw_ticket) = effective_ticket.as_deref() {
        match InviteTicket::decode(raw_ticket) {
            Ok(ticket) => {
                server_name = ticket.server_name.clone();
                server_endpoint_id = ticket.server_endpoint_id.to_string();
                match ensure_tunnel_started(&state, &ticket, settings.local_mc_port).await {
                    Ok((ep, server_addr, bind)) => {
                        local_bind_addr = bind;
                        match poll_status(&ep, &server_addr).await {
                            Ok((snap, path_kind, rtt_ms)) if snap.online => {
                                let player_names = snap.resolved_player_names();
                                return Ok(TunnelStatusSnapshot {
                                    connected: true,
                                    local_bind_addr,
                                    server_name,
                                    server_endpoint_id,
                                    client_endpoint_id: client_id,
                                    path_kind,
                                    rtt_ms,
                                    server_online: true,
                                    players_online: snap.players_online,
                                    max_players: snap.max_players,
                                    player_names,
                                    motd: snap.motd,
                                    tps: snap.tps,
                                    horizon_rev: snap
                                        .horizon_rev
                                        .or_else(|| Some(DEFAULT_HORIZON_REV.to_owned())),
                                    last_error: None,
                                });
                            }
                            Ok((_snap, _path_kind, _rtt_ms)) => {
                                last_error = Some("Relay reported server offline".to_owned());
                            }
                            Err(err) => {
                                push_diag_log(&state, format!("Relay status poll failed: {err}"));
                                last_error = Some(err.to_string());
                            }
                        }
                    }
                    Err(err) => {
                        push_diag_log(&state, format!("Tunnel start failed: {err}"));
                        last_error = Some(err);
                    }
                }
            }
            Err(err) => {
                last_error = Some(err.to_string());
            }
        }
    }

    // 2. Fallback: configured HTTP status URL (DUKE_STATUS_URL env or settings.status_url)
    let status_url = std::env::var("DUKE_STATUS_URL")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            settings
                .status_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
        });

    if let Some(url) = status_url {
        let start = Instant::now();
        match fetch_http_status(&url, Duration::from_millis(2500)).await {
            Ok(payload) if payload.online => {
                let rtt_ms = u64::try_from(start.elapsed().as_millis()).ok();
                return Ok(snapshot_from_live_payload(
                    payload,
                    local_bind_addr,
                    server_name,
                    server_endpoint_id,
                    client_id,
                    ConnectionPathKind::Direct,
                    rtt_ms,
                ));
            }
            Ok(_) => {
                last_error = Some("Status endpoint reported server offline".to_owned());
            }
            Err(err) => {
                push_diag_log(&state, format!("HTTP status fallback failed: {err}"));
                last_error = Some(err.to_string());
            }
        }
    }

    // 3. Fallback: direct Minecraft SLP ping if direct_server_addr is configured
    let direct_addr = profile
        .direct_server_addr
        .as_deref()
        .or(settings.direct_server_addr.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(addr) = direct_addr {
        let start = Instant::now();
        match query_direct_mc_slp(addr, Duration::from_millis(2000)).await {
            Ok(payload) if payload.online => {
                let rtt_ms = u64::try_from(start.elapsed().as_millis()).ok();
                return Ok(snapshot_from_live_payload(
                    payload,
                    local_bind_addr,
                    server_name,
                    server_endpoint_id,
                    client_id,
                    ConnectionPathKind::Direct,
                    rtt_ms,
                ));
            }
            Ok(_) => {}
            Err(err) => {
                push_diag_log(&state, format!("Direct SLP fallback failed: {err}"));
                last_error = Some(err.to_string());
            }
        }
    }

    // 4. Clean offline fallback
    let motd = if effective_ticket.is_none() {
        "Paste an invite ticket to connect"
    } else {
        "Server Offline"
    };
    Ok(offline_status_snapshot(
        local_bind_addr,
        server_name,
        server_endpoint_id,
        client_id,
        motd,
        last_error,
    ))
}

fn emit_prepare_progress(app: &AppHandle, progress: ResourcePrepareProgress) {
    let pct = (progress.fraction.clamp(0.0, 1.0) * 100.0).round() as usize;
    let permille = (progress.fraction.clamp(0.0, 1.0) * 1000.0).round() as u64;
    let _ = app.emit(
        "sync-progress",
        SyncProgressEvent {
            stage: if permille >= 1000 {
                "complete".to_owned()
            } else {
                "prepare".to_owned()
            },
            current_file: progress.message,
            files_done: pct,
            files_total: 100,
            bytes_done: permille,
            bytes_total: 1000,
            mbps: 0.0,
        },
    );
}

#[tauri::command]
async fn launch_horizon_client(
    player_name: Option<String>,
    install_dir: Option<String>,
    server_addr: Option<String>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<SpawnedHorizon, String> {
    let settings = snapshot_settings(&state)?;
    let profile = snapshot_profile(&state)?;

    let effective_name = player_name
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| profile.player_name.clone());
    validate_username(&effective_name).map_err(|e| e.to_string())?;

    let install_root = install_dir
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or(profile.horizon_install_dir.clone())
        .or(settings.instance_dir.clone())
        .or_else(|| {
            detect_horizon_installs(&state.data_dir)
                .into_iter()
                .next()
                .map(|h| h.install_root)
        })
        .unwrap_or_else(|| state.data_dir.join("instance"));

    let (target_server, server_name) = if let Some(explicit) = server_addr
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or(profile.direct_server_addr.clone())
        .or(settings.direct_server_addr.clone())
    {
        (explicit, "Dukes Horizon MC 26.3".to_owned())
    } else if let Some(raw_ticket) = settings.effective_invite_ticket(&state.data_dir) {
        let ticket = InviteTicket::decode(&raw_ticket).map_err(|e| e.to_string())?;
        let (_, _, local_bind) =
            ensure_tunnel_started(&state, &ticket, settings.local_mc_port).await?;
        (local_bind, ticket.server_name)
    } else {
        (
            format!("127.0.0.1:{}", settings.local_mc_port),
            "Dukes Horizon MC 26.4.1".to_owned(),
        )
    };

    let layout = resolve_horizon_layout(&install_root);
    let client_bin = layout.client_bin.ok_or_else(|| {
        format!(
            "horizon-client executable not found in {}",
            install_root.display()
        )
    })?;
    let resolved = resolve_or_prepare_resources(&install_root, &client_bin, |progress| {
        emit_prepare_progress(&app, progress);
    })
    .await
    .map_err(|e| e.to_string())?;

    let spawned = spawn_horizon_client_with_resources(
        &install_root,
        Some(&resolved.resources_dir),
        &effective_name,
        &server_name,
        &target_server,
    )
    .map_err(|e| e.to_string())?;

    push_diag_log(
        &state,
        format!(
            "Launched horizon-client (pid={:?}, name={}, server={})",
            spawned.pid, spawned.player_name, spawned.server_addr
        ),
    );
    Ok(spawned)
}

#[tauri::command]
fn get_diagnostic_logs(state: State<'_, AppState>) -> Vec<String> {
    snapshot_logs(&state)
}

#[tauri::command]
async fn sync_and_play(app: AppHandle, state: State<'_, AppState>) -> Result<PlayResult, String> {
    let settings = snapshot_settings(&state)?;
    let profile = snapshot_profile(&state)?;
    let effective_ticket = settings.effective_invite_ticket(&state.data_dir);
    let raw_ticket = effective_ticket
        .as_deref()
        .ok_or_else(|| "Please save a duke1: invite ticket first".to_owned())?;
    let ticket = InviteTicket::decode(raw_ticket).map_err(|e| e.to_string())?;
    let player_name = if !profile.player_name.trim().is_empty() {
        profile.player_name.clone()
    } else {
        settings.username.clone()
    };
    validate_username(&player_name).map_err(|e| e.to_string())?;

    let (ep, server_addr, local_bind) =
        ensure_tunnel_started(&state, &ticket, settings.local_mc_port).await?;
    let install_root = profile
        .horizon_install_dir
        .or(settings.instance_dir)
        .or_else(|| {
            detect_horizon_installs(&state.data_dir)
                .into_iter()
                .next()
                .map(|h| h.install_root)
        })
        .unwrap_or_else(|| state.data_dir.join("instance"));

    let layout = resolve_horizon_layout(&install_root);
    push_diag_log(
        &state,
        format!(
            "Syncing Horizon pack into {} via {}",
            layout.game_dir.display(),
            local_bind
        ),
    );

    let sync_summary = sync_pack_over_quic(&ep, &server_addr, &layout.game_dir, |evt| {
        let _ = app.emit("sync-progress", evt);
    })
    .await
    .map_err(|e| e.to_string())?;

    push_diag_log(
        &state,
        format!(
            "Sync complete: {} downloaded, {} skipped ({} bytes)",
            sync_summary.downloaded_files,
            sync_summary.skipped_files,
            sync_summary.bytes_downloaded
        ),
    );

    let launch_outcome = launch_and_watch_horizon(
        &install_root,
        &player_name,
        &ticket.server_name,
        settings.local_mc_port,
        &ep,
        &server_addr,
        |progress| emit_prepare_progress(&app, progress),
    )
    .await
    .map_err(|e| e.to_string())?;

    Ok(PlayResult {
        sync: sync_summary,
        launch: launch_outcome,
    })
}

#[tauri::command]
async fn stop_tunnel(state: State<'_, AppState>) -> Result<(), String> {
    let maybe_handle = {
        let mut guard = state.tunnel.lock().await;
        guard.take()
    };
    if let Some(handle) = maybe_handle {
        handle.stop().await;
    }
    Ok(())
}

fn main() {
    // Line 1: install panic hook and Win32 SEH filter before anything else executes.
    install_crash_handlers();

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let data_dir = resolve_data_dir();
    if let Err(err) = fs::create_dir_all(&data_dir) {
        error!(error = %err, dir = %data_dir.display(), "failed to create data directory");
        append_crash_log(&format!(
            "FATAL create_dir_all({}): {err}\n",
            data_dir.display()
        ));
        std::process::exit(1);
    }

    let secret_key = match load_or_create_client_key(&data_dir) {
        Ok(k) => k,
        Err(err) => {
            error!(error = %err, "failed to load or create client identity key");
            append_crash_log(&format!("FATAL load_or_create_client_key: {err}\n"));
            std::process::exit(1);
        }
    };

    let settings = match load_settings(&data_dir) {
        Ok(s) => s,
        Err(err) => {
            warn!(error = %err, "failed to load settings.json, falling back to defaults");
            ClientSettings::default()
        }
    };

    let mut profile = match load_profile(&data_dir) {
        Ok(p) => p,
        Err(err) => {
            warn!(error = %err, "failed to load profile.toml, falling back to defaults");
            PlayerProfile::default()
        }
    };
    if profile.player_name == "Player" && settings.username != "Player" {
        profile.player_name = settings.username.clone();
    }

    info!(
        client_id = %secret_key.public(),
        data_dir = %data_dir.display(),
        "starting duke-link client"
    );

    let tunnel = Arc::new(AsyncMutex::new(None));
    let tunnel_for_exit = Arc::clone(&tunnel);

    let initial_logs = vec![format!(
        "duke-link initialized (horizon_rev={}, endpoint={})",
        DEFAULT_HORIZON_REV,
        secret_key.public()
    )];

    let app_state = AppState {
        data_dir,
        secret_key,
        settings: Mutex::new(settings),
        profile: Mutex::new(profile),
        diagnostic_logs: Mutex::new(initial_logs),
        tunnel,
    };

    let app = match tauri::Builder::default()
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(app_state)
        .setup(|app| {
            let handle = app.handle().clone();
            if let Ok(Some(urls)) = app.deep_link().get_current() {
                let state = app.state::<AppState>();
                for url in urls {
                    if let Err(err) = handle_deep_link_url_internal(&handle, &state, url.as_str()) {
                        warn!(error = %err, url = %url, "ignored invalid startup deep link");
                    }
                }
            }
            let handle_for_cb = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                let state = handle_for_cb.state::<AppState>();
                for url in event.urls() {
                    if let Err(err) =
                        handle_deep_link_url_internal(&handle_for_cb, &state, url.as_str())
                    {
                        warn!(error = %err, url = %url, "ignored invalid deep link");
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_client_state,
            save_config,
            apply_deep_link_url,
            poll_server_status,
            launch_horizon_client,
            get_diagnostic_logs,
            sync_and_play,
            stop_tunnel
        ])
        .build(tauri::generate_context!())
    {
        Ok(app) => app,
        Err(err) => {
            error!(error = %err, "failed to build Tauri application");
            append_crash_log(&format!("FATAL tauri::Builder::build: {err}\n"));
            std::process::exit(1);
        }
    };

    app.run(move |_app_handle, event| {
        if let RunEvent::Exit = event {
            let tunnel_ref = Arc::clone(&tunnel_for_exit);
            tauri::async_runtime::block_on(async move {
                let maybe_handle = {
                    let mut guard = tunnel_ref.lock().await;
                    guard.take()
                };
                if let Some(handle) = maybe_handle {
                    handle.stop().await;
                }
            });
        }
    });
}
