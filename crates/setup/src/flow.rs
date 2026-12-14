//! End-to-end 1-click per-user Install (6 steps) and Zero-Byte Clean Uninstall (5 steps) flows.

use std::path::{Path, PathBuf};

use lyricsync_core::RuntimePaths;

use crate::SetupError;
use crate::deploy::{
    RemovalOutcome, apply_update_files, deploy_binaries, deploy_spicetify_app,
    deploy_spicetify_sidebar_extension, dir_size_kb, discover_source_payload,
    discover_update_payload, launch_agent_detached, remove_install_dir_safely,
    sweep_stale_tombstones,
};
use crate::manifest::{
    InstallManifest, MANIFEST_SCHEMA_VERSION, capture_xpui_fingerprint, load_manifest,
    load_or_create_auth_key, read_existing_auth_key, save_manifest_atomic, unix_now_secs,
};
use crate::process::{
    filtered_restart_manager_shutdown, stop_lyricsync_processes, wait_and_stop_for_update,
};
use crate::registry::{
    UninstallRegistration, register_autorun, register_uninstall_entry, remove_autorun,
    remove_uninstall_entry, schedule_runonce_cleanup, update_uninstall_version,
};
use crate::spicetify::{
    CUSTOM_APP_NAME, SIDEBAR_EXTENSION_FILE, apply_spicetify_for_update, ensure_spicetify_v2,
    register_and_apply_custom_app, resolve_absolute_spicetify_exe, resolve_spicetify_ui_dirs,
    uninstall_spicetify_integration,
};
use crate::spotify::{read_pe_file_version, verify_classic_spotify};
use crate::ui::is_running_elevated;

/// Summary returned after a successful per-user installation.
#[derive(Debug, Clone)]
pub struct InstallSummary {
    pub install_root: PathBuf,
    pub agent_exe: PathBuf,
    pub spicetify_app_dir: PathBuf,
    pub spicetify_extension_path: PathBuf,
    pub installed_spicetify_by_us: bool,
    pub spicetify_version: String,
    pub spotify_version: Option<String>,
}

/// Summary returned after a successful per-user in-place update (`--update`).
#[derive(Debug, Clone)]
pub struct UpdateSummary {
    pub version: String,
    pub agent_exe: PathBuf,
    pub spicetify_app_dir: PathBuf,
    pub spicetify_extension_path: PathBuf,
    pub spicetify_applied: bool,
}

/// Summary returned after a successful zero-byte per-user uninstallation.
#[derive(Debug, Clone)]
pub struct UninstallSummary {
    pub removed_spicetify: bool,
    pub removal_outcome: RemovalOutcome,
    pub runonce_value_name: Option<String>,
}

/// Resolves `%APPDATA%` and `%LOCALAPPDATA%` strictly for the current Windows user.
pub fn resolve_user_profile_dirs() -> Result<(PathBuf, PathBuf), SetupError> {
    let app_data = std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or(SetupError::MissingEnvVar("APPDATA"))?;
    let local_app_data = std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .ok_or(SetupError::MissingEnvVar("LOCALAPPDATA"))?;
    Ok((app_data, local_app_data))
}

