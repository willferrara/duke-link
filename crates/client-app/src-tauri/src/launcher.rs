use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use iroh::{Endpoint, EndpointAddr};
use serde::{Deserialize, Serialize};
use shared_protocol::manifest::{atomic_write_bytes, ManifestError};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tracing::{info, warn};

use crate::tunnel::upload_crash_log;

/// Structured error code prefix returned when Minecraft 26.4.1 resources are not prepared yet.
pub const RESOURCES_NOT_PREPARED_CODE: &str = "RESOURCES_NOT_PREPARED";

/// Target Minecraft version pinned by Horizon 26.4.1.
pub const TARGET_MINECRAFT_VERSION: &str = "26.4.1";

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Live progress update emitted while `horizon-prepare --prepare --complete --progress json` runs.
#[derive(Debug, Clone, PartialEq)]
pub struct ResourcePrepareProgress {
    pub message: String,
    pub fraction: f64,
}

/// How Horizon prepared resources were satisfied prior to launching `horizon-client`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceResolutionSource {
    AlreadyPrepared,
    LinkedExisting(PathBuf),
    ReusedExisting(PathBuf),
    PreparedLocally,
    SkippedNoPreparer,
}

/// Resolved Horizon resources directory ready for `--resources <dir>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedResources {
    pub resources_dir: PathBuf,
    pub source: ResourceResolutionSource,
}

/// Supported existing Minecraft launcher installations usable by `horizon-prepare`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LauncherKind {
    VanillaMinecraft,
    PrismLauncher,
    ModrinthApp,
}

/// Detected local Minecraft / launcher directory with optional assets path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedInstall {
    pub kind: LauncherKind,
    pub root_dir: PathBuf,
    pub assets_dir: Option<PathBuf>,
}

/// Resolved directory layout for a Horizon MC 26.3 installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HorizonLayout {
    pub install_root: PathBuf,
    pub client_bin: Option<PathBuf>,
    pub resources_dir: PathBuf,
    pub game_dir: PathBuf,
}

/// Metadata returned after spawning `horizon-client` directly via Tauri IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpawnedHorizon {
    pub pid: Option<u32>,
    pub client_bin: PathBuf,
    pub resources_dir: PathBuf,
    pub game_dir: PathBuf,
    pub player_name: String,
    pub server_addr: String,
}

/// Result returned when `horizon-client` finishes execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchOutcome {
    pub exit_code: i32,
    pub crash_log_uploaded: Option<String>,
}

