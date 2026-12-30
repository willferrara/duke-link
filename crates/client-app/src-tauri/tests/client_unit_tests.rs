use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use duke_link_client::deeplink::{apply_deep_link_ticket, parse_dukelink_url, DeepLinkAction};
use duke_link_client::launcher::{
    build_horizon_launch_args, collect_horizon_resource_candidates_in, create_directory_junction,
    detect_horizon_installs_in, detect_java_25_home_in, detect_minecraft_installs_in,
    encode_servers_dat_nbt, find_minecraft_26_4_1_install_in, locate_horizon_client,
    resolve_horizon_layout, resolve_or_prepare_resources_with, validate_username,
    write_local_servers_dat, DetectedInstall, LauncherError, LauncherKind,
    RESOURCES_NOT_PREPARED_CODE,
};
use duke_link_client::settings::{
    default_relay_ticket, load_profile, load_settings, save_profile_atomic, ClientSettings,
    PlayerProfile, DEFAULT_OMEN_RELAY_TICKET,
};
use duke_link_client::sync::{
    map_horizon_target_rel_path, plan_manifest_delta, resolve_safe_instance_path,
    sync_manifest_from_local_pack, SyncAction,
};
use iroh::SecretKey;
use shared_protocol::allowlist::InviteTicket;
use shared_protocol::config_overlay::BaselineStore;
use shared_protocol::manifest::{
    build_horizon_pack_manifest, compute_file_blake3, FileEntry, FileRole, PackManifest,
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn make_temp_dir(label: &str) -> PathBuf {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "duke_link_client_unit_{}_{}_{}",
        std::process::id(),
        seq,
        label
    ));
    let _ = fs::remove_dir_all(&dir);
    assert!(
        fs::create_dir_all(&dir).is_ok(),
        "failed to create temp dir: {}",
        dir.display()
    );
    dir
}

#[test]
fn test_detect_minecraft_prism_and_modrinth_installs() {
    let root = make_temp_dir("detect_installs");
    let app_data = root.join("Roaming");
    let home_dir = root.join("Home");

    // Populate Roaming: .minecraft (with assets), PrismLauncher (no assets), ModrinthApp (with assets)
    let mc_root = app_data.join(".minecraft");
    let mc_assets = mc_root.join("assets");
    let prism_root = app_data.join("PrismLauncher");
    let modrinth_root = app_data.join("ModrinthApp");
    let modrinth_assets = modrinth_root.join("assets");

    fs::create_dir_all(&mc_assets).expect("create .minecraft/assets");
    fs::create_dir_all(&prism_root).expect("create PrismLauncher");
    fs::create_dir_all(&modrinth_assets).expect("create ModrinthApp/assets");

    // Also populate Linux-style home PrismLauncher to verify both roots are scanned.
    let home_theseus = home_dir
        .join(".local")
        .join("share")
        .join("com.modrinth.theseus");
    fs::create_dir_all(&home_theseus).expect("create linux theseus dir");

    let installs = detect_minecraft_installs_in(Some(&app_data), Some(&home_dir));
    assert_eq!(installs.len(), 4);

    let mc = installs
        .iter()
        .find(|i| i.kind == LauncherKind::VanillaMinecraft)
        .expect("vanilla minecraft detected");
    assert_eq!(mc.root_dir, mc_root);
    assert_eq!(mc.assets_dir, Some(mc_assets));

    let prism = installs
        .iter()
        .find(|i| i.kind == LauncherKind::PrismLauncher)
        .expect("prism launcher detected");
    assert_eq!(prism.root_dir, prism_root);
    assert_eq!(prism.assets_dir, None);

    let modrinth_win = installs
        .iter()
        .find(|i| i.root_dir == modrinth_root)
        .expect("windows modrinth detected");
    assert_eq!(modrinth_win.kind, LauncherKind::ModrinthApp);
    assert_eq!(modrinth_win.assets_dir, Some(modrinth_assets));

    let modrinth_linux = installs
        .iter()
        .find(|i| i.root_dir == home_theseus)
        .expect("linux modrinth detected");
    assert_eq!(modrinth_linux.kind, LauncherKind::ModrinthApp);

    // Empty directories return empty vector cleanly.
    let empty_root = make_temp_dir("detect_empty");
    assert!(detect_minecraft_installs_in(Some(&empty_root), None).is_empty());

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&empty_root);
}