/// Executes the complete 6-step strictly per-user installation flow (NO UAC / NO Admin):
///
/// 1. Refuse Administrator elevation cleanly before modifying anything.
/// 2. Verify classic desktop `%APPDATA%\Spotify\Spotify.exe` & `prefs` (detect Store version).
/// 3. Check Spicetify v2.x (abort gracefully on v3+); install silently with
///    `inject_css 0 replace_colors 0` if missing, or preserve all user themes/colors/extensions.
/// 4. Deploy binaries (`agent`, `worker`, `setup`, `onnxruntime.dll`, `bin/yt-dlp/`, `bin/qjs.exe`),
///    preserve or create persistent 256-bit `auth.key`, deploy `spicetify-app/` + isolated
///    `token.js`, register Custom App via absolute `spicetify.exe` and apply, and write
///    `install_manifest.json`.
/// 5. Register `HKCU\...\Run\LyricSync` and `HKCU\...\Uninstall\LyricSync`.
/// 6. Launch `lyricsync-agent.exe` detached and exit cleanly.
pub fn run_install(source_dir: &Path, self_exe: &Path) -> Result<InstallSummary, SetupError> {
    // Step 1: Refuse Administrator before touching anything.
    if is_running_elevated()? {
        return Err(SetupError::RunningElevated);
    }

    let (app_data, local_app_data) = resolve_user_profile_dirs()?;
    let paths = RuntimePaths::from_local_app_data(&local_app_data).map_err(|e| {
        SetupError::Internal {
            message: e.to_string(),
        }
    })?;

    // Step 2: Verify classic desktop Spotify (never touch anything if Store version or missing).
    let spotify = verify_classic_spotify(&app_data, &local_app_data)?;

    // Validate source payload exists BEFORE making any system changes (e.g., before installing Spicetify).
    let payload = discover_source_payload(source_dir, &paths.bin_dir())?;

    // Load any existing manifest so upgrades preserve `installed_spicetify_by_us`.
    let previous_manifest = load_manifest(&paths.install_manifest_path()).ok().flatten();

    // Step 3: Check Spicetify v2.x (abort on v3+) or silently install into `%LOCALAPPDATA%\spicetify`.
    let spicetify = ensure_spicetify_v2(
        &app_data,
        &local_app_data,
        &paths.cache_dir(),
        previous_manifest.as_ref(),
    )?;

    // Step 4: Clean deployment into `%LOCALAPPDATA%\LyricSync\` and Spicetify CustomApps.
    // Stop any running LyricSync agent/workers first so upgrades replace binaries cleanly.
    stop_lyricsync_processes(paths.root());
    let _ = sweep_stale_tombstones(&local_app_data);

    paths.ensure_dirs().map_err(|e| SetupError::Internal {
        message: e.to_string(),
    })?;

    let spicetify_app_dir = spicetify.custom_apps_root.join(CUSTOM_APP_NAME);
    let spicetify_extension_path = spicetify.extensions_root.join(SIDEBAR_EXTENSION_FILE);

    // Record `installed_spicetify_by_us` & current `Spotify.exe` version immediately so even an
    // interrupted setup can always be cleanly uninstalled.
    let mut manifest = InstallManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        installer_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        installed_spicetify_by_us: spicetify.installed_by_us,
        spicetify_exe_path: Some(spicetify.exe_path.clone()),
        spicetify_version: Some(spicetify.version.raw.clone()),
        spicetify_app_dir: Some(spicetify_app_dir.clone()),
        spicetify_extension_path: Some(spicetify_extension_path.clone()),
        spotify_exe_path: Some(spotify.exe_path.clone()),
        spotify_version: spotify.version.clone(),
        xpui_spa_path: None,
        xpui_spa_sha256: None,
        installed_at_unix: Some(unix_now_secs()),
    };
    save_manifest_atomic(&paths.install_manifest_path(), &manifest)?;

    let deployed = deploy_binaries(&paths, &payload, self_exe)?;

    // Persistent 256-bit `auth.key` (preserved on upgrades).
    let auth_token = load_or_create_auth_key(&paths.auth_key_path())?;

    // Copy `spicetify-app/` into `%APPDATA%\spicetify\CustomApps\lyricsync\` and write isolated `token.js`.
    deploy_spicetify_app(
        payload.spicetify_app_dir.as_deref(),
        &spicetify_app_dir,
        &auth_token,
    )?;

    // Deploy companion right-sidebar compact lyrics card extension to `%APPDATA%\spicetify\Extensions\lyricsync-sidebar.js`.
    let deployed_ext_path = deploy_spicetify_sidebar_extension(
        payload.spicetify_app_dir.as_deref(),
        &spicetify.extensions_root,
        &auth_token,
    )?;

    // Register Custom App + sidebar extension via absolute path `%LOCALAPPDATA%\spicetify\spicetify.exe` and apply.
    register_and_apply_custom_app(&spicetify)?;

    // Capture post-apply `xpui` fingerprint for `lyricsync-agent`'s non-intrusive update check.
    let (xpui_path, xpui_hash) = capture_xpui_fingerprint(&spotify.dir);
    manifest.spicetify_extension_path = Some(deployed_ext_path.clone());
    manifest.xpui_spa_path = xpui_path;
    manifest.xpui_spa_sha256 = xpui_hash;
    manifest.installed_at_unix = Some(unix_now_secs());
    save_manifest_atomic(&paths.install_manifest_path(), &manifest)?;

    // Step 5: Windows per-user registration (`HKCU` only).
    register_autorun(&deployed.agent_exe)?;
    let reg_entry = UninstallRegistration::for_install(
        paths.root(),
        &deployed.setup_exe,
        &deployed.agent_exe,
        env!("CARGO_PKG_VERSION"),
        dir_size_kb(paths.root()),
    );
    register_uninstall_entry(&reg_entry)?;

    // Step 6: Launch `lyricsync-agent.exe` detached and exit cleanly.
    launch_agent_detached(&deployed.agent_exe)?;

    Ok(InstallSummary {
        install_root: paths.root().to_path_buf(),
        agent_exe: deployed.agent_exe,
        spicetify_app_dir,
        spicetify_extension_path: deployed_ext_path,
        installed_spicetify_by_us: spicetify.installed_by_us,
        spicetify_version: spicetify.version.raw,
        spotify_version: spotify.version,
    })
}