/// Typed errors for launcher detection, `servers.dat` writing, and process execution.
#[derive(Debug, Error)]
pub enum LauncherError {
    #[error("invalid username '{0}': must be 3-16 ASCII letters, digits, or underscores")]
    InvalidUsername(String),
    #[error("atomic file write failed: {0}")]
    Manifest(#[from] ManifestError),
    #[error("horizon-client executable not found in {0}")]
    ClientBinaryNotFound(PathBuf),
    #[error("RESOURCES_NOT_PREPARED: {0}")]
    ResourcesNotPrepared(String),
    #[error("failed to spawn horizon-client: {0}")]
    Spawn(#[from] std::io::Error),
}

/// Validates a Minecraft/Horizon player username (3..=16 ASCII alphanumeric or `_`).
pub fn validate_username(username: &str) -> Result<(), LauncherError> {
    let trimmed = username.trim();
    if trimmed.len() < 3
        || trimmed.len() > 16
        || !trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(LauncherError::InvalidUsername(username.to_owned()));
    }
    Ok(())
}

/// Pure, deterministic detector for Vanilla `.minecraft`, Prism Launcher, and Modrinth App
/// installations given optional `app_data` (`%APPDATA%`) and `home_dir` roots.
pub fn detect_minecraft_installs_in(
    app_data: Option<&Path>,
    home_dir: Option<&Path>,
) -> Vec<DetectedInstall> {
    let mut found = Vec::new();

    if let Some(roaming) = app_data {
        let candidates = [
            (LauncherKind::VanillaMinecraft, roaming.join(".minecraft")),
            (LauncherKind::PrismLauncher, roaming.join("PrismLauncher")),
            (LauncherKind::ModrinthApp, roaming.join("ModrinthApp")),
            (
                LauncherKind::ModrinthApp,
                roaming.join("com.modrinth.theseus"),
            ),
        ];
        for (kind, root) in candidates {
            if root.is_dir() && !found.iter().any(|d: &DetectedInstall| d.root_dir == root) {
                let assets = root.join("assets");
                found.push(DetectedInstall {
                    kind,
                    root_dir: root,
                    assets_dir: assets.is_dir().then_some(assets),
                });
            }
        }
    }

    if let Some(home) = home_dir {
        let local_share = home.join(".local").join("share");
        let candidates = [
            (LauncherKind::VanillaMinecraft, home.join(".minecraft")),
            (
                LauncherKind::PrismLauncher,
                local_share.join("PrismLauncher"),
            ),
            (LauncherKind::ModrinthApp, local_share.join("ModrinthApp")),
            (
                LauncherKind::ModrinthApp,
                local_share.join("com.modrinth.theseus"),
            ),
        ];
        for (kind, root) in candidates {
            if root.is_dir() && !found.iter().any(|d: &DetectedInstall| d.root_dir == root) {
                let assets = root.join("assets");
                found.push(DetectedInstall {
                    kind,
                    root_dir: root,
                    assets_dir: assets.is_dir().then_some(assets),
                });
            }
        }
    }

    found
}

/// Auto-detects installed `.minecraft`, Prism Launcher, and Modrinth App directories on this host.
pub fn detect_minecraft_installs() -> Vec<DetectedInstall> {
    let app_data = std::env::var_os("APPDATA").map(PathBuf::from);
    let home_dir = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    detect_minecraft_installs_in(app_data.as_deref(), home_dir.as_deref())
}

/// Encodes a minimal valid uncompressed Minecraft NBT `servers.dat` pointing to `host_port`.
pub fn encode_servers_dat_nbt(server_name: &str, host_port: &str) -> Vec<u8> {
    fn write_string(buf: &mut Vec<u8>, s: &str) {
        let bytes = s.as_bytes();
        let len = u16::try_from(bytes.len()).unwrap_or(u16::MAX);
        buf.extend_from_slice(&len.to_be_bytes());
        buf.extend_from_slice(&bytes[..usize::from(len)]);
    }

    let mut buf = Vec::with_capacity(128);
    // Root TAG_Compound ("")
    buf.push(10);
    write_string(&mut buf, "");

    // TAG_List ("servers") of TAG_Compound (10), length 1
    buf.push(9);
    write_string(&mut buf, "servers");
    buf.push(10);
    buf.extend_from_slice(&1i32.to_be_bytes());

    // Entry compound: TAG_String("name")
    buf.push(8);
    write_string(&mut buf, "name");
    write_string(&mut buf, server_name);

    // TAG_String("ip")
    buf.push(8);
    write_string(&mut buf, "ip");
    write_string(&mut buf, host_port);

    // TAG_Byte("acceptTextures") = 1
    buf.push(1);
    write_string(&mut buf, "acceptTextures");
    buf.push(1);

    // End entry compound + End root compound
    buf.push(0);
    buf.push(0);
    buf
}

/// Atomically writes `servers.dat` inside `instance_dir` pointing to `host_port` (e.g. `127.0.0.1:25565`).
pub fn write_local_servers_dat(
    instance_dir: &Path,
    server_name: &str,
    host_port: &str,
) -> Result<PathBuf, LauncherError> {
    let path = instance_dir.join("servers.dat");
    let bytes = encode_servers_dat_nbt(server_name, host_port);
    atomic_write_bytes(&path, &bytes)?;
    Ok(path)
}

/// Locates `horizon-client.exe` (Windows) or `horizon-client` (Unix) inside `install_root`
/// (supporting `client/horizon-windows-x64/`, `horizon-windows-x64/`, `client/`, or root)
/// or beside the `duke-link` executable.
pub fn locate_horizon_client(install_root: &Path) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "horizon-client.exe"
    } else {
        "horizon-client"
    };

    let candidates = [
        install_root
            .join("dist")
            .join("native-client")
            .join(bin_name),
        install_root
            .join("game")
            .join("dist")
            .join("native-client")
            .join(bin_name),
        install_root
            .join("client")
            .join("horizon-windows-x64")
            .join(bin_name),
        install_root.join("horizon-windows-x64").join(bin_name),
        install_root.join("client").join(bin_name),
        install_root.join(bin_name),
    ];

    for candidate in candidates {
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [
                dir.join(bin_name),
                dir.join("client")
                    .join("horizon-windows-x64")
                    .join(bin_name),
            ] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

/// Resolves the Horizon `resources` and `game` directories and binary path for `install_root`.
pub fn resolve_horizon_layout(install_root: &Path) -> HorizonLayout {
    let client_bin = locate_horizon_client(install_root);
    let resources_dir = install_root.join("resources");
    let game_dir = if install_root.join("game").is_dir()
        || install_root.join("client").is_dir()
        || !install_root.join("horizon-mods").is_dir()
    {
        install_root.join("game")
    } else {
        install_root.to_path_buf()
    };

    HorizonLayout {
        install_root: install_root.to_path_buf(),
        client_bin,
        resources_dir,
        game_dir,
    }
}

/// Pure, deterministic detector for Horizon MC 26.3 installations given candidate roots.
pub fn detect_horizon_installs_in(roots: &[PathBuf]) -> Vec<HorizonLayout> {
    let mut found = Vec::new();
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let layout = resolve_horizon_layout(root);
        let has_marker = layout.client_bin.is_some()
            || layout.resources_dir.is_dir()
            || layout.game_dir.join("horizon-mods").is_dir()
            || root.join("horizon-mods").is_dir();
        if has_marker
            && !found
                .iter()
                .any(|existing: &HorizonLayout| existing.install_root == layout.install_root)
        {
            found.push(layout);
        }
    }
    found
}

