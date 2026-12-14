use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use flate2::Compression;
use flate2::write::DeflateEncoder;
use lyricsync_core::RuntimePaths;
use lyricsync_setup::deploy::{
    RemovalOutcome, apply_update_files, deploy_binaries, deploy_spicetify_app,
    deploy_spicetify_sidebar_extension, dir_size_kb, discover_source_payload,
    discover_update_payload, remove_install_dir_safely, sweep_stale_tombstones,
};
use lyricsync_setup::manifest::{
    InstallManifest, MANIFEST_SCHEMA_VERSION, SIDEBAR_TOKEN_PLACEHOLDER, capture_xpui_fingerprint,
    compute_file_sha256, generate_uuid_v4, load_manifest, load_or_create_auth_key,
    read_existing_auth_key, render_sidebar_extension_js, render_token_js, save_manifest_atomic,
};
use lyricsync_setup::process::{
    RmAppCategory, is_allowed_rm_target, is_lyricsync_process_name, wait_for_pid_exit,
};
use lyricsync_setup::registry::{
    UninstallRegistration, add_path_entry, build_runonce_cleanup_command, remove_path_entry,
};
use lyricsync_setup::spicetify::{
    SIDEBAR_EXTENSION_FILE, SpicetifyReady, SpicetifyVersion, custom_apps_contains,
    extensions_contains, extract_zip_bytes, ini_backup_section_has_version,
    parse_spicetify_version, register_and_apply_custom_app, resolve_spicetify_exe_for_uninstall,
    uninstall_spicetify_integration, validate_spicetify_v2,
};
use lyricsync_setup::spotify::{
    detect_microsoft_store_spotify, read_pe_file_version, verify_classic_spotify,
};
use lyricsync_setup::ui::is_running_elevated;
use lyricsync_setup::{CliAction, SetupError, parse_cli_args};

// ============================================================================
// 1. CLI Argument Parsing
// ============================================================================

#[test]
fn cli_parsing_covers_interactive_install_uninstall_silent_and_errors() {
    let interactive = parse_cli_args(Vec::<&str>::new()).unwrap();
    assert_eq!(interactive.action, CliAction::Interactive);
    assert!(!interactive.silent);
    assert!(interactive.source_dir.is_none());

    let install_silent = parse_cli_args(["--install", "--silent", "--source", r"C:\pkg"]).unwrap();
    assert_eq!(install_silent.action, CliAction::Install);
    assert!(install_silent.silent);
    assert_eq!(install_silent.source_dir, Some(PathBuf::from(r"C:\pkg")));

    let uninstall = parse_cli_args(["--uninstall"]).unwrap();
    assert_eq!(uninstall.action, CliAction::Uninstall);
    assert!(!uninstall.silent);

    let uninstall_s = parse_cli_args(["--uninstall", "-s"]).unwrap();
    assert_eq!(uninstall_s.action, CliAction::Uninstall);
    assert!(uninstall_s.silent);

    assert_eq!(parse_cli_args(["--help"]).unwrap().action, CliAction::Help);
    assert_eq!(
        parse_cli_args(["--version"]).unwrap().action,
        CliAction::Version
    );

    assert!(matches!(
        parse_cli_args(["--install", "--uninstall"]),
        Err(SetupError::InvalidArgs(_))
    ));
    assert!(matches!(
        parse_cli_args(["--silent"]),
        Err(SetupError::InvalidArgs(_))
    ));
    assert!(matches!(
        parse_cli_args(["--bogus"]),
        Err(SetupError::InvalidArgs(_))
    ));

    let upd = parse_cli_args([
        "--update",
        "--source",
        r"C:\staging\unpacked",
        "--wait-pid",
        "12345",
    ])
    .unwrap();
    assert_eq!(upd.action, CliAction::Update);
    assert_eq!(upd.source_dir, Some(PathBuf::from(r"C:\staging\unpacked")));
    assert_eq!(upd.wait_pid, Some(12345));

    let upd_eq = parse_cli_args(["--update", "--source=C:\\pkg", "--wait-pid=99"]).unwrap();
    assert_eq!(upd_eq.action, CliAction::Update);
    assert_eq!(upd_eq.source_dir, Some(PathBuf::from(r"C:\pkg")));
    assert_eq!(upd_eq.wait_pid, Some(99));

    assert!(matches!(
        parse_cli_args(["--update", "--install"]),
        Err(SetupError::InvalidArgs(_))
    ));
    assert!(matches!(
        parse_cli_args(["--update", "--wait-pid", "0"]),
        Err(SetupError::InvalidArgs(_))
    ));
    assert!(matches!(
        parse_cli_args(["--update", "--wait-pid", "not-a-pid"]),
        Err(SetupError::InvalidArgs(_))
    ));
}

// ============================================================================
// 2. Classic Spotify Verification & Microsoft Store Detection
// ============================================================================