/// Executes the clean per-user in-place update flow (`--update --source <dir> --wait-pid <pid>`,
/// strictly NO UAC / NO Administrator privileges):
///
/// 1. Wait up to 10s for `wait_pid` (`lyricsync-agent.exe`) to exit cleanly; terminate any
///    surviving `lyricsync-agent.exe` / `lyricsync-worker.exe` cleanly.
/// 2. Run filtered Windows Restart Manager ONLY on `lyricsync-*.exe` and `Spotify.exe`
///    (NEVER touching `explorer.exe` or system services).
/// 3. Replace ONLY binaries (`lyricsync-agent.exe`, `lyricsync-worker.exe`, `lyricsync-setup.exe`,
///    optional `onnxruntime.dll`) and Spicetify UI files (`CustomApps/lyricsync/` +
///    `Extensions/lyricsync-sidebar.js` + regenerated isolated `token.js` from EXISTING `auth.key`).
///    NEVER touches `cache\models\`, `cache\dicts\`, `cache\cache.sqlite`, `auth.key`, or
///    unrelated user Spicetify themes/extensions.
/// 4. Update `DisplayVersion` in `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\LyricSync`
///    and update version/fingerprint metadata in `install_manifest.json` (preserving existing fields).
/// 5. Invoke `%LOCALAPPDATA%\spicetify\spicetify.exe` by strict absolute path (`spicetify apply`).
/// 6. Launch the newly installed `%LOCALAPPDATA%\LyricSync\bin\lyricsync-agent.exe` detached
///    (the new agent sweeps `cache\staging\` automatically once this staging `setup.exe` exits).
pub fn run_update(
    source_dir: &Path,
    self_exe: &Path,
    wait_pid: Option<u32>,
) -> Result<UpdateSummary, SetupError> {
    if is_running_elevated()? {
        return Err(SetupError::RunningElevated);
    }

    let (app_data, local_app_data) = resolve_user_profile_dirs()?;
    let paths = RuntimePaths::from_local_app_data(&local_app_data).map_err(|e| {
        SetupError::Internal {
            message: e.to_string(),
        }
    })?;

    // Validate update payload & existing auth.key BEFORE stopping any running processes.
    let payload = discover_update_payload(source_dir, self_exe)?;
    let _ = read_existing_auth_key(&paths.auth_key_path())?;

    // Step 1: Wait up to 10s for `<wait-pid>` to exit cleanly; terminate lingering agent/worker.
    wait_and_stop_for_update(wait_pid, paths.root());

    // Step 2: Filtered Windows Restart Manager ONLY on `lyricsync-*.exe` and `Spotify.exe`.
    let spotify_dir = app_data.join("Spotify");
    let locked_candidates = vec![
        paths.bin_dir().join("lyricsync-agent.exe"),
        paths.bin_dir().join("lyricsync-worker.exe"),
        paths.bin_dir().join("lyricsync-setup.exe"),
        paths.bin_dir().join("onnxruntime.dll"),
        spotify_dir.join("Spotify.exe"),
        spotify_dir.join("Apps").join("xpui").join("index.html"),
        spotify_dir.join("Apps").join("xpui.spa"),
    ];
    let _ = filtered_restart_manager_shutdown(&locked_candidates, true);

    // Load existing install_manifest.json so we preserve `installed_spicetify_by_us` and all paths.
    let existing_manifest = load_manifest(&paths.install_manifest_path()).ok().flatten();
    let spicetify_exe = resolve_absolute_spicetify_exe(existing_manifest.as_ref(), &local_app_data);
    let (spicetify_app_dir, spicetify_extensions_root) =
        resolve_spicetify_ui_dirs(existing_manifest.as_ref(), spicetify_exe.as_deref(), &app_data);

    // Step 3: Replace ONLY binaries and Spicetify UI files (preserving 100% of user data).
    let updated = apply_update_files(
        &paths,
        &payload,
        &spicetify_app_dir,
        &spicetify_extensions_root,
    )?;

    // Step 5 (before manifest fingerprint capture): Call `spicetify.exe` strictly by absolute path.
    let mut spicetify_applied = false;
    if let Some(ref exe) = spicetify_exe {
        apply_spicetify_for_update(exe, &app_data)?;
        spicetify_applied = true;
    }

    // Step 4: Update `DisplayVersion` in HKCU Uninstall registry & version metadata in manifest.
    let new_version = env!("CARGO_PKG_VERSION");
    let _ = update_uninstall_version(new_version, dir_size_kb(paths.root()));

    let mut manifest = existing_manifest.unwrap_or(InstallManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        ..InstallManifest::default()
    });
    manifest.installer_version = Some(new_version.to_owned());
    manifest.spicetify_app_dir = Some(updated.spicetify_app_dir.clone());
    manifest.spicetify_extension_path = Some(updated.spicetify_extension_path.clone());
    if let Some(ref exe) = spicetify_exe {
        manifest.spicetify_exe_path = Some(exe.clone());
    }
    let spotify_exe = manifest
        .spotify_exe_path
        .clone()
        .unwrap_or_else(|| spotify_dir.join("Spotify.exe"));
    if let Some(ver) = read_pe_file_version(&spotify_exe) {
        manifest.spotify_version = Some(ver);
    }
    let (xpui_path, xpui_hash) = capture_xpui_fingerprint(&spotify_dir);
    if xpui_path.is_some() {
        manifest.xpui_spa_path = xpui_path;
        manifest.xpui_spa_sha256 = xpui_hash;
    }
    manifest.installed_at_unix = Some(unix_now_secs());
    save_manifest_atomic(&paths.install_manifest_path(), &manifest)?;

    // Step 6: Launch the newly installed `lyricsync-agent.exe` detached.
    // The new agent will sweep `cache\staging\` cleanly once this staging `setup.exe` exits.
    launch_agent_detached(&updated.agent_exe)?;

    Ok(UpdateSummary {
        version: new_version.to_owned(),
        agent_exe: updated.agent_exe,
        spicetify_app_dir: updated.spicetify_app_dir,
        spicetify_extension_path: updated.spicetify_extension_path,
        spicetify_applied,
    })
}