/// Auto-detects Horizon MC 26.3 installations in standard portable and user locations.
pub fn detect_horizon_installs(data_dir: &Path) -> Vec<HorizonLayout> {
    let mut roots = vec![data_dir.join("horizon"), data_dir.join("instance")];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.join("horizon"));
            roots.push(dir.to_path_buf());
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        let home_path = PathBuf::from(home);
        roots.push(home_path.join("dukes-playtest"));
        roots.push(home_path.join("horizon"));
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(local_app_data).join("dukes-horizon"));
    }
    detect_horizon_installs_in(&roots)
}

/// Builds the exact zero-Microsoft-login CLI arguments for `horizon-client`:
/// `--resources <dir> --game-dir <dir> --name <player_name> --server <server_addr>`.
pub fn build_horizon_launch_args(
    resources_dir: &Path,
    game_dir: &Path,
    player_name: &str,
    server_addr: &str,
) -> Vec<OsString> {
    vec![
        OsString::from("--resources"),
        resources_dir.as_os_str().to_os_string(),
        OsString::from("--game-dir"),
        game_dir.as_os_str().to_os_string(),
        OsString::from("--name"),
        OsString::from(player_name.trim()),
        OsString::from("--server"),
        OsString::from(server_addr.trim()),
    ]
}

/// Locates `horizon-prepare.exe` (Windows) or `horizon-prepare` (Unix) inside `native_client_dir`.
pub fn locate_horizon_prepare(native_client_dir: &Path) -> Option<PathBuf> {
    let bin_name = if cfg!(windows) {
        "horizon-prepare.exe"
    } else {
        "horizon-prepare"
    };
    let candidate = native_client_dir.join(bin_name);
    candidate.is_file().then_some(candidate)
}

fn push_unique_dir(dest: &mut Vec<PathBuf>, dir: PathBuf) {
    if dir.is_dir() && !dest.iter().any(|existing| existing == &dir) {
        dest.push(dir);
    }
}

fn has_resource_marker(dir: &Path) -> bool {
    dir.join("horizon-resources.json").is_file() || dir.join("horizon-prepare.json").is_file()
}

fn collect_subdirs_sorted_desc(parent: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
    dirs
}