#[test]
fn spotify_verification_requires_classic_exe_and_prefs_and_detects_store() {
    let tmp = tempfile::tempdir().unwrap();
    let app_data = tmp.path().join("Roaming");
    let local_app_data = tmp.path().join("Local");
    fs::create_dir_all(&app_data).unwrap();
    fs::create_dir_all(&local_app_data).unwrap();

    // Neither installed -> SpotifyNotFound
    assert!(matches!(
        verify_classic_spotify(&app_data, &local_app_data),
        Err(SetupError::SpotifyNotFound(_))
    ));

    // Store package present without classic -> MicrosoftStoreSpotifyDetected
    let store_pkg = local_app_data
        .join("Packages")
        .join("SpotifyAB.SpotifyMusic_zpdnekdrzrea0");
    fs::create_dir_all(&store_pkg).unwrap();
    assert!(detect_microsoft_store_spotify(&local_app_data));
    assert!(matches!(
        verify_classic_spotify(&app_data, &local_app_data),
        Err(SetupError::MicrosoftStoreSpotifyDetected)
    ));

    // Classic exe only (without prefs) -> still Store detected if Store exists, or SpotifyPrefsMissing if not
    fs::remove_dir_all(&store_pkg).unwrap();
    let classic_dir = app_data.join("Spotify");
    fs::create_dir_all(&classic_dir).unwrap();
    fs::write(classic_dir.join("Spotify.exe"), b"MZ").unwrap();
    assert!(matches!(
        verify_classic_spotify(&app_data, &local_app_data),
        Err(SetupError::SpotifyPrefsMissing(_))
    ));

    // Classic exe + prefs -> succeeds (even if a leftover Store alias exists)
    fs::write(classic_dir.join("prefs"), b"app.autologin=true\n").unwrap();
    let alias_dir = local_app_data.join("Microsoft").join("WindowsApps");
    fs::create_dir_all(&alias_dir).unwrap();
    fs::write(alias_dir.join("Spotify.exe"), b"").unwrap();
    assert!(detect_microsoft_store_spotify(&local_app_data));

    let info = verify_classic_spotify(&app_data, &local_app_data).unwrap();
    assert_eq!(info.exe_path, classic_dir.join("Spotify.exe"));
    assert_eq!(info.prefs_path, classic_dir.join("prefs"));
}

#[cfg(windows)]
#[test]
fn pe_version_reader_and_elevation_check_succeed_on_windows() {
    let cmd_exe = Path::new(r"C:\Windows\System32\cmd.exe");
    if cmd_exe.is_file() {
        let ver = read_pe_file_version(cmd_exe);
        assert!(ver.is_some(), "cmd.exe should expose a PE file version");
    }
    assert!(is_running_elevated().is_ok());
}

// ============================================================================
// 3. Spicetify v2.x vs v3+ Validation, Config Helpers & ZIP Extraction
// ============================================================================

#[test]
fn spicetify_version_parsing_accepts_v2_and_aborts_gracefully_on_v3() {
    for raw in ["2.42.8", "v2.42.8", "spicetify v2.38.4\r\n", "2.40.1-beta.1"] {
        let parsed = parse_spicetify_version(raw).expect(raw);
        assert_eq!(parsed.major, 2);
        validate_spicetify_v2(&parsed).expect("v2.x must be accepted");
    }

    for raw_v3 in ["3.0.0", "v3.1.2", "spicetify v3.0.0-alpha.1", "4.0.0"] {
        let parsed = parse_spicetify_version(raw_v3).expect(raw_v3);
        assert!(matches!(
            validate_spicetify_v2(&parsed),
            Err(SetupError::IncompatibleSpicetifyV3 { .. })
        ));
    }

    let v1 = parse_spicetify_version("1.9.5").unwrap();
    assert!(matches!(
        validate_spicetify_v2(&v1),
        Err(SetupError::UnsupportedSpicetifyVersion { .. })
    ));

    assert!(matches!(
        parse_spicetify_version("unknown output"),
        Err(SetupError::SpicetifyVersionParse { .. })
    ));
}

#[test]
fn spicetify_config_helpers_detect_custom_apps_and_backup_state() {
    assert!(!custom_apps_contains("", "lyricsync"));
    assert!(!custom_apps_contains("marketplace|ivLyrics", "lyricsync"));
    assert!(custom_apps_contains("marketplace|lyricsync|ivLyrics", "lyricsync"));
    assert!(custom_apps_contains("LyricSync\n", "lyricsync"));

    assert!(!extensions_contains("", SIDEBAR_EXTENSION_FILE));
    assert!(!extensions_contains("adblock.js|shuffle.js", SIDEBAR_EXTENSION_FILE));
    assert!(extensions_contains(
        "adblock.js|lyricsync-sidebar.js|shuffle.js",
        SIDEBAR_EXTENSION_FILE
    ));
    assert!(extensions_contains("LyricSync-Sidebar.JS\n", SIDEBAR_EXTENSION_FILE));

    let with_backup = "[Setting]\ninject_css = 0\n\n[Backup]\nversion = 1.2.76.298\nwith = 2.42.8\n";
    assert!(ini_backup_section_has_version(with_backup));

    let empty_backup = "[Setting]\ninject_css = 0\n\n[Backup]\nversion = \n";
    assert!(!ini_backup_section_has_version(empty_backup));
    assert!(!ini_backup_section_has_version("[Setting]\ninject_css = 0\n"));
}

#[test]
fn uninstall_spicetify_resolution_uses_strict_absolute_path_never_path_env() {
    let tmp = tempfile::tempdir().unwrap();
    let local_app_data = tmp.path().join("Local");
    let canonical = local_app_data.join("spicetify").join("spicetify.exe");

    // Absent everywhere -> None (never returns bare "spicetify")
    assert!(resolve_spicetify_exe_for_uninstall(None, &local_app_data).is_none());

    // Relative path recorded in manifest -> rejected
    let bad_manifest = InstallManifest {
        spicetify_exe_path: Some(PathBuf::from("spicetify.exe")),
        ..Default::default()
    };
    assert!(resolve_spicetify_exe_for_uninstall(Some(&bad_manifest), &local_app_data).is_none());

    // Canonical `%LOCALAPPDATA%\spicetify\spicetify.exe` present -> resolved
    fs::create_dir_all(canonical.parent().unwrap()).unwrap();
    fs::write(&canonical, b"fake").unwrap();
    assert_eq!(
        resolve_spicetify_exe_for_uninstall(None, &local_app_data),
        Some(canonical)
    );
}