/// Executes the complete 5-step zero-byte clean per-user uninstallation flow (NO UAC):
///
/// 1. Signal `lyricsync-agent.exe` to exit gracefully; terminate remaining `lyricsync-*` processes.
/// 2. Use filtered Windows Restart Manager ONLY on `lyricsync-*.exe` and `Spotify.exe`
///    (NEVER touch `explorer.exe` or system services).
/// 3. Read `install_manifest.json` and call `%LOCALAPPDATA%\spicetify\spicetify.exe` by absolute
///    path to either remove ONLY `lyricsync` Custom App (`installed_spicetify_by_us == false`) or
///    fully restore Spotify and remove Spicetify + clean user `PATH` (`true`).
/// 4. Delete `HKCU\...\Run\LyricSync` and `HKCU\...\Uninstall\LyricSync`.
/// 5. Defender-safe & reinstall-safe removal of `%LOCALAPPDATA%\LyricSync\` (atomic rename to
///    `%LOCALAPPDATA%\LyricSync.del.<uuid>` + one-shot `HKCU\...\RunOnce` if momentarily locked).
pub fn run_uninstall() -> Result<UninstallSummary, SetupError> {
    if is_running_elevated()? {
        return Err(SetupError::RunningElevated);
    }

    let (app_data, local_app_data) = resolve_user_profile_dirs()?;
    let paths = RuntimePaths::from_local_app_data(&local_app_data).map_err(|e| {
        SetupError::Internal {
            message: e.to_string(),
        }
    })?;

    // Read manifest BEFORE removing anything (defaults safely to `installed_spicetify_by_us = false`).
    let manifest = load_manifest(&paths.install_manifest_path()).ok().flatten();
    let installed_spicetify_by_us = manifest
        .as_ref()
        .is_some_and(|m| m.installed_spicetify_by_us);

    // Step 1: Signal `lyricsync-agent.exe` gracefully, then safely terminate lingering `lyricsync-*`.
    stop_lyricsync_processes(paths.root());

    // Step 2: Filtered Windows Restart Manager ONLY on `lyricsync-*.exe` and `Spotify.exe`
    // (NEVER touching `explorer.exe` or system services).
    let spotify_dir = app_data.join("Spotify");
    let locked_candidates = vec![
        paths.bin_dir().join("lyricsync-agent.exe"),
        paths.bin_dir().join("lyricsync-worker.exe"),
        paths.bin_dir().join("onnxruntime.dll"),
        paths.bin_dir().join("qjs.exe"),
        paths.bin_dir().join("yt-dlp").join("yt-dlp.exe"),
        paths.cache_db_path(),
        spotify_dir.join("Spotify.exe"),
        spotify_dir.join("Apps").join("xpui").join("index.html"),
        spotify_dir.join("Apps").join("xpui.spa"),
    ];
    let _ = filtered_restart_manager_shutdown(&locked_candidates, true);

    // Step 3: Clean up Spicetify strictly via absolute `spicetify.exe` path.
    uninstall_spicetify_integration(manifest.as_ref(), &app_data, &local_app_data)?;

    // Step 4: Delete `HKCU\...\Run\LyricSync` and `HKCU\...\Uninstall\LyricSync`.
    remove_autorun()?;
    remove_uninstall_entry()?;

    // Step 5: Defender-safe & reinstall-safe removal of `%LOCALAPPDATA%\LyricSync\`.
    let removal_outcome = remove_install_dir_safely(paths.root(), &local_app_data)?;
    let runonce_value_name = match &removal_outcome {
        RemovalOutcome::RemovedImmediately => None,
        RemovalOutcome::RenamedForRunOnce {
            tombstone_dir,
            uuid,
        } => Some(schedule_runonce_cleanup(tombstone_dir, uuid)?),
    };

    Ok(UninstallSummary {
        removed_spicetify: installed_spicetify_by_us,
        removal_outcome,
        runonce_value_name,
    })
}