/// Pure, deterministic collector for candidate Horizon prepared resource directories
/// across `<native_client_dir>/.local/horizon-client/*` and standard Horizon Launcher
/// `%APPDATA%` / `%LOCALAPPDATA%` / `$HOME/.local/share` locations.
pub fn collect_horizon_resource_candidates_in(
    native_client_dir: &Path,
    app_data: Option<&Path>,
    local_app_data: Option<&Path>,
    home_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut raw = Vec::new();

    // 1. Local cache inside native_client_dir/.local/horizon-client/*
    let native_local_hc = native_client_dir.join(".local").join("horizon-client");
    for sub in collect_subdirs_sorted_desc(&native_local_hc) {
        push_unique_dir(&mut raw, sub);
    }
    push_unique_dir(&mut raw, native_local_hc);

    // 2. Standard Horizon Launcher data roots (%APPDATA%, %LOCALAPPDATA%, ~/.local/share)
    let mut launcher_bases = Vec::new();
    if let Some(roaming) = app_data {
        launcher_bases.push(roaming.to_path_buf());
    }
    if let Some(local) = local_app_data {
        if !launcher_bases.iter().any(|b| b == local) {
            launcher_bases.push(local.to_path_buf());
        }
    }
    if let Some(home) = home_dir {
        let local_share = home.join(".local").join("share");
        if !launcher_bases.iter().any(|b| b == &local_share) {
            launcher_bases.push(local_share);
        }
    }

    for base in launcher_bases {
        let hl_root = base.join("horizon-launcher");
        // versions/<ver>/.local/horizon-client/<mc_ver> and versions/<ver>/resources
        let versions_dir = hl_root.join("versions");
        let mut version_dirs = collect_subdirs_sorted_desc(&versions_dir);
        // Prioritize matching 26.4.1 / fbf1ec3 builds first so the first check hits immediately.
        version_dirs.sort_by_key(|p| {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if name.contains("fbf1ec3") || name.contains(TARGET_MINECRAFT_VERSION) {
                0u8
            } else {
                1u8
            }
        });
        for ver_dir in version_dirs {
            let hc_dir = ver_dir.join(".local").join("horizon-client");
            for sub in collect_subdirs_sorted_desc(&hc_dir) {
                push_unique_dir(&mut raw, sub);
            }
            push_unique_dir(&mut raw, ver_dir.join("resources"));
        }

        // Top-level horizon-launcher/resources and horizon/resources
        for res_root in [
            hl_root.join("resources"),
            base.join("horizon").join("resources"),
        ] {
            for sub in collect_subdirs_sorted_desc(&res_root) {
                push_unique_dir(&mut raw, sub);
            }
            push_unique_dir(&mut raw, res_root);
        }
    }

    // Prioritize candidates that already have Horizon's prepared resource marker JSON.
    let mut prioritized = Vec::with_capacity(raw.len());
    for dir in &raw {
        if has_resource_marker(dir) {
            prioritized.push(dir.clone());
        }
    }
    for dir in raw {
        if !prioritized.iter().any(|existing| existing == &dir) {
            prioritized.push(dir);
        }
    }
    prioritized
}

/// Collects candidate prepared Horizon resource directories from the current host environment.
pub fn collect_horizon_resource_candidates(native_client_dir: &Path) -> Vec<PathBuf> {
    let app_data = std::env::var_os("APPDATA").map(PathBuf::from);
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    let home_dir = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from);
    collect_horizon_resource_candidates_in(
        native_client_dir,
        app_data.as_deref(),
        local_app_data.as_deref(),
        home_dir.as_deref(),
    )
}

/// Checks whether a detected `.minecraft` or `PrismLauncher` installation contains Minecraft 26.4.1.
pub fn find_minecraft_26_4_1_install_in(
    installs: &[DetectedInstall],
) -> Option<(LauncherKind, PathBuf)> {
    for install in installs {
        match install.kind {
            LauncherKind::VanillaMinecraft => {
                let ver_dir = install
                    .root_dir
                    .join("versions")
                    .join(TARGET_MINECRAFT_VERSION);
                let ver_json = ver_dir.join(format!("{TARGET_MINECRAFT_VERSION}.json"));
                let ver_jar = ver_dir.join(format!("{TARGET_MINECRAFT_VERSION}.jar"));
                if ver_json.is_file() && ver_jar.is_file() {
                    return Some((LauncherKind::VanillaMinecraft, install.root_dir.clone()));
                }
            }
            LauncherKind::PrismLauncher => {
                let meta_json = install
                    .root_dir
                    .join("meta")
                    .join("net.minecraft")
                    .join(format!("{TARGET_MINECRAFT_VERSION}.json"));
                let client_jar = install
                    .root_dir
                    .join("libraries")
                    .join("com")
                    .join("mojang")
                    .join("minecraft")
                    .join(TARGET_MINECRAFT_VERSION)
                    .join(format!("minecraft-{TARGET_MINECRAFT_VERSION}-client.jar"));
                if meta_json.is_file() || client_jar.is_file() {
                    return Some((LauncherKind::PrismLauncher, install.root_dir.clone()));
                }
                let instances_dir = install.root_dir.join("instances");
                if let Ok(entries) = fs::read_dir(&instances_dir) {
                    for entry in entries.flatten() {
                        let mmc_pack = entry.path().join("mmc-pack.json");
                        if let Ok(text) = fs::read_to_string(&mmc_pack) {
                            if text.contains(TARGET_MINECRAFT_VERSION) {
                                return Some((
                                    LauncherKind::PrismLauncher,
                                    install.root_dir.clone(),
                                ));
                            }
                        }
                    }
                }
            }
            LauncherKind::ModrinthApp => {}
        }
    }
    None
}