#[test]
fn test_username_validation_and_servers_dat_nbt() {
    assert!(validate_username("Duke_01").is_ok());
    assert!(validate_username("abc").is_ok());
    assert!(validate_username("SixteenCharName1").is_ok());

    assert!(validate_username("ab").is_err(), "too short");
    assert!(validate_username("SeventeenCharName").is_err(), "too long");
    assert!(validate_username("bad name").is_err(), "space rejected");
    assert!(validate_username("bad-name!").is_err(), "symbols rejected");

    let nbt = encode_servers_dat_nbt("Duke SMP", "127.0.0.1:25565");
    assert_eq!(nbt.first().copied(), Some(10), "starts with TAG_Compound");
    assert_eq!(nbt.last().copied(), Some(0), "ends with TAG_End");
    assert!(
        nbt.windows(b"127.0.0.1:25565".len())
            .any(|w| w == b"127.0.0.1:25565"),
        "contains local tunnel address"
    );

    let dir = make_temp_dir("servers_dat");
    let written =
        write_local_servers_dat(&dir, "Duke SMP", "127.0.0.1:25565").expect("write servers.dat");
    assert_eq!(written, dir.join("servers.dat"));
    assert_eq!(fs::read(&written).expect("read servers.dat"), nbt);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn test_blake3_manifest_delta_planning() {
    let instance_dir = make_temp_dir("delta_plan");
    fs::create_dir_all(instance_dir.join("mods")).expect("create mods dir");
    fs::create_dir_all(instance_dir.join("config")).expect("create config dir");

    // 1. Matching enforced mod -> Skip
    let matching_bytes = b"horizon-core-v1.jar";
    let matching_hash = blake3::hash(matching_bytes).to_hex().to_string();
    fs::write(instance_dir.join("mods/core.jar"), matching_bytes).expect("write matching mod");

    // 2. Tampered enforced mod -> UpdateChanged
    let enforced_server_bytes = b"authoritative-anti-cheat-v2.jar";
    let enforced_server_hash = blake3::hash(enforced_server_bytes).to_hex().to_string();
    fs::write(instance_dir.join("mods/enforced.jar"), b"tampered-local")
        .expect("write tampered mod");

    // 3. Missing new mod -> DownloadNew
    let new_mod_bytes = b"brand-new-mod.jar";
    let new_mod_hash = blake3::hash(new_mod_bytes).to_hex().to_string();

    // 4. Unmodified InitialDefault with newer server version -> UpdateChanged
    let old_default = b"lodDistance=12\n";
    let old_default_hash = blake3::hash(old_default).to_hex().to_string();
    let new_default = b"lodDistance=16\n";
    let new_default_hash = blake3::hash(new_default).to_hex().to_string();
    fs::write(instance_dir.join("config/lod.cfg"), old_default).expect("write old default");

    // 5. User-edited InitialDefault -> PreserveUserModified
    let orig_keys = b"jump=SPACE\n";
    let orig_keys_hash = blake3::hash(orig_keys).to_hex().to_string();
    let server_keys_v2 = b"jump=SPACE\nsprint=LCTRL\n";
    let server_keys_v2_hash = blake3::hash(server_keys_v2).to_hex().to_string();
    fs::write(instance_dir.join("config/keys.cfg"), b"jump=RSHIFT\n").expect("write user keys");

    let mut baseline = BaselineStore::default();
    baseline
        .hashes
        .insert("config/lod.cfg".to_owned(), old_default_hash);
    baseline
        .hashes
        .insert("config/keys.cfg".to_owned(), orig_keys_hash);

    let manifest = PackManifest {
        schema_version: 1,
        pack_name: "horizon-pack".to_owned(),
        pack_version: "2.0.0".to_owned(),
        horizon_release_tag: None,
        horizon_rev: None,
        minecraft_version: None,
        files: vec![
            FileEntry {
                path: "mods/core.jar".to_owned(),
                blake3: matching_hash,
                sha256: None,
                size: matching_bytes.len() as u64,
                role: FileRole::EnforcedServerState,
            },
            FileEntry {
                path: "mods/enforced.jar".to_owned(),
                blake3: enforced_server_hash,
                sha256: None,
                size: enforced_server_bytes.len() as u64,
                role: FileRole::EnforcedServerState,
            },
            FileEntry {
                path: "mods/new.jar".to_owned(),
                blake3: new_mod_hash,
                sha256: None,
                size: new_mod_bytes.len() as u64,
                role: FileRole::EnforcedServerState,
            },
            FileEntry {
                path: "config/lod.cfg".to_owned(),
                blake3: new_default_hash,
                sha256: None,
                size: new_default.len() as u64,
                role: FileRole::InitialDefault,
            },
            FileEntry {
                path: "config/keys.cfg".to_owned(),
                blake3: server_keys_v2_hash,
                sha256: None,
                size: server_keys_v2.len() as u64,
                role: FileRole::InitialDefault,
            },
        ],
    };

    let plan = plan_manifest_delta(&instance_dir, &manifest, &baseline).expect("plan delta");
    assert_eq!(plan.len(), 5);
    assert_eq!(plan[0].action, SyncAction::Skip);
    assert_eq!(plan[1].action, SyncAction::UpdateChanged);
    assert_eq!(plan[2].action, SyncAction::DownloadNew);
    assert_eq!(plan[3].action, SyncAction::UpdateChanged);
    assert_eq!(plan[4].action, SyncAction::PreserveUserModified);

    let _ = fs::remove_dir_all(&instance_dir);
}

#[test]
fn test_resolve_safe_instance_path_blocks_traversal() {
    let instance_dir = make_temp_dir("path_guard");

    let safe = resolve_safe_instance_path(&instance_dir, "mods/horizon.jar")
        .expect("valid relative path should resolve");
    assert!(safe.ends_with(PathBuf::from("mods").join("horizon.jar")));

    assert!(resolve_safe_instance_path(&instance_dir, "../escape.txt").is_err());
    assert!(resolve_safe_instance_path(&instance_dir, "mods/../../escape.txt").is_err());
    assert!(resolve_safe_instance_path(&instance_dir, "/etc/passwd").is_err());
    assert!(resolve_safe_instance_path(&instance_dir, r"mods\backslash.jar").is_err());

    let _ = fs::remove_dir_all(&instance_dir);
}

#[test]
fn test_horizon_path_mapping_profile_toml_and_launch_args() {
    assert_eq!(
        map_horizon_target_rel_path("dukes-core.hmod").expect("core hmod"),
        "horizon-mods/dukes-core.hmod"
    );
    assert_eq!(
        map_horizon_target_rel_path("extra-mods/jade_horizon.hmod").expect("extra hmod"),
        "horizon-mods/jade_horizon.hmod"
    );
    assert_eq!(
        map_horizon_target_rel_path("horizon-mods.txt").expect("mods txt"),
        "horizon-mods.txt"
    );
    assert_eq!(
        map_horizon_target_rel_path("dist/dukes-horizon.hpack").expect("hpack"),
        "dukes-horizon.hpack"
    );

    let data_dir = make_temp_dir("profile_toml");
    let profile = PlayerProfile {
        player_name: "PlayerOne_26".to_owned(),
        horizon_install_dir: Some(data_dir.join("horizon")),
        direct_server_addr: None,
    };
    save_profile_atomic(&data_dir, &profile).expect("save profile.toml");
    let loaded = load_profile(&data_dir).expect("load profile.toml");
    assert_eq!(loaded, profile);

    let install_root = data_dir.join("horizon");
    fs::create_dir_all(install_root.join("resources")).expect("create resources");
    fs::create_dir_all(install_root.join("game").join("horizon-mods")).expect("create game mods");
    let detected = detect_horizon_installs_in(std::slice::from_ref(&install_root));
    assert_eq!(detected.len(), 1);
    let layout = resolve_horizon_layout(&install_root);
    let args = build_horizon_launch_args(
        &layout.resources_dir,
        &layout.game_dir,
        "PlayerOne_26",
        "127.0.0.1:25565",
    );
    assert_eq!(args.len(), 8);
    assert_eq!(args[0], "--resources");
    assert_eq!(args[2], "--game-dir");
    assert_eq!(args[4], "--name");
    assert_eq!(args[5], "PlayerOne_26");
    assert_eq!(args[6], "--server");
    assert_eq!(args[7], "127.0.0.1:25565");

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn test_headless_blake3_delta_sync_native_client_and_map_cache() {
    let pack_dir = make_temp_dir("headless_pack_src");
    let instance_dir = make_temp_dir("headless_instance_dst");

    // Stage 1: dist/native-client/ populated, map-cache/ exists but is empty (pre-Prompt 10).
    let bin_name = if cfg!(windows) {
        "horizon-client.exe"
    } else {
        "horizon-client"
    };
    let native_dir = pack_dir.join("dist").join("native-client");
    let map_cache_dir = pack_dir.join("map-cache");
    fs::create_dir_all(&native_dir).expect("create dist/native-client");
    fs::create_dir_all(&map_cache_dir).expect("create empty map-cache");
    fs::write(native_dir.join(bin_name), b"horizon-26.4.1-native-v1").expect("write client bin");
    fs::write(native_dir.join("client.json"), br#"{"rev":"fbf1ec3"}"#).expect("write client.json");
    fs::write(pack_dir.join("dukes-core.hmod"), b"dukes-core-v1").expect("write core hmod");

    let manifest_v1 =
        build_horizon_pack_manifest(&pack_dir, "dukes-horizon", "26.4.1-v1").expect("manifest v1");
    assert_eq!(manifest_v1.files.len(), 3);
    assert_eq!(manifest_v1.minecraft_version.as_deref(), Some("26.4.1"));
    assert_eq!(manifest_v1.horizon_rev.as_deref(), Some("fbf1ec3"));

    let summary_v1 =
        sync_manifest_from_local_pack(&pack_dir, &instance_dir, &manifest_v1).expect("sync v1");
    assert_eq!(summary_v1.downloaded_files, 3);
    assert_eq!(summary_v1.skipped_files, 0);

    let synced_bin = instance_dir
        .join("dist")
        .join("native-client")
        .join(bin_name);
    assert_eq!(
        fs::read(&synced_bin).expect("read synced bin"),
        b"horizon-26.4.1-native-v1"
    );
    assert_eq!(
        locate_horizon_client(&instance_dir),
        Some(synced_bin.clone()),
        "synced dist/native-client binary must be discovered by launcher"
    );

    // Stage 2: Re-sync unchanged manifest -> 0 downloaded, 3 skipped.
    let summary_noop =
        sync_manifest_from_local_pack(&pack_dir, &instance_dir, &manifest_v1).expect("sync noop");
    assert_eq!(summary_noop.downloaded_files, 0);
    assert_eq!(summary_noop.skipped_files, 3);

    // Stage 3: Update native-client binary AND populate map-cache/ with region tiles.
    fs::write(native_dir.join(bin_name), b"horizon-26.4.1-native-v2-delta")
        .expect("update client bin");
    fs::create_dir_all(map_cache_dir.join("overworld")).expect("create map-cache/overworld");
    fs::write(
        map_cache_dir.join("overworld").join("r.0.0.tile"),
        b"tile-data-0-0",
    )
    .expect("write tile");

    let manifest_v2 =
        build_horizon_pack_manifest(&pack_dir, "dukes-horizon", "26.4.1-v2").expect("manifest v2");
    assert_eq!(manifest_v2.files.len(), 4);

    let summary_v2 =
        sync_manifest_from_local_pack(&pack_dir, &instance_dir, &manifest_v2).expect("sync v2");
    assert_eq!(
        summary_v2.downloaded_files, 2,
        "only updated binary and new map-cache tile should download"
    );
    assert_eq!(summary_v2.skipped_files, 2);

    let synced_tile = instance_dir
        .join("map-cache")
        .join("overworld")
        .join("r.0.0.tile");
    assert_eq!(
        fs::read(&synced_tile).expect("read synced tile"),
        b"tile-data-0-0"
    );
    assert_eq!(
        compute_file_blake3(&synced_bin).expect("hash updated bin"),
        blake3::hash(b"horizon-26.4.1-native-v2-delta")
            .to_hex()
            .to_string()
    );
    // Verify atomic backup was created during update of existing binary
    assert!(
        instance_dir
            .join("dist")
            .join("native-client")
            .join(format!("{bin_name}.bak"))
            .is_file(),
        "atomic write should preserve .bak when replacing existing file"
    );

    let _ = fs::remove_dir_all(&pack_dir);
    let _ = fs::remove_dir_all(&instance_dir);
}

#[test]
fn test_deep_link_join_and_default_ticket_override() {
    let data_dir = make_temp_dir("deeplink_and_default");
    let default_key = SecretKey::generate();
    let default_ticket = InviteTicket {
        server_endpoint_id: default_key.public(),
        server_name: "Dukes Horizon Default".to_owned(),
        relay_url: None,
    }
    .encode()
    .expect("encode default ticket");

    fs::write(data_dir.join("default-ticket.txt"), &default_ticket).expect("write default ticket");

    let mut settings = load_settings(&data_dir).expect("load default settings");
    assert_eq!(
        settings.effective_invite_ticket(&data_dir).as_deref(),
        Some(default_ticket.as_str())
    );

    let join_key = SecretKey::generate();
    let join_ticket = InviteTicket {
        server_endpoint_id: join_key.public(),
        server_name: "Dukes Horizon 26.4.1".to_owned(),
        relay_url: None,
    }
    .encode()
    .expect("encode join ticket");

    let url = format!("dukelink://join/{join_ticket}");
    let parsed = parse_dukelink_url(&url).expect("parse dukelink url");
    assert_eq!(
        parsed,
        DeepLinkAction::JoinTicket {
            ticket: join_ticket.clone(),
            server_name: "Dukes Horizon 26.4.1".to_owned(),
        }
    );

    apply_deep_link_ticket(&data_dir, &mut settings, &url).expect("apply deep link");
    assert_eq!(
        settings.effective_invite_ticket(&data_dir).as_deref(),
        Some(join_ticket.as_str())
    );

    let reloaded = load_settings(&data_dir).expect("reload settings");
    assert_eq!(
        reloaded.invite_ticket.as_deref(),
        Some(join_ticket.as_str())
    );

    assert!(parse_dukelink_url("https://example.com/join/abc").is_err());
    assert!(parse_dukelink_url("dukelink://join/").is_err());
    assert!(parse_dukelink_url("dukelink://other/foo").is_err());

    // Confirm default settings struct still works cleanly without default-ticket.txt
    let empty_dir = make_temp_dir("empty_settings");
    let empty_settings = ClientSettings::default();
    assert_eq!(empty_settings.invite_ticket, None);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&empty_dir);
}

#[test]
fn test_baked_default_omen_ticket_is_valid() {
    assert!(
        !DEFAULT_OMEN_RELAY_TICKET.trim().is_empty(),
        "baked default Omen ticket must be non-empty"
    );
    assert!(
        DEFAULT_OMEN_RELAY_TICKET.starts_with("duke1:"),
        "baked default Omen ticket must start with duke1:"
    );

    let empty_dir = make_temp_dir("baked_default_ticket");
    let resolved = default_relay_ticket(&empty_dir).expect("default relay ticket must resolve");
    assert!(resolved.starts_with("duke1:"));

    let decoded = InviteTicket::decode(&resolved).expect("baked default ticket must decode");
    assert_eq!(decoded.server_name, "Dukes Horizon");
    assert!(decoded.relay_url.is_some());

    let loaded = load_settings(&empty_dir).expect("load settings in fresh dir");
    assert_eq!(
        loaded.effective_invite_ticket(&empty_dir).as_deref(),
        Some(resolved.as_str())
    );

    let _ = fs::remove_dir_all(&empty_dir);
}

#[test]
fn test_resource_candidate_discovery_junction_and_prereq_detection() {
    let root = make_temp_dir("resource_resolver");
    let native_dir = root
        .join("instance")
        .join("game")
        .join("dist")
        .join("native-client");
    let app_data = root.join("Roaming");
    let local_app_data = root.join("Local");

    // Create older 26.3 prepared dir and target 26.4.1 fbf1ec3 prepared dir.
    let old_res = app_data
        .join("horizon-launcher")
        .join("versions")
        .join("nightly-2026-11-21-f037744")
        .join(".local")
        .join("horizon-client")
        .join("26.3");
    let target_res = app_data
        .join("horizon-launcher")
        .join("versions")
        .join("nightly-2026-12-29-fbf1ec3")
        .join(".local")
        .join("horizon-client")
        .join("26.4.1");
    let native_local_res = native_dir
        .join(".local")
        .join("horizon-client")
        .join("26.4.1");

    fs::create_dir_all(&old_res).expect("create old_res");
    fs::create_dir_all(&target_res).expect("create target_res");
    fs::create_dir_all(&native_local_res).expect("create native_local_res");
    fs::write(
        target_res.join("horizon-resources.json"),
        br#"{"mc":"26.4.1"}"#,
    )
    .expect("write target marker");

    let candidates = collect_horizon_resource_candidates_in(
        &native_dir,
        Some(&app_data),
        Some(&local_app_data),
        None,
    );
    assert!(
        candidates.contains(&target_res),
        "must discover Horizon Launcher 26.4.1 resources"
    );
    assert!(
        candidates.contains(&native_local_res),
        "must discover native_client/.local/horizon-client/26.4.1"
    );
    assert_eq!(
        candidates.first(),
        Some(&target_res),
        "marked 26.4.1 fbf1ec3 candidate must be prioritized first"
    );

    // Verify junction linking creates a working link to target_res with zero duplication.
    let link_path = root.join("instance").join("resources");
    create_directory_junction(&link_path, &target_res).expect("create directory junction");
    assert!(
        link_path.join("horizon-resources.json").is_file(),
        "junction must expose horizon-resources.json"
    );

    // Verify Minecraft 26.4.1 detection for Vanilla .minecraft and PrismLauncher.
    let mc_root = app_data.join(".minecraft");
    let mc_ver = mc_root.join("versions").join("26.4.1");
    fs::create_dir_all(&mc_ver).expect("create .minecraft 26.4.1");
    fs::write(mc_ver.join("26.4.1.json"), b"{}").expect("write 26.4.1.json");
    fs::write(mc_ver.join("26.4.1.jar"), b"jar").expect("write 26.4.1.jar");

    let detected_mc = find_minecraft_26_4_1_install_in(&[DetectedInstall {
        kind: LauncherKind::VanillaMinecraft,
        root_dir: mc_root.clone(),
        assets_dir: None,
    }]);
    assert_eq!(detected_mc, Some((LauncherKind::VanillaMinecraft, mc_root)));

    let prism_root = app_data.join("PrismLauncher");
    let prism_meta = prism_root.join("meta").join("net.minecraft");
    fs::create_dir_all(&prism_meta).expect("create prism meta");
    fs::write(prism_meta.join("26.4.1.json"), b"{}").expect("write prism 26.4.1.json");
    let detected_prism = find_minecraft_26_4_1_install_in(&[DetectedInstall {
        kind: LauncherKind::PrismLauncher,
        root_dir: prism_root.clone(),
        assets_dir: None,
    }]);
    assert_eq!(
        detected_prism,
        Some((LauncherKind::PrismLauncher, prism_root))
    );

    // Verify Java 25 detection via standard release file.
    let fake_jdk = root.join("Eclipse Adoptium").join("jdk-25.0.5-hotspot");
    let java_bin_name = if cfg!(windows) { "java.exe" } else { "java" };
    fs::create_dir_all(fake_jdk.join("bin")).expect("create fake jdk bin");
    fs::write(fake_jdk.join("bin").join(java_bin_name), b"").expect("write fake java bin");
    fs::write(fake_jdk.join("release"), b"JAVA_VERSION=\"25.0.5\"\n").expect("write release file");

    let found_java = detect_java_25_home_in(None, &[root.join("Eclipse Adoptium")]);
    assert_eq!(found_java, Some(fake_jdk));

    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn test_resources_not_prepared_error_path() {
    let root = make_temp_dir("resources_not_prepared");
    let install_root = root.join("instance");
    let native_dir = install_root.join("game").join("dist").join("native-client");
    fs::create_dir_all(&native_dir).expect("create native_dir");

    let err = resolve_or_prepare_resources_with(&install_root, &native_dir, &[], &[], None, |_| {})
        .await
        .expect_err("missing resources without preparer or candidates must fail");

    assert!(
        matches!(err, LauncherError::ResourcesNotPrepared(_)),
        "expected ResourcesNotPrepared, got {err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.starts_with(RESOURCES_NOT_PREPARED_CODE),
        "error string must carry RESOURCES_NOT_PREPARED prefix: {msg}"
    );
    assert!(
        msg.contains("Horizon Launcher") && msg.contains("26.4.1"),
        "error string must include friend setup guidance: {msg}"
    );

    let _ = fs::remove_dir_all(&root);
}