#[test]
fn zip_extractor_handles_stored_and_deflate_and_blocks_zip_slip() {
    let zip = build_test_zip(&[
        ("spicetify-2.42.8/spicetify.exe", b"MZ_FAKE_SPICETIFY", false),
        ("spicetify-2.42.8/jsHelper/homeConfig.js", b"console.log('ok');", true),
    ]);
    let tmp = tempfile::tempdir().unwrap();
    let dest = tmp.path().join("out");
    extract_zip_bytes(&zip, &dest).unwrap();

    assert_eq!(fs::read(dest.join("spicetify.exe")).unwrap(), b"MZ_FAKE_SPICETIFY");
    assert_eq!(
        fs::read(dest.join("jsHelper").join("homeConfig.js")).unwrap(),
        b"console.log('ok');"
    );

    // Zip-slip traversal must be rejected cleanly.
    let malicious = build_test_zip(&[("../escaped.exe", b"evil", false)]);
    let dest2 = tmp.path().join("out2");
    assert!(matches!(
        extract_zip_bytes(&malicious, &dest2),
        Err(SetupError::SpicetifyInstallFailed { .. })
    ));
    assert!(!tmp.path().join("escaped.exe").exists());
}

// ============================================================================
// 4. Manifest, Persistent auth.key, Isolated token.js & xpui Fingerprinting
// ============================================================================

#[test]
fn auth_key_is_generated_and_preserved_across_upgrades_and_renders_isolated_token_js() {
    let tmp = tempfile::tempdir().unwrap();
    let key_path = tmp.path().join("LyricSync").join("auth.key");

    let first = load_or_create_auth_key(&key_path).unwrap();
    assert_eq!(first.len(), 64);
    assert!(first.bytes().all(|b| b.is_ascii_hexdigit()));

    // Second call (upgrade) MUST preserve the exact existing key.
    let second = load_or_create_auth_key(&key_path).unwrap();
    assert_eq!(first, second);

    let js = render_token_js(&first).unwrap();
    assert!(js.contains("function getLyricSyncToken()"));
    assert!(js.contains(&format!("return \"{first}\";")));
    assert!(!js.contains("window."));
    assert!(!js.contains("globalThis."));
    assert!(!js.contains("localStorage."));

    // Reject non-hex injection attempts.
    assert!(render_token_js("\"; alert(1); //0123456789abcdef0123456789abcdef").is_err());
}

#[test]
fn manifest_roundtrip_and_xpui_fingerprint_match_agent_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let spotify_dir = tmp.path().join("Spotify");
    let xpui_index = spotify_dir.join("Apps").join("xpui").join("index.html");
    fs::create_dir_all(xpui_index.parent().unwrap()).unwrap();
    fs::write(&xpui_index, b"<html>spicetify patched</html>").unwrap();

    let (fp_path, fp_hash) = capture_xpui_fingerprint(&spotify_dir);
    assert_eq!(fp_path.as_deref(), Some(xpui_index.as_path()));
    assert_eq!(fp_hash.as_deref(), Some(compute_file_sha256(&xpui_index).unwrap().as_str()));

    let manifest_path = tmp.path().join("install_manifest.json");
    let manifest = InstallManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        installer_version: Some("0.1.0".to_owned()),
        installed_spicetify_by_us: true,
        spicetify_exe_path: Some(PathBuf::from(r"C:\Users\u\AppData\Local\spicetify\spicetify.exe")),
        spicetify_version: Some("2.42.8".to_owned()),
        spicetify_app_dir: Some(PathBuf::from(r"C:\Users\u\AppData\Roaming\spicetify\CustomApps\lyricsync")),
        spicetify_extension_path: Some(PathBuf::from(
            r"C:\Users\u\AppData\Roaming\spicetify\Extensions\lyricsync-sidebar.js",
        )),
        spotify_exe_path: Some(spotify_dir.join("Spotify.exe")),
        spotify_version: Some("1.2.76.298.0".to_owned()),
        xpui_spa_path: fp_path,
        xpui_spa_sha256: fp_hash,
        installed_at_unix: Some(1_797_212_000),
    };
    save_manifest_atomic(&manifest_path, &manifest).unwrap();
    let reloaded = load_manifest(&manifest_path).unwrap().unwrap();
    assert_eq!(reloaded, manifest);

    // UUID v4 format verification
    let u1 = generate_uuid_v4().unwrap();
    let u2 = generate_uuid_v4().unwrap();
    assert_ne!(u1, u2);
    assert_eq!(u1.len(), 36);
    assert_eq!(&u1[14..15], "4");
}

// ============================================================================
// 5. HKCU PATH & Headless RunOnce Safety
// ============================================================================