fn is_java_25_home(java_home: &Path) -> bool {
    let java_bin = java_home
        .join("bin")
        .join(if cfg!(windows) { "java.exe" } else { "java" });
    if !java_bin.is_file() {
        return false;
    }
    // Fast check on release file (present in all standard JDK/JRE 25 distributions).
    if let Ok(release_txt) = fs::read_to_string(java_home.join("release")) {
        if release_txt.contains("JAVA_VERSION=\"25.") || release_txt.contains("JAVA_VERSION=\"25\"")
        {
            return true;
        }
    }
    let mut cmd = std::process::Command::new(&java_bin);
    cmd.arg("-version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(output) = cmd.output() else {
        return false;
    };
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    combined.contains("version \"25.") || combined.contains("version \"25\"")
}

/// Detects a Java 25 runtime home given an optional `JAVA_HOME` and candidate parent directories.
pub fn detect_java_25_home_in(
    java_home_env: Option<&Path>,
    vendor_roots: &[PathBuf],
) -> Option<PathBuf> {
    if let Some(env_home) = java_home_env {
        if is_java_25_home(env_home) {
            return Some(env_home.to_path_buf());
        }
    }
    for root in vendor_roots {
        for sub in collect_subdirs_sorted_desc(root) {
            let name = sub
                .file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            if name.contains("25") && is_java_25_home(&sub) {
                return Some(sub);
            }
        }
    }
    None
}

/// Auto-detects a local Java 25 runtime home on this machine.
pub fn detect_java_25_home() -> Option<PathBuf> {
    let java_home_env = std::env::var_os("JAVA_HOME").map(PathBuf::from);
    let mut vendor_roots = Vec::new();
    if cfg!(windows) {
        if let Some(pf) = std::env::var_os("ProgramFiles").map(PathBuf::from) {
            vendor_roots.push(pf.join("Eclipse Adoptium"));
            vendor_roots.push(pf.join("Java"));
            vendor_roots.push(pf.join("Microsoft"));
            vendor_roots.push(pf.join("BellSoft"));
            vendor_roots.push(pf.join("Zulu"));
        }
    } else {
        vendor_roots.push(PathBuf::from("/usr/lib/jvm"));
    }
    detect_java_25_home_in(java_home_env.as_deref(), &vendor_roots)
}