#[test]
fn path_add_and_remove_preserve_all_unrelated_user_entries() {
    let initial = r"C:\Users\me\bin;C:\Tools\git\cmd";
    let (added, changed) = add_path_entry(initial, r"C:\Users\me\AppData\Local\spicetify");
    assert!(changed);
    assert_eq!(
        added,
        r"C:\Users\me\bin;C:\Tools\git\cmd;C:\Users\me\AppData\Local\spicetify"
    );

    // Idempotent even with different case and trailing slash.
    let (again, changed2) = add_path_entry(&added, r"c:\users\me\appdata\local\spicetify\");
    assert!(!changed2);
    assert_eq!(again, added);

    // Clean removal restores original entries untouched.
    let (removed, changed3) = remove_path_entry(
        &added,
        r"C:\Users\me\AppData\Local\spicetify",
        &[r"%LOCALAPPDATA%\spicetify"],
    );
    assert!(changed3);
    assert_eq!(removed, initial);

    // Also removes unexpanded `%LOCALAPPDATA%\spicetify` alias cleanly.
    let with_alias = r"C:\Users\me\bin;%LOCALAPPDATA%\spicetify\;C:\Tools\git\cmd";
    let (removed2, changed4) = remove_path_entry(
        with_alias,
        r"C:\Users\me\AppData\Local\spicetify",
        &[r"%LOCALAPPDATA%\spicetify"],
    );
    assert!(changed4);
    assert_eq!(removed2, initial);
}

#[test]
fn runonce_cleanup_command_targets_strictly_tombstone_dir_with_headless_conhost() {
    let sys_root = Path::new(r"C:\Windows");
    let tombstone = Path::new(
        r"C:\Users\me\AppData\Local\LyricSync.del.550e8400-e29b-41d4-a716-446655440000",
    );
    let cmd = build_runonce_cleanup_command(tombstone, sys_root).unwrap();
    assert!(cmd.contains("conhost.exe\" --headless cmd.exe /C rd /S /Q"));
    assert!(cmd.contains("LyricSync.del.550e8400-e29b-41d4-a716-446655440000"));

    // Must refuse non-tombstone directories or unsafe suffixes.
    assert!(build_runonce_cleanup_command(Path::new(r"C:\Users\me\AppData\Local\LyricSync"), sys_root).is_err());
    assert!(build_runonce_cleanup_command(Path::new(r"C:\Windows"), sys_root).is_err());
    assert!(build_runonce_cleanup_command(Path::new(r"C:\Users\me\AppData\Local\LyricSync.del.abc&calc"), sys_root).is_err());

    let reg = UninstallRegistration::for_install(
        Path::new(r"C:\Users\me\AppData\Local\LyricSync"),
        Path::new(r"C:\Users\me\AppData\Local\LyricSync\bin\lyricsync-setup.exe"),
        Path::new(r"C:\Users\me\AppData\Local\LyricSync\bin\lyricsync-agent.exe"),
        "0.1.0",
        12345,
    );
    assert_eq!(
        reg.uninstall_string,
        r#""C:\Users\me\AppData\Local\LyricSync\bin\lyricsync-setup.exe" --uninstall"#
    );
    assert_eq!(
        reg.quiet_uninstall_string,
        r#""C:\Users\me\AppData\Local\LyricSync\bin\lyricsync-setup.exe" --uninstall --silent"#
    );
}

// ============================================================================
// 6. Filtered Windows Restart Manager Strict Allowlist
// ============================================================================

#[test]
fn filtered_restart_manager_strictly_allows_only_lyricsync_and_spotify_never_explorer_or_services() {
    let self_pid = 4242;

    // Allowed targets
    assert!(is_allowed_rm_target("lyricsync-agent.exe", RmAppCategory::MainWindow, 100, self_pid));
    assert!(is_allowed_rm_target("lyricsync-worker.exe", RmAppCategory::Console, 101, self_pid));
    assert!(is_allowed_rm_target("LyricSync-Agent.EXE", RmAppCategory::Unknown, 102, self_pid));
    assert!(is_allowed_rm_target("Spotify.exe", RmAppCategory::MainWindow, 103, self_pid));
    assert!(is_allowed_rm_target("spotify.exe", RmAppCategory::OtherWindow, 104, self_pid));

    // NEVER touch explorer.exe, services, critical processes, self PID, or unrelated apps
    assert!(!is_allowed_rm_target("explorer.exe", RmAppCategory::Explorer, 200, self_pid));
    assert!(!is_allowed_rm_target("explorer.exe", RmAppCategory::MainWindow, 201, self_pid));
    assert!(!is_allowed_rm_target("Spotify.exe", RmAppCategory::Explorer, 202, self_pid));
    assert!(!is_allowed_rm_target("Spotify.exe", RmAppCategory::Service, 203, self_pid));
    assert!(!is_allowed_rm_target("lyricsync-agent.exe", RmAppCategory::Service, 204, self_pid));
    assert!(!is_allowed_rm_target("lyricsync-agent.exe", RmAppCategory::Critical, 205, self_pid));
    assert!(!is_allowed_rm_target("svchost.exe", RmAppCategory::Service, 206, self_pid));
    assert!(!is_allowed_rm_target("services.exe", RmAppCategory::Critical, 207, self_pid));
    assert!(!is_allowed_rm_target("chrome.exe", RmAppCategory::MainWindow, 208, self_pid));
    assert!(!is_allowed_rm_target("lyricsync-setup.exe", RmAppCategory::MainWindow, self_pid, self_pid));
    assert!(!is_allowed_rm_target("lyricsync-agent.exe", RmAppCategory::MainWindow, 0, self_pid));

    assert!(is_lyricsync_process_name("lyricsync-worker.exe", 100, self_pid));
    assert!(!is_lyricsync_process_name("lyricsync-setup.exe", self_pid, self_pid));
    assert!(!is_lyricsync_process_name("explorer.exe", 100, self_pid));
}

// ============================================================================
// 7. Full Payload Deployment & Defender-Safe Reinstall-Safe Removal
// ============================================================================

#[test]
fn deploy_binaries_and_spicetify_app_and_remove_safely() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("release_pkg");
    let src_bin = source.join("bin");
    let src_yt = src_bin.join("yt-dlp");
    let src_yt_internal = src_yt.join("_internal");
    fs::create_dir_all(&src_yt_internal).unwrap();

    fs::write(src_bin.join("lyricsync-agent.exe"), b"AGENT_BIN").unwrap();
    fs::write(src_bin.join("lyricsync-worker.exe"), b"WORKER_BIN").unwrap();
    fs::write(src_bin.join("onnxruntime.dll"), b"ORT_DLL").unwrap();
    fs::write(src_bin.join("qjs.exe"), b"QJS_BIN").unwrap();
    fs::write(src_yt.join("yt-dlp.exe"), b"YTDLP_BIN").unwrap();
    fs::write(src_yt_internal.join("python312.dll"), b"PY_INTERNAL").unwrap();

    let self_exe = source.join("lyricsync-setup.exe");
    fs::write(&self_exe, b"SETUP_BIN").unwrap();

    let local_app_data = tmp.path().join("LocalAppData");
    fs::create_dir_all(&local_app_data).unwrap();
    let paths = RuntimePaths::from_local_app_data(&local_app_data).unwrap();

    let payload = discover_source_payload(&source, &paths.bin_dir()).unwrap();
    let deployed = deploy_binaries(&paths, &payload, &self_exe).unwrap();

    assert_eq!(fs::read(&deployed.agent_exe).unwrap(), b"AGENT_BIN");
    assert_eq!(fs::read(&deployed.worker_exe).unwrap(), b"WORKER_BIN");
    assert_eq!(fs::read(&deployed.setup_exe).unwrap(), b"SETUP_BIN");
    assert_eq!(fs::read(&deployed.onnxruntime_dll).unwrap(), b"ORT_DLL");
    assert_eq!(fs::read(&deployed.qjs_exe).unwrap(), b"QJS_BIN");
    assert_eq!(
        fs::read(deployed.yt_dlp_dir.join("yt-dlp.exe")).unwrap(),
        b"YTDLP_BIN"
    );
    assert_eq!(
        fs::read(deployed.yt_dlp_dir.join("_internal").join("python312.dll")).unwrap(),
        b"PY_INTERNAL"
    );
    assert!(dir_size_kb(paths.root()) >= 1);

    // Deploy Spicetify Custom App using embedded fallback assets (`source_app_dir = None`) + token.
    let token = load_or_create_auth_key(&paths.auth_key_path()).unwrap();
    let custom_app_dir = tmp.path().join("Roaming").join("spicetify").join("CustomApps").join("lyricsync");
    let extensions_root = tmp.path().join("Roaming").join("spicetify").join("Extensions");
    deploy_spicetify_app(None, &custom_app_dir, &token).unwrap();
    let sidebar_ext = deploy_spicetify_sidebar_extension(None, &extensions_root, &token).unwrap();

    assert!(custom_app_dir.join("manifest.json").is_file());
    assert!(custom_app_dir.join("index.js").is_file());
    assert!(custom_app_dir.join("style.css").is_file());
    assert!(
        !custom_app_dir.join("sidebar-card.js").exists(),
        "sidebar-card.js must NOT be copied into CustomApps/lyricsync"
    );
    let token_js = fs::read_to_string(custom_app_dir.join("token.js")).unwrap();
    assert!(token_js.contains(&token));
    assert!(!token_js.contains(SIDEBAR_TOKEN_PLACEHOLDER));

    assert_eq!(sidebar_ext, extensions_root.join(SIDEBAR_EXTENSION_FILE));
    assert!(sidebar_ext.is_file());
    let sidebar_js = fs::read_to_string(&sidebar_ext).unwrap();
    assert!(sidebar_js.contains(&token));
    assert!(!sidebar_js.contains(SIDEBAR_TOKEN_PLACEHOLDER));
    assert!(!sidebar_js.contains("localStorage"));
    assert!(!sidebar_js.contains("sessionStorage"));

    // Reject non-hex token injection or missing placeholder when rendering sidebar extension.
    assert!(
        render_sidebar_extension_js(
            "const T = \"__LYRICSYNC_TOKEN_PLACEHOLDER__\";",
            "\"; alert(1); //0123456789abcdef0123456789abcdef"
        )
        .is_err()
    );
    assert!(render_sidebar_extension_js("const T = \"missing\";", &token).is_err());

    // Unlocked removal removes immediately with 0 bytes left.
    let outcome = remove_install_dir_safely(paths.root(), &local_app_data).unwrap();
    assert_eq!(outcome, RemovalOutcome::RemovedImmediately);
    assert!(!paths.root().exists());
}

#[cfg(windows)]
#[test]
fn setup_registers_and_cleanly_uninstalls_both_custom_app_and_sidebar_extension() {
    let tmp = tempfile::tempdir().unwrap();
    let app_data = tmp.path().join("Roaming");
    let local_app_data = tmp.path().join("Local");
    let spicetify_cfg = app_data.join("spicetify");
    let custom_apps_root = spicetify_cfg.join("CustomApps");
    let extensions_root = spicetify_cfg.join("Extensions");
    let backup_dir = spicetify_cfg.join("Backup");
    fs::create_dir_all(&custom_apps_root).unwrap();
    fs::create_dir_all(&extensions_root).unwrap();
    fs::create_dir_all(&backup_dir).unwrap();
    fs::write(backup_dir.join("xpui.spa"), b"backup").unwrap();

    let config_ini_path = spicetify_cfg.join("config-xpui.ini");
    fs::write(
        &config_ini_path,
        "[Setting]\ninject_css = 1\n\n[Backup]\nversion = 1.2.76.298\nwith = 2.42.8\n",
    )
    .unwrap();

    // Unrelated user Custom App & Extension that MUST remain untouched after LyricSync uninstall.
    let user_app_dir = custom_apps_root.join("marketplace");
    fs::create_dir_all(&user_app_dir).unwrap();
    fs::write(user_app_dir.join("index.js"), b"// user marketplace").unwrap();
    let user_ext_file = extensions_root.join("user-custom-ext.js");
    fs::write(&user_ext_file, b"// user extension").unwrap();

    // Build a mock source `spicetify-app/` directory containing `sidebar-card.js`.
    let source_app_dir = tmp.path().join("src_spicetify_app");
    fs::create_dir_all(&source_app_dir).unwrap();
    fs::write(source_app_dir.join("manifest.json"), b"{\"name\":\"LyricSync\"}").unwrap();
    fs::write(source_app_dir.join("index.js"), b"// app").unwrap();
    fs::write(source_app_dir.join("style.css"), b"/* css */").unwrap();
    fs::write(source_app_dir.join("token.js"), b"// placeholder").unwrap();
    fs::write(
        source_app_dir.join("sidebar-card.js"),
        b"(function(){ const INLINE_TOKEN = \"__LYRICSYNC_TOKEN_PLACEHOLDER__\"; })();\n",
    )
    .unwrap();

    // Deploy both Custom App and companion sidebar extension from source_app_dir.
    let token = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let lyricsync_app_dir = custom_apps_root.join("lyricsync");
    deploy_spicetify_app(Some(&source_app_dir), &lyricsync_app_dir, token).unwrap();
    let sidebar_ext_path =
        deploy_spicetify_sidebar_extension(Some(&source_app_dir), &extensions_root, token).unwrap();

    assert!(lyricsync_app_dir.join("index.js").is_file());
    assert!(lyricsync_app_dir.join("token.js").is_file());
    assert!(!lyricsync_app_dir.join("sidebar-card.js").exists());
    assert_eq!(sidebar_ext_path, extensions_root.join(SIDEBAR_EXTENSION_FILE));
    assert!(
        fs::read_to_string(&sidebar_ext_path)
            .unwrap()
            .contains(token)
    );

    // Create a mock Spicetify command shim that logs every invocation cleanly.
    let log_file = tmp.path().join("spicetify_calls.log");
    let mock_spicetify = tmp.path().join("mock-spicetify.cmd");
    fs::write(
        &mock_spicetify,
        format!(
            "@echo off\r\n\
             echo %*>>\"{}\"\r\n\
             if \"%1\"==\"config\" if \"%2\"==\"custom_apps\" if \"%3\"==\"\" echo marketplace\r\n\
             if \"%1\"==\"config\" if \"%2\"==\"extensions\" if \"%3\"==\"\" echo user-custom-ext.js\r\n\
             exit /b 0\r\n",
            log_file.display()
        ),
    )
    .unwrap();

    // 1. Register both `lyricsync` Custom App and `lyricsync-sidebar.js` extension.
    let ready = SpicetifyReady {
        exe_path: mock_spicetify.clone(),
        version: SpicetifyVersion {
            major: 2,
            minor: 42,
            patch: 8,
            raw: "2.42.8".to_owned(),
        },
        installed_by_us: false,
        freshly_installed: false,
        custom_apps_root: custom_apps_root.clone(),
        extensions_root: extensions_root.clone(),
        config_ini_path,
    };
    register_and_apply_custom_app(&ready).unwrap();

    let install_log = fs::read_to_string(&log_file).unwrap();
    assert!(
        install_log.contains("-q config custom_apps lyricsync"),
        "expected Custom App registration in log:\n{install_log}"
    );
    assert!(
        install_log.contains("-q config extensions lyricsync-sidebar.js"),
        "expected companion sidebar extension registration in log:\n{install_log}"
    );
    assert!(
        install_log.contains("-q apply"),
        "expected spicetify apply in log:\n{install_log}"
    );

    // 2. Clean uninstall (`installed_spicetify_by_us = false`): removes BOTH Custom App and
    //    sidebar extension + config entries while preserving unrelated user Custom Apps/Extensions!
    fs::write(&log_file, "").unwrap();
    let manifest = InstallManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        installer_version: Some("0.1.0".to_owned()),
        installed_spicetify_by_us: false,
        spicetify_exe_path: Some(mock_spicetify),
        spicetify_version: Some("2.42.8".to_owned()),
        spicetify_app_dir: Some(lyricsync_app_dir.clone()),
        spicetify_extension_path: Some(sidebar_ext_path.clone()),
        spotify_exe_path: None,
        spotify_version: None,
        xpui_spa_path: None,
        xpui_spa_sha256: None,
        installed_at_unix: None,
    };
    uninstall_spicetify_integration(Some(&manifest), &app_data, &local_app_data).unwrap();

    assert!(
        !lyricsync_app_dir.exists(),
        "CustomApps/lyricsync must be completely deleted on uninstall"
    );
    assert!(
        !sidebar_ext_path.exists(),
        "Extensions/lyricsync-sidebar.js must be completely deleted on uninstall"
    );
    assert!(
        user_app_dir.join("index.js").is_file(),
        "unrelated user CustomApps/marketplace must stay untouched"
    );
    assert!(
        user_ext_file.is_file(),
        "unrelated user Extensions/user-custom-ext.js must stay untouched"
    );

    let uninstall_log = fs::read_to_string(&log_file).unwrap();
    assert!(
        uninstall_log.contains("-q config custom_apps lyricsync-"),
        "expected Custom App config removal in log:\n{uninstall_log}"
    );
    assert!(
        uninstall_log.contains("-q config extensions lyricsync-sidebar.js-"),
        "expected sidebar extension config removal in log:\n{uninstall_log}"
    );
    assert!(
        uninstall_log.contains("-q -n apply"),
        "expected spicetify -q -n apply in log:\n{uninstall_log}"
    );
}