/// Creates a directory junction (Windows) or symlink (Unix) at `link_path` pointing to `target_path`.
pub fn create_directory_junction(link_path: &Path, target_path: &Path) -> std::io::Result<()> {
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if link_path.exists() {
        // Only replace an empty directory; never destroy populated user directories.
        let is_empty = fs::read_dir(link_path)
            .map(|mut it| it.next().is_none())
            .unwrap_or(false);
        if is_empty {
            fs::remove_dir(link_path)?;
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!(
                    "destination {} already exists and is non-empty",
                    link_path.display()
                ),
            ));
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let status = std::process::Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(link_path)
            .arg(target_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .status()?;
        if !status.success() {
            return Err(std::io::Error::other(format!(
                "mklink /J exited with status {status}"
            )));
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(target_path, link_path)
    }
}

/// Runs `horizon-prepare --check --root <native_client_dir> --output <output_dir>` and returns
/// `true` iff exit code is `0`.
pub async fn run_horizon_prepare_check(
    prepare_bin: &Path,
    native_client_dir: &Path,
    output_dir: &Path,
) -> Result<bool, std::io::Error> {
    let mut cmd = Command::new(prepare_bin);
    cmd.arg("--check")
        .arg("--root")
        .arg(native_client_dir)
        .arg("--output")
        .arg(output_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let status = cmd.status().await?;
    Ok(status.success())
}

#[derive(Debug, Deserialize)]
struct PrepareProgressLine {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    fraction: Option<f64>,
    #[serde(default)]
    error: Option<String>,
}

/// Pre-launch resource resolver:
/// 1. Checks `<install_root>/resources` via `horizon-prepare --check`.
/// 2. Scans candidate prepared Horizon resource directories and junction-links (or directly
///    reuses via `--resources`) the first directory that passes `--check`.
/// 3. If a local Minecraft 26.4.1 install (`.minecraft` or `PrismLauncher`) and Java 25 runtime
///    are present, runs `horizon-prepare --prepare --complete --progress json` and re-verifies `--check`.
/// 4. Otherwise returns `LauncherError::ResourcesNotPrepared` (`RESOURCES_NOT_PREPARED`).
pub async fn resolve_or_prepare_resources_with<F>(
    install_root: &Path,
    native_client_dir: &Path,
    candidates: &[PathBuf],
    mc_installs: &[DetectedInstall],
    java_25_home: Option<&Path>,
    mut on_progress: F,
) -> Result<ResolvedResources, LauncherError>
where
    F: FnMut(ResourcePrepareProgress) + Send,
{
    let layout = resolve_horizon_layout(install_root);
    let target_resources = layout.resources_dir;

    let Some(prepare_bin) = locate_horizon_prepare(native_client_dir) else {
        if target_resources.is_dir() {
            return Ok(ResolvedResources {
                resources_dir: target_resources,
                source: ResourceResolutionSource::SkippedNoPreparer,
            });
        }
        return Err(LauncherError::ResourcesNotPrepared(
            "First-time setup: Open Horizon Launcher once to prepare Minecraft 26.4.1, then click JOIN SERVER again."
                .to_owned(),
        ));
    };

    // Fast path: <instance_dir>/resources is already valid.
    if run_horizon_prepare_check(&prepare_bin, native_client_dir, &target_resources)
        .await
        .unwrap_or(false)
    {
        return Ok(ResolvedResources {
            resources_dir: target_resources,
            source: ResourceResolutionSource::AlreadyPrepared,
        });
    }

    // Step (a): Auto-scan standard Horizon Launcher prepared resource paths.
    for candidate in candidates {
        if candidate == &target_resources || !candidate.is_dir() {
            continue;
        }
        if run_horizon_prepare_check(&prepare_bin, native_client_dir, candidate)
            .await
            .unwrap_or(false)
        {
            info!(
                candidate = %candidate.display(),
                target = %target_resources.display(),
                "found existing prepared Horizon 26.4.1 resources"
            );
            if create_directory_junction(&target_resources, candidate).is_ok()
                && run_horizon_prepare_check(&prepare_bin, native_client_dir, &target_resources)
                    .await
                    .unwrap_or(false)
            {
                return Ok(ResolvedResources {
                    resources_dir: target_resources,
                    source: ResourceResolutionSource::LinkedExisting(candidate.clone()),
                });
            }
            // Fallback with zero disk duplication: horizon-client supports --resources <valid_path>.
            return Ok(ResolvedResources {
                resources_dir: candidate.clone(),
                source: ResourceResolutionSource::ReusedExisting(candidate.clone()),
            });
        }
    }

    // Step (b): Auto-prepare if local Minecraft 26.4.1 (.minecraft or PrismLauncher) + Java 25 exist.
    if let (Some((mc_kind, mc_root)), Some(java_home)) =
        (find_minecraft_26_4_1_install_in(mc_installs), java_25_home)
    {
        info!(
            mc_kind = ?mc_kind,
            mc_root = %mc_root.display(),
            java_home = %java_home.display(),
            output = %target_resources.display(),
            "preparing Horizon 26.4.1 resources automatically"
        );
        on_progress(ResourcePrepareProgress {
            message: "Preparing Minecraft 26.4.1 resources...".to_owned(),
            fraction: 0.02,
        });

        let mut cmd = Command::new(&prepare_bin);
        cmd.arg("--prepare")
            .arg("--complete")
            .arg("--progress")
            .arg("json")
            .arg("--root")
            .arg(native_client_dir)
            .arg("--output")
            .arg(&target_resources)
            .arg("--java-home")
            .arg(java_home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        match mc_kind {
            LauncherKind::VanillaMinecraft => {
                cmd.arg("--minecraft-dir").arg(&mc_root);
            }
            LauncherKind::PrismLauncher => {
                cmd.arg("--prism-dir").arg(&mc_root);
            }
            LauncherKind::ModrinthApp => {}
        }
        #[cfg(windows)]
        {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        if let Ok(mut child) = cmd.spawn() {
            let mut last_fraction = 0.02_f64;
            let mut last_message = "Preparing Minecraft 26.4.1 resources...".to_owned();
            if let Some(stdout) = child.stdout.take() {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if let Ok(parsed) = serde_json::from_str::<PrepareProgressLine>(trimmed) {
                        if let Some(err) = parsed.error {
                            warn!(error = %err, "horizon-prepare reported error");
                        }
                        if let Some(msg) = parsed.message {
                            if !msg.trim().is_empty() {
                                last_message = msg;
                            }
                        }
                        if let Some(frac) = parsed.fraction {
                            last_fraction = frac.clamp(0.0, 1.0);
                        }
                        on_progress(ResourcePrepareProgress {
                            message: last_message.clone(),
                            fraction: last_fraction,
                        });
                    }
                }
            }

            if let Ok(status) = child.wait().await {
                if status.success()
                    && run_horizon_prepare_check(&prepare_bin, native_client_dir, &target_resources)
                        .await
                        .unwrap_or(false)
                {
                    on_progress(ResourcePrepareProgress {
                        message: "Minecraft 26.4.1 resources ready".to_owned(),
                        fraction: 1.0,
                    });
                    return Ok(ResolvedResources {
                        resources_dir: target_resources,
                        source: ResourceResolutionSource::PreparedLocally,
                    });
                }
            }
        }
    }

    // Step (c): Structured error instead of spawning horizon-client into the raw Horizon popup.
    Err(LauncherError::ResourcesNotPrepared(
        "First-time setup: Open Horizon Launcher once to prepare Minecraft 26.4.1, then click JOIN SERVER again."
            .to_owned(),
    ))
}

/// Resolves or prepares Horizon 26.4.1 resources for `install_root` using host environment paths.
pub async fn resolve_or_prepare_resources<F>(
    install_root: &Path,
    client_bin: &Path,
    on_progress: F,
) -> Result<ResolvedResources, LauncherError>
where
    F: FnMut(ResourcePrepareProgress) + Send,
{
    let native_client_dir = client_bin.parent().unwrap_or(install_root);
    let candidates = collect_horizon_resource_candidates(native_client_dir);
    let mc_installs = detect_minecraft_installs();
    let java_25 = detect_java_25_home();
    resolve_or_prepare_resources_with(
        install_root,
        native_client_dir,
        &candidates,
        &mc_installs,
        java_25.as_deref(),
        on_progress,
    )
    .await
}

/// Spawns `horizon-client` non-blockingly for one-click friend launch via Tauri IPC,
/// using an explicit `resources_dir` override when provided.
pub fn spawn_horizon_client_with_resources(
    install_root: &Path,
    resources_override: Option<&Path>,
    player_name: &str,
    server_name: &str,
    server_addr: &str,
) -> Result<SpawnedHorizon, LauncherError> {
    validate_username(player_name)?;
    let layout = resolve_horizon_layout(install_root);
    let client_bin = layout
        .client_bin
        .clone()
        .ok_or_else(|| LauncherError::ClientBinaryNotFound(install_root.to_path_buf()))?;
    let resources_dir = resources_override
        .map(Path::to_path_buf)
        .unwrap_or(layout.resources_dir);

    let _ = fs::create_dir_all(&layout.game_dir);
    write_local_servers_dat(&layout.game_dir, server_name, server_addr)?;

    let args =
        build_horizon_launch_args(&resources_dir, &layout.game_dir, player_name, server_addr);

    info!(
        bin = %client_bin.display(),
        resources = %resources_dir.display(),
        player_name = %player_name.trim(),
        server_addr = %server_addr.trim(),
        "spawning horizon-client"
    );

    let child = std::process::Command::new(&client_bin)
        .current_dir(&layout.game_dir)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    Ok(SpawnedHorizon {
        pid: Some(child.id()),
        client_bin,
        resources_dir,
        game_dir: layout.game_dir,
        player_name: player_name.trim().to_owned(),
        server_addr: server_addr.trim().to_owned(),
    })
}

/// Spawns `horizon-client` non-blockingly for one-click friend launch via Tauri IPC.
pub fn spawn_horizon_client(
    install_root: &Path,
    player_name: &str,
    server_name: &str,
    server_addr: &str,
) -> Result<SpawnedHorizon, LauncherError> {
    spawn_horizon_client_with_resources(install_root, None, player_name, server_name, server_addr)
}

/// Spawns `horizon-client` pointed at `127.0.0.1:<local_port>`, watches its exit code, and
/// automatically uploads crash output over `duke-link/status/1` on non-zero exit.
pub async fn launch_and_watch_horizon<F>(
    install_root: &Path,
    username: &str,
    server_name: &str,
    local_port: u16,
    endpoint: &Endpoint,
    server_addr: &EndpointAddr,
    on_prepare_progress: F,
) -> Result<LaunchOutcome, LauncherError>
where
    F: FnMut(ResourcePrepareProgress) + Send,
{
    validate_username(username)?;
    let host_port = format!("127.0.0.1:{local_port}");
    let layout = resolve_horizon_layout(install_root);
    let _ = fs::create_dir_all(&layout.game_dir);
    write_local_servers_dat(&layout.game_dir, server_name, &host_port)?;

    let client_bin = layout
        .client_bin
        .ok_or_else(|| LauncherError::ClientBinaryNotFound(install_root.to_path_buf()))?;

    let resolved =
        resolve_or_prepare_resources(install_root, &client_bin, on_prepare_progress).await?;

    let args = build_horizon_launch_args(
        &resolved.resources_dir,
        &layout.game_dir,
        username,
        &host_port,
    );

    info!(
        bin = %client_bin.display(),
        resources = %resolved.resources_dir.display(),
        source = ?resolved.source,
        %username,
        %host_port,
        "launching horizon-client"
    );

    let output = Command::new(&client_bin)
        .current_dir(&layout.game_dir)
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    let exit_code = output.status.code().unwrap_or(-1);
    if exit_code == 0 {
        return Ok(LaunchOutcome {
            exit_code: 0,
            crash_log_uploaded: None,
        });
    }

    warn!(
        exit_code,
        "horizon-client exited with non-zero status; collecting crash report"
    );
    let crash_payload =
        collect_crash_report(&layout.game_dir, exit_code, &output.stdout, &output.stderr);
    let uploaded =
        match upload_crash_log(endpoint, server_addr, "horizon-client", &crash_payload).await {
            Ok((stored_name, bytes)) => {
                info!(%stored_name, bytes, "auto-uploaded crash log to relay-daemon");
                Some(stored_name)
            }
            Err(err) => {
                warn!(error = %err, "failed to upload crash log");
                None
            }
        };

    Ok(LaunchOutcome {
        exit_code,
        crash_log_uploaded: uploaded,
    })
}

fn collect_crash_report(
    instance_dir: &Path,
    exit_code: i32,
    stdout: &[u8],
    stderr: &[u8],
) -> String {
    let mut report = format!("horizon-client exit_code={exit_code}\n");

    let latest_log = instance_dir.join("logs").join("latest.log");
    if let Ok(content) = fs::read_to_string(&latest_log) {
        report.push_str("\n=== logs/latest.log ===\n");
        report.push_str(&content);
    }

    if !stderr.is_empty() {
        report.push_str("\n=== stderr ===\n");
        report.push_str(&String::from_utf8_lossy(stderr));
    }
    if !stdout.is_empty() {
        report.push_str("\n=== stdout ===\n");
        report.push_str(&String::from_utf8_lossy(stdout));
    }

    report
}