#[cfg(windows)]
#[test]
fn locked_executable_removal_atomically_renames_to_del_uuid_allowing_immediate_reinstall() {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let tmp = tempfile::tempdir().unwrap();
    let local_app_data = tmp.path().join("LocalAppData");
    let paths = RuntimePaths::from_local_app_data(&local_app_data).unwrap();
    paths.ensure_dirs().unwrap();

    // Copy a real Windows binary (`PING.EXE`) into `bin\lyricsync-setup.exe` and keep it running
    // so Windows locks the image file (identical to running uninstaller from "Installed Apps").
    let locked_exe = paths.bin_dir().join("lyricsync-setup.exe");
    fs::copy(r"C:\Windows\System32\PING.EXE", &locked_exe).unwrap();
    fs::write(paths.auth_key_path(), b"0123456789abcdef0123456789abcdef\n").unwrap();

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut child = Command::new(&locked_exe)
        .args(["-n", "30", "127.0.0.1"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .expect("spawn dummy locked exe");

    // Allow process image mapping to settle and assert it is actively running.
    std::thread::sleep(std::time::Duration::from_millis(150));
    assert!(
        child.try_wait().unwrap().is_none(),
        "dummy locked executable should still be running"
    );

    let outcome = remove_install_dir_safely(paths.root(), &local_app_data).unwrap();
    let tombstone_dir = match outcome {
        RemovalOutcome::RenamedForRunOnce {
            tombstone_dir,
            uuid,
        } => {
            assert_eq!(uuid.len(), 36);
            assert!(
                tombstone_dir
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("LyricSync.del.")
            );
            tombstone_dir
        }
        RemovalOutcome::RemovedImmediately => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("expected locked executable to trigger atomic rename to LyricSync.del.<uuid>");
        }
    };

    // Original `%LOCALAPPDATA%\LyricSync\` MUST be completely free for immediate reinstallation!
    assert!(!paths.root().exists());
    paths.ensure_dirs().unwrap();
    assert!(paths.root().is_dir());

    // Stop dummy process, then verify `sweep_stale_tombstones` cleans up `LyricSync.del.<uuid>`
    // without touching the freshly reinstalled `LyricSync\` directory.
    let _ = child.kill();
    let _ = child.wait();
    std::thread::sleep(std::time::Duration::from_millis(100));

    let swept = sweep_stale_tombstones(&local_app_data);
    assert_eq!(swept, 1);
    assert!(!tombstone_dir.exists());
    assert!(paths.root().is_dir());
}

#[test]
fn missing_payload_reports_actionable_list_of_missing_files() {
    let tmp = tempfile::tempdir().unwrap();
    let empty_src = tmp.path().join("empty_src");
    let empty_bin = tmp.path().join("empty_bin");
    fs::create_dir_all(&empty_src).unwrap();
    fs::create_dir_all(&empty_bin).unwrap();

    match discover_source_payload(&empty_src, &empty_bin) {
        Err(SetupError::MissingPayload { missing, .. }) => {
            assert!(missing.iter().any(|m| m.contains("lyricsync-agent.exe")));
            assert!(missing.iter().any(|m| m.contains("lyricsync-worker.exe")));
            assert!(missing.iter().any(|m| m.contains("onnxruntime.dll")));
            assert!(missing.iter().any(|m| m.contains("yt-dlp")));
            assert!(missing.iter().any(|m| m.contains("qjs.exe")));
        }
        other => panic!("expected MissingPayload error, got {other:?}"),
    }
}

// ============================================================================
// 8. Clean --update File Replacement (100% User Data Preservation)
// ============================================================================

#[test]
fn update_file_copy_replaces_only_binaries_and_ui_leaving_auth_cache_models_and_user_spicetify_untouched() {
    let tmp = tempfile::tempdir().unwrap();
    let local_app_data = tmp.path().join("LocalAppData");
    let roaming_app_data = tmp.path().join("RoamingAppData");
    let paths = RuntimePaths::from_local_app_data(&local_app_data).unwrap();
    paths.ensure_dirs().unwrap();

    // Pre-existing user data that MUST NEVER be deleted or overwritten by `--update`:
    let original_token = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";
    fs::write(paths.auth_key_path(), format!("{original_token}\n")).unwrap();
    let original_auth_bytes = fs::read(paths.auth_key_path()).unwrap();

    let cache_db_bytes = b"SQLITE_USER_GROQ_KEY_SETTINGS_AND_TRACK_OFFSETS";
    fs::write(paths.cache_db_path(), cache_db_bytes).unwrap();

    let model_path = paths.models_dir().join("model_q4.onnx");
    let model_bytes = b"ALIGNER_Q4_MODEL_BYTES_241MB_MOCK";
    fs::write(&model_path, model_bytes).unwrap();

    let dict_dir = paths.dicts_dir().join("ipadic-v3");
    fs::create_dir_all(&dict_dir).unwrap();
    let dict_file = dict_dir.join("sys.dic");
    fs::write(&dict_file, b"LAZY_CJK_DICT_BYTES").unwrap();

    // Existing binaries & runtime helpers
    fs::write(paths.bin_dir().join("lyricsync-agent.exe"), b"OLD_AGENT_010").unwrap();
    fs::write(paths.bin_dir().join("lyricsync-worker.exe"), b"OLD_WORKER_010").unwrap();
    fs::write(paths.bin_dir().join("lyricsync-setup.exe"), b"OLD_SETUP_010").unwrap();
    fs::write(paths.bin_dir().join("onnxruntime.dll"), b"EXISTING_ORT_DLL").unwrap();
    fs::write(paths.bin_dir().join("qjs.exe"), b"EXISTING_QJS").unwrap();
    let yt_dir = paths.bin_dir().join("yt-dlp");
    fs::create_dir_all(&yt_dir).unwrap();
    fs::write(yt_dir.join("yt-dlp.exe"), b"EXISTING_YTDLP").unwrap();

    // Existing Spicetify user themes, extensions, CustomApps + old LyricSync UI
    let spicetify_cfg = roaming_app_data.join("spicetify");
    let custom_apps_root = spicetify_cfg.join("CustomApps");
    let extensions_root = spicetify_cfg.join("Extensions");
    let themes_root = spicetify_cfg.join("Themes").join("Catppuccin");
    fs::create_dir_all(custom_apps_root.join("lyricsync")).unwrap();
    fs::create_dir_all(custom_apps_root.join("marketplace")).unwrap();
    fs::create_dir_all(&extensions_root).unwrap();
    fs::create_dir_all(&themes_root).unwrap();

    let user_theme_css = themes_root.join("user.css");
    fs::write(&user_theme_css, b"/* user catppuccin theme */").unwrap();
    let user_ext = extensions_root.join("user-adblock.js");
    fs::write(&user_ext, b"// unrelated user extension").unwrap();
    let user_app = custom_apps_root.join("marketplace").join("index.js");
    fs::write(&user_app, b"// unrelated user custom app").unwrap();

    fs::write(custom_apps_root.join("lyricsync").join("index.js"), b"// old v0.1.0 ui").unwrap();

    // Build flat extracted staging payload (v0.2.0 WITHOUT onnxruntime.dll first -> preserves existing ORT)
    let staged_src = paths.staging_dir().join("unpacked");
    let staged_app = staged_src.join("spicetify-app");
    fs::create_dir_all(&staged_app).unwrap();
    fs::write(staged_src.join("lyricsync-setup.exe"), b"NEW_SETUP_020").unwrap();
    fs::write(staged_src.join("lyricsync-agent.exe"), b"NEW_AGENT_020").unwrap();
    fs::write(staged_src.join("lyricsync-worker.exe"), b"NEW_WORKER_020").unwrap();
    fs::write(staged_app.join("manifest.json"), b"{\"name\":\"LyricSync\"}").unwrap();
    fs::write(staged_app.join("index.js"), b"// new v0.2.0 ui").unwrap();
    fs::write(staged_app.join("style.css"), b"/* new v0.2.0 css */").unwrap();
    fs::write(
        staged_app.join("sidebar-card.js"),
        b"(function(){ const T = \"__LYRICSYNC_TOKEN_PLACEHOLDER__\"; /* v0.2.0 */ })();\n",
    )
    .unwrap();

    let payload = discover_update_payload(&staged_src, &staged_src.join("lyricsync-setup.exe")).unwrap();
    assert!(payload.onnxruntime_dll.is_none());

    let lyricsync_app_dir = custom_apps_root.join("lyricsync");
    let summary = apply_update_files(&paths, &payload, &lyricsync_app_dir, &extensions_root).unwrap();

    // 1. Updated binaries & UI files replaced cleanly
    assert_eq!(fs::read(&summary.agent_exe).unwrap(), b"NEW_AGENT_020");
    assert_eq!(fs::read(&summary.worker_exe).unwrap(), b"NEW_WORKER_020");
    assert_eq!(fs::read(&summary.setup_exe).unwrap(), b"NEW_SETUP_020");
    assert_eq!(
        fs::read(lyricsync_app_dir.join("index.js")).unwrap(),
        b"// new v0.2.0 ui"
    );
    assert_eq!(
        fs::read(lyricsync_app_dir.join("style.css")).unwrap(),
        b"/* new v0.2.0 css */"
    );
    assert!(!lyricsync_app_dir.join("sidebar-card.js").exists());

    // 2. Regenerated token.js and lyricsync-sidebar.js use the EXACT existing auth.key
    let token_js = fs::read_to_string(lyricsync_app_dir.join("token.js")).unwrap();
    assert!(token_js.contains(original_token));
    let sidebar_js = fs::read_to_string(&summary.spicetify_extension_path).unwrap();
    assert!(sidebar_js.contains(original_token));
    assert!(sidebar_js.contains("/* v0.2.0 */"));

    // 3. 100% of user data and unrelated Spicetify files remain byte-for-byte untouched!
    assert_eq!(fs::read(paths.auth_key_path()).unwrap(), original_auth_bytes);
    assert_eq!(read_existing_auth_key(&paths.auth_key_path()).unwrap(), original_token);
    assert_eq!(fs::read(paths.cache_db_path()).unwrap(), cache_db_bytes);
    assert_eq!(fs::read(&model_path).unwrap(), model_bytes);
    assert_eq!(fs::read(&dict_file).unwrap(), b"LAZY_CJK_DICT_BYTES");
    assert_eq!(fs::read(paths.bin_dir().join("onnxruntime.dll")).unwrap(), b"EXISTING_ORT_DLL");
    assert_eq!(fs::read(paths.bin_dir().join("qjs.exe")).unwrap(), b"EXISTING_QJS");
    assert_eq!(fs::read(yt_dir.join("yt-dlp.exe")).unwrap(), b"EXISTING_YTDLP");
    assert_eq!(fs::read(&user_theme_css).unwrap(), b"/* user catppuccin theme */");
    assert_eq!(fs::read(&user_ext).unwrap(), b"// unrelated user extension");
    assert_eq!(fs::read(&user_app).unwrap(), b"// unrelated user custom app");

    // 4. Zero `.old` or `.staging` junk files left behind in bin/
    for entry in fs::read_dir(paths.bin_dir()).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        assert!(!name.ends_with(".old"), "leftover .old file found: {name}");
        assert!(!name.ends_with(".staging"), "leftover .staging file found: {name}");
    }

    // 5. When onnxruntime.dll IS included in payload, it is updated too
    fs::write(staged_src.join("onnxruntime.dll"), b"UPDATED_ORT_DLL_V2").unwrap();
    let payload_with_ort =
        discover_update_payload(&staged_src, &staged_src.join("lyricsync-setup.exe")).unwrap();
    assert!(payload_with_ort.onnxruntime_dll.is_some());
    apply_update_files(&paths, &payload_with_ort, &lyricsync_app_dir, &extensions_root).unwrap();
    assert_eq!(
        fs::read(paths.bin_dir().join("onnxruntime.dll")).unwrap(),
        b"UPDATED_ORT_DLL_V2"
    );
    assert_eq!(fs::read(paths.auth_key_path()).unwrap(), original_auth_bytes);

    // 6. `wait_for_pid_exit` returns immediately for 0 / self PID
    assert!(wait_for_pid_exit(0, std::time::Duration::from_millis(50)));
    assert!(wait_for_pid_exit(
        std::process::id(),
        std::time::Duration::from_millis(50)
    ));
}

// ============================================================================
// Test Helper: Minimal Valid ZIP Builder (Stored & Deflate)
// ============================================================================

fn build_test_zip(entries: &[(&str, &[u8], bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central_dir = Vec::new();

    for &(name, raw_data, use_deflate) in entries {
        let local_offset = out.len() as u32;
        let (method, compressed): (u16, Vec<u8>) = if use_deflate {
            let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
            enc.write_all(raw_data).unwrap();
            (8, enc.finish().unwrap())
        } else {
            (0, raw_data.to_vec())
        };

        let name_bytes = name.as_bytes();

        // Local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&method.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&0u32.to_le_bytes()); // crc32 (not checked by extractor)
        out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        out.extend_from_slice(&(raw_data.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(&compressed);

        // Central directory header
        central_dir.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central_dir.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // flags
        central_dir.extend_from_slice(&method.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes());
        central_dir.extend_from_slice(&0u32.to_le_bytes()); // crc32
        central_dir.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
        central_dir.extend_from_slice(&(raw_data.len() as u32).to_le_bytes());
        central_dir.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central_dir.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central_dir.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central_dir.extend_from_slice(&local_offset.to_le_bytes());
        central_dir.extend_from_slice(name_bytes);
    }

    let cd_offset = out.len() as u32;
    let cd_size = central_dir.len() as u32;
    out.extend_from_slice(&central_dir);

    // End of central directory record
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}
