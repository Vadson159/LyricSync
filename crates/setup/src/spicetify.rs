//! Spicetify v2.x version detection, silent per-user installation, Custom App registration,
//! and clean restoration/unregistration — ALWAYS invoked by absolute path (never relying on `PATH`).

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use flate2::read::DeflateDecoder;
use lyricsync_core::DEFAULT_USER_AGENT;
use reqwest::header::USER_AGENT;
use serde::Deserialize;

use crate::SetupError;
use crate::manifest::InstallManifest;
use crate::registry;

/// Custom App directory / config identifier registered in Spicetify.
pub const CUSTOM_APP_NAME: &str = "lyricsync";

/// Companion right-sidebar lyrics card extension filename registered in Spicetify.
pub const SIDEBAR_EXTENSION_FILE: &str = "lyricsync-sidebar.js";

/// GitHub Releases API URL for latest Spicetify CLI release.
pub const SPICETIFY_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/spicetify/cli/releases/latest";

/// GitHub Releases API URL listing recent Spicetify CLI releases (fallback if `latest` is v3+).
pub const SPICETIFY_RELEASES_LIST_URL: &str =
    "https://api.github.com/repos/spicetify/cli/releases?per_page=15";

/// Parsed semantic version reported by `spicetify -v`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpicetifyVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    pub raw: String,
}

/// Output captured from invoking `spicetify.exe` silently.
#[derive(Debug, Clone)]
pub struct SpicetifyCmdOutput {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl SpicetifyCmdOutput {
    #[must_use]
    pub fn combined_trimmed(&self) -> String {
        let out = self.stdout.trim();
        let err = self.stderr.trim();
        match (out.is_empty(), err.is_empty()) {
            (true, true) => String::new(),
            (false, true) => out.to_owned(),
            (true, false) => err.to_owned(),
            (false, false) => format!("{out}\n{err}"),
        }
    }
}

/// Outcome of ensuring Spicetify v2.x is ready during install.
#[derive(Debug, Clone)]
pub struct SpicetifyReady {
    /// Absolute path to `spicetify.exe`.
    pub exe_path: PathBuf,
    /// Verified Spicetify v2.x version string.
    pub version: SpicetifyVersion,
    /// `true` if installed by LyricSync (either in this run or a previous LyricSync install).
    pub installed_by_us: bool,
    /// `true` if Spicetify was freshly installed during this exact run.
    pub freshly_installed: bool,
    /// Resolved Spicetify CustomApps directory (e.g. `%APPDATA%\spicetify\CustomApps`).
    pub custom_apps_root: PathBuf,
    /// Resolved Spicetify Extensions directory (e.g. `%APPDATA%\spicetify\Extensions`).
    pub extensions_root: PathBuf,
    /// Resolved Spicetify config file (`%APPDATA%\spicetify\config-xpui.ini`).
    pub config_ini_path: PathBuf,
}

/// Canonical Spicetify CLI install directory (`%LOCALAPPDATA%\spicetify`).
#[must_use]
pub fn default_spicetify_dir(local_app_data: &Path) -> PathBuf {
    local_app_data.join("spicetify")
}

/// Canonical Spicetify CLI executable (`%LOCALAPPDATA%\spicetify\spicetify.exe`).
#[must_use]
pub fn default_spicetify_exe(local_app_data: &Path) -> PathBuf {
    default_spicetify_dir(local_app_data).join("spicetify.exe")
}

/// Canonical Spicetify user config directory (`%APPDATA%\spicetify`).
#[must_use]
pub fn default_spicetify_config_dir(app_data: &Path) -> PathBuf {
    app_data.join("spicetify")
}

/// Parses the output of `spicetify -v` (e.g. `"2.42.8"`, `"v2.42.8"`, `"spicetify v2.42.8"`,
/// `"3.0.0-alpha.1"`).
pub fn parse_spicetify_version(raw: &str) -> Result<SpicetifyVersion, SetupError> {
    let trimmed = raw.trim();
    for token in trimmed.split_whitespace() {
        let candidate = token.trim_start_matches(['v', 'V']);
        let core = candidate
            .split(['-', '+'])
            .next()
            .unwrap_or_default()
            .trim_end_matches(|c: char| !c.is_ascii_digit());
        let parts: Vec<&str> = core.split('.').collect();
        if parts.len() >= 2
            && let (Ok(major), Ok(minor)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>())
        {
            let patch = parts
                .get(2)
                .and_then(|p| p.parse::<u32>().ok())
                .unwrap_or(0);
            return Ok(SpicetifyVersion {
                major,
                minor,
                patch,
                raw: format!("{major}.{minor}.{patch}"),
            });
        }
    }

    Err(SetupError::SpicetifyVersionParse {
        raw: trimmed.to_owned(),
    })
}

/// Validates that `ver` is a supported Spicetify v2.x release.
///
/// Explicitly aborts gracefully if Spicetify v3+ (incompatible layout) is detected.
pub fn validate_spicetify_v2(ver: &SpicetifyVersion) -> Result<(), SetupError> {
    if ver.major == 2 {
        return Ok(());
    }
    if ver.major >= 3 {
        return Err(SetupError::IncompatibleSpicetifyV3 {
            version: ver.raw.clone(),
        });
    }
    Err(SetupError::UnsupportedSpicetifyVersion {
        version: ver.raw.clone(),
    })
}

/// Returns `true` if `custom_apps` config output already contains `app_name` (case-insensitive).
#[must_use]
pub fn custom_apps_contains(config_output: &str, app_name: &str) -> bool {
    spicetify_config_list_contains(config_output, app_name)
}

/// Returns `true` if `extensions` config output already contains `extension_name` (case-insensitive).
#[must_use]
pub fn extensions_contains(config_output: &str, extension_name: &str) -> bool {
    spicetify_config_list_contains(config_output, extension_name)
}

fn spicetify_config_list_contains(config_output: &str, item: &str) -> bool {
    config_output
        .lines()
        .flat_map(|line| line.split('|'))
        .map(str::trim)
        .any(|entry| entry.eq_ignore_ascii_case(item))
}

/// Inspects `config-xpui.ini` + `<config_dir>\Backup` to determine whether Spicetify already has a
/// populated Spotify backup.
#[must_use]
pub fn has_existing_spicetify_backup(config_ini_path: &Path) -> bool {
    let Some(config_dir) = config_ini_path.parent() else {
        return false;
    };
    let backup_dir = config_dir.join("Backup");
    let has_backup_files = fs::read_dir(&backup_dir)
        .ok()
        .is_some_and(|mut entries| entries.next().is_some());
    if !has_backup_files {
        return false;
    }

    let Ok(ini) = fs::read_to_string(config_ini_path) else {
        return false;
    };
    ini_backup_section_has_version(&ini)
}

/// Parses a Spicetify `config-xpui.ini` string to check whether `[Backup]` records a non-empty
/// `version = ...` value.
#[must_use]
pub fn ini_backup_section_has_version(ini_text: &str) -> bool {
    let mut in_backup = false;
    for raw_line in ini_text.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_backup = line.eq_ignore_ascii_case("[Backup]");
            continue;
        }
        if in_backup
            && let Some((key, val)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("version")
            && !val.trim().is_empty()
        {
            return true;
        }
    }
    false
}

/// Detects an existing `spicetify.exe` installation during install.
///
/// Prefers `%LOCALAPPDATA%\spicetify\spicetify.exe`, falling back to any existing `spicetify.exe`
/// located on `PATH` (resolved to an absolute path) so Scoop/Winget installations are respected
/// rather than duplicated.
#[must_use]
pub fn find_existing_spicetify_exe(local_app_data: &Path) -> Option<PathBuf> {
    let canonical = default_spicetify_exe(local_app_data);
    if canonical.is_file() {
        return Some(canonical);
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("spicetify.exe");
            if candidate.is_file() && candidate.is_absolute() {
                return Some(candidate);
            }
        }
    }

    None
}

/// Resolves the strict absolute path to `spicetify.exe` (`%LOCALAPPDATA%\spicetify\spicetify.exe`
/// or the validated absolute path recorded in `install_manifest.json`) — NEVER relies on `PATH`.
#[must_use]
pub fn resolve_absolute_spicetify_exe(
    manifest: Option<&InstallManifest>,
    local_app_data: &Path,
) -> Option<PathBuf> {
    let default_exe = default_spicetify_exe(local_app_data);
    if default_exe.is_file() {
        return Some(default_exe);
    }

    if let Some(m) = manifest
        && let Some(recorded) = m.spicetify_exe_path.as_ref()
        && recorded.is_absolute()
        && recorded.is_file()
    {
        return Some(recorded.clone());
    }

    None
}

/// Resolves the absolute path to `spicetify.exe` during uninstall — NEVER relies on `PATH`.
#[must_use]
pub fn resolve_spicetify_exe_for_uninstall(
    manifest: Option<&InstallManifest>,
    local_app_data: &Path,
) -> Option<PathBuf> {
    resolve_absolute_spicetify_exe(manifest, local_app_data)
}

/// Runs `spicetify.exe` by **strict absolute path** with `CREATE_NO_WINDOW`.
pub fn run_spicetify(exe: &Path, args: &[&str]) -> Result<SpicetifyCmdOutput, SetupError> {
    if !exe.is_absolute() {
        return Err(SetupError::Internal {
            message: format!(
                "refusing to invoke spicetify via non-absolute path: {}",
                exe.display()
            ),
        });
    }

    let mut cmd = Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd.output().map_err(|source| SetupError::SpicetifyExec {
        cmd: format!("{} {}", exe.display(), args.join(" ")),
        detail: source.to_string(),
    })?;

    Ok(SpicetifyCmdOutput {
        success: output.status.success(),
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Queries `<exe> -v` and validates that Spicetify is v2.x (aborts on v3+).
pub fn query_and_validate_spicetify_version(exe: &Path) -> Result<SpicetifyVersion, SetupError> {
    let out = run_spicetify(exe, &["-v"])?;
    if !out.success {
        return Err(SetupError::SpicetifyExec {
            cmd: format!("{} -v", exe.display()),
            detail: out.combined_trimmed(),
        });
    }
    let ver = parse_spicetify_version(&out.combined_trimmed())?;
    validate_spicetify_v2(&ver)?;
    Ok(ver)
}

/// Ensures Spicetify v2.x is installed and configured appropriately:
/// - If already installed: validates v2.x (aborts on v3+), preserves existing themes, colors,
///   and extensions completely untouched, and retains prior `installed_spicetify_by_us` flag on
///   upgrades.
/// - If NOT installed: silently downloads and extracts Spicetify CLI v2.x into
///   `%LOCALAPPDATA%\spicetify\`, adds it to user `PATH`, and sets
///   `inject_css 0 replace_colors 0`.
pub fn ensure_spicetify_v2(
    app_data: &Path,
    local_app_data: &Path,
    staging_parent: &Path,
    previous_manifest: Option<&InstallManifest>,
) -> Result<SpicetifyReady, SetupError> {
    let prev_installed_by_us = previous_manifest.is_some_and(|m| m.installed_spicetify_by_us);

    if let Some(existing_exe) = find_existing_spicetify_exe(local_app_data) {
        let version = query_and_validate_spicetify_version(&existing_exe)?;
        let (config_ini_path, custom_apps_root, extensions_root) =
            resolve_config_and_apps_dirs(&existing_exe, app_data);
        return Ok(SpicetifyReady {
            exe_path: existing_exe,
            version,
            installed_by_us: prev_installed_by_us,
            freshly_installed: false,
            custom_apps_root,
            extensions_root,
            config_ini_path,
        });
    }

    // Not installed: silently install Spicetify CLI v2.x into `%LOCALAPPDATA%\spicetify`.
    let target_dir = default_spicetify_dir(local_app_data);
    install_spicetify_cli_v2(&target_dir, staging_parent)?;

    let exe_path = default_spicetify_exe(local_app_data);
    let version = query_and_validate_spicetify_version(&exe_path)?;

    // Register `%LOCALAPPDATA%\spicetify` in per-user `HKCU\Environment\Path`.
    let _ = registry::add_dir_to_user_path(&target_dir);

    // Configure `inject_css 0 replace_colors 0` ONLY when we installed Spicetify ourselves
    // (prevents UI hover lag on high-refresh / multi-monitor setups).
    let cfg_out = run_spicetify(
        &exe_path,
        &["-q", "config", "inject_css", "0", "replace_colors", "0"],
    )?;
    if !cfg_out.success {
        return Err(SetupError::SpicetifyExec {
            cmd: format!(
                "{} -q config inject_css 0 replace_colors 0",
                exe_path.display()
            ),
            detail: cfg_out.combined_trimmed(),
        });
    }

    let (config_ini_path, custom_apps_root, extensions_root) =
        resolve_config_and_apps_dirs(&exe_path, app_data);
    Ok(SpicetifyReady {
        exe_path,
        version,
        installed_by_us: true,
        freshly_installed: true,
        custom_apps_root,
        extensions_root,
        config_ini_path,
    })
}

/// Registers `lyricsync` Custom App and `lyricsync-sidebar.js` companion extension via absolute
/// `spicetify.exe` path and applies cleanly.
pub fn register_and_apply_custom_app(ready: &SpicetifyReady) -> Result<(), SetupError> {
    // Check existing `custom_apps` first so repeated installs never duplicate `lyricsync`.
    let existing_apps = run_spicetify(&ready.exe_path, &["config", "custom_apps"])?;
    if !custom_apps_contains(&existing_apps.stdout, CUSTOM_APP_NAME) {
        let reg = run_spicetify(
            &ready.exe_path,
            &["-q", "config", "custom_apps", CUSTOM_APP_NAME],
        )?;
        if !reg.success {
            return Err(SetupError::SpicetifyExec {
                cmd: format!(
                    "{} -q config custom_apps {CUSTOM_APP_NAME}",
                    ready.exe_path.display()
                ),
                detail: reg.combined_trimmed(),
            });
        }
    }

    // Check existing `extensions` first so repeated installs never duplicate `lyricsync-sidebar.js`.
    let existing_exts = run_spicetify(&ready.exe_path, &["config", "extensions"])?;
    if !extensions_contains(&existing_exts.stdout, SIDEBAR_EXTENSION_FILE) {
        let reg_ext = run_spicetify(
            &ready.exe_path,
            &["-q", "config", "extensions", SIDEBAR_EXTENSION_FILE],
        )?;
        if !reg_ext.success {
            return Err(SetupError::SpicetifyExec {
                cmd: format!(
                    "{} -q config extensions {SIDEBAR_EXTENSION_FILE}",
                    ready.exe_path.display()
                ),
                detail: reg_ext.combined_trimmed(),
            });
        }
    }

    let needs_backup = ready.freshly_installed || !has_existing_spicetify_backup(&ready.config_ini_path);
    if needs_backup {
        let out = run_spicetify(&ready.exe_path, &["-q", "backup", "apply"])?;
        if !out.success {
            return Err(SetupError::SpicetifyExec {
                cmd: format!("{} -q backup apply", ready.exe_path.display()),
                detail: out.combined_trimmed(),
            });
        }
        return Ok(());
    }

    let apply_out = run_spicetify(&ready.exe_path, &["-q", "apply"])?;
    if apply_out.success {
        return Ok(());
    }

    // If Spotify updated since the user's last backup, retry with `backup apply`.
    let combined = apply_out.combined_trimmed().to_ascii_lowercase();
    if combined.contains("backup") || combined.contains("version") || combined.contains("restore") {
        let retry = run_spicetify(&ready.exe_path, &["-q", "backup", "apply"])?;
        if retry.success {
            return Ok(());
        }
        return Err(SetupError::SpicetifyExec {
            cmd: format!("{} -q backup apply", ready.exe_path.display()),
            detail: retry.combined_trimmed(),
        });
    }

    Err(SetupError::SpicetifyExec {
        cmd: format!("{} -q apply", ready.exe_path.display()),
        detail: apply_out.combined_trimmed(),
    })
}

/// Applies updated `spicetify-app` and `lyricsync-sidebar.js` files during `--update` using ONLY
/// the strict absolute path to `spicetify.exe` (NEVER touches user themes/colors/other extensions).
pub fn apply_spicetify_for_update(exe: &Path, app_data: &Path) -> Result<(), SetupError> {
    let (config_ini_path, _, _) = resolve_config_and_apps_dirs(exe, app_data);

    // Idempotently ensure both LyricSync entries remain registered without disturbing user items.
    let existing_apps = run_spicetify(exe, &["config", "custom_apps"])?;
    if !custom_apps_contains(&existing_apps.stdout, CUSTOM_APP_NAME) {
        let reg = run_spicetify(exe, &["-q", "config", "custom_apps", CUSTOM_APP_NAME])?;
        if !reg.success {
            return Err(SetupError::SpicetifyExec {
                cmd: format!("{} -q config custom_apps {CUSTOM_APP_NAME}", exe.display()),
                detail: reg.combined_trimmed(),
            });
        }
    }

    let existing_exts = run_spicetify(exe, &["config", "extensions"])?;
    if !extensions_contains(&existing_exts.stdout, SIDEBAR_EXTENSION_FILE) {
        let reg_ext = run_spicetify(exe, &["-q", "config", "extensions", SIDEBAR_EXTENSION_FILE])?;
        if !reg_ext.success {
            return Err(SetupError::SpicetifyExec {
                cmd: format!(
                    "{} -q config extensions {SIDEBAR_EXTENSION_FILE}",
                    exe.display()
                ),
                detail: reg_ext.combined_trimmed(),
            });
        }
    }

    if !has_existing_spicetify_backup(&config_ini_path) {
        let out = run_spicetify(exe, &["-q", "backup", "apply"])?;
        if !out.success {
            return Err(SetupError::SpicetifyExec {
                cmd: format!("{} -q backup apply", exe.display()),
                detail: out.combined_trimmed(),
            });
        }
        return Ok(());
    }

    let apply_out = run_spicetify(exe, &["-q", "apply"])?;
    if apply_out.success {
        return Ok(());
    }

    let combined = apply_out.combined_trimmed().to_ascii_lowercase();
    if combined.contains("backup") || combined.contains("version") || combined.contains("restore") {
        let retry = run_spicetify(exe, &["-q", "backup", "apply"])?;
        if retry.success {
            return Ok(());
        }
        return Err(SetupError::SpicetifyExec {
            cmd: format!("{} -q backup apply", exe.display()),
            detail: retry.combined_trimmed(),
        });
    }

    Err(SetupError::SpicetifyExec {
        cmd: format!("{} -q apply", exe.display()),
        detail: apply_out.combined_trimmed(),
    })
}

/// Resolves `(custom_apps_root, extensions_root)` for Spicetify using the existing manifest or
/// `%APPDATA%\spicetify\` defaults.
#[must_use]
pub fn resolve_spicetify_ui_dirs(
    manifest: Option<&InstallManifest>,
    exe: Option<&Path>,
    app_data: &Path,
) -> (PathBuf, PathBuf) {
    if let Some(m) = manifest
        && let Some(app_dir) = m.spicetify_app_dir.as_ref()
        && let Some(custom_apps_root) = app_dir.parent()
    {
        let exts_root = m
            .spicetify_extension_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                custom_apps_root
                    .parent()
                    .map(|p| p.join("Extensions"))
                    .unwrap_or_else(|| default_spicetify_config_dir(app_data).join("Extensions"))
            });
        return (app_dir.clone(), exts_root);
    }

    if let Some(spicetify_exe) = exe {
        let (_, custom_apps_root, extensions_root) =
            resolve_config_and_apps_dirs(spicetify_exe, app_data);
        return (custom_apps_root.join(CUSTOM_APP_NAME), extensions_root);
    }

    let cfg = default_spicetify_config_dir(app_data);
    (cfg.join("CustomApps").join(CUSTOM_APP_NAME), cfg.join("Extensions"))
}

/// Removes LyricSync from Spicetify during uninstall using ONLY the absolute `spicetify.exe` path:
/// - If `installed_spicetify_by_us == false`: disables ONLY the `lyricsync` Custom App and the
///   `lyricsync-sidebar.js` companion extension, deletes `%APPDATA%\spicetify\CustomApps\lyricsync\`
///   and `%APPDATA%\spicetify\Extensions\lyricsync-sidebar.js`, and runs `spicetify -q -n apply`
///   (all user themes, colors, other extensions, and other Custom Apps remain completely intact).
/// - If `installed_spicetify_by_us == true`: runs `spicetify -q -n restore`, deletes
///   `%APPDATA%\spicetify` and `%LOCALAPPDATA%\spicetify`, and cleans `%LOCALAPPDATA%\spicetify`
///   from user `HKCU\Environment\Path`.
pub fn uninstall_spicetify_integration(
    manifest: Option<&InstallManifest>,
    app_data: &Path,
    local_app_data: &Path,
) -> Result<(), SetupError> {
    let installed_by_us = manifest.is_some_and(|m| m.installed_spicetify_by_us);
    let spicetify_exe = resolve_spicetify_exe_for_uninstall(manifest, local_app_data);

    if installed_by_us {
        if let Some(ref exe) = spicetify_exe {
            let _ = run_spicetify(exe, &["-q", "-n", "restore"]);
        }

        let roaming_spicetify = default_spicetify_config_dir(app_data);
        if roaming_spicetify.exists() {
            let _ = fs::remove_dir_all(&roaming_spicetify);
        }

        // Also remove any custom-located LyricSync Custom App / companion extension recorded in manifest.
        remove_lyricsync_spicetify_files(manifest, app_data);

        let local_spicetify = default_spicetify_dir(local_app_data);
        if local_spicetify.exists() {
            let _ = fs::remove_dir_all(&local_spicetify);
        }

        let _ = registry::remove_dir_from_user_path(
            &local_spicetify,
            &[r"%LOCALAPPDATA%\spicetify", r"%localappdata%\spicetify"],
        );
        return Ok(());
    }

    // User already had Spicetify: remove ONLY our Custom App and companion sidebar extension,
    // preserving all user themes, colors, other extensions, and other Custom Apps.
    if let Some(ref exe) = spicetify_exe {
        let remove_app_flag = format!("{CUSTOM_APP_NAME}-");
        let _ = run_spicetify(exe, &["-q", "config", "custom_apps", &remove_app_flag]);

        let remove_ext_flag = format!("{SIDEBAR_EXTENSION_FILE}-");
        let _ = run_spicetify(exe, &["-q", "config", "extensions", &remove_ext_flag]);
    }

    remove_lyricsync_spicetify_files(manifest, app_data);

    if let Some(ref exe) = spicetify_exe {
        let _ = run_spicetify(exe, &["-q", "-n", "apply"]);
    }

    Ok(())
}

fn remove_lyricsync_spicetify_files(manifest: Option<&InstallManifest>, app_data: &Path) {
    let default_config_dir = default_spicetify_config_dir(app_data);

    // Delete `%APPDATA%\spicetify\CustomApps\lyricsync\` (and any validated custom recorded dir).
    let default_app_dir = default_config_dir.join("CustomApps").join(CUSTOM_APP_NAME);
    if default_app_dir.exists() {
        let _ = fs::remove_dir_all(&default_app_dir);
    }
    if let Some(recorded_dir) = manifest.and_then(|m| m.spicetify_app_dir.as_ref())
        && recorded_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(CUSTOM_APP_NAME))
        && recorded_dir.exists()
    {
        let _ = fs::remove_dir_all(recorded_dir);
    }

    // Delete `%APPDATA%\spicetify\Extensions\lyricsync-sidebar.js` (and any validated custom path).
    let default_ext_file = default_config_dir
        .join("Extensions")
        .join(SIDEBAR_EXTENSION_FILE);
    if default_ext_file.is_file() {
        let _ = fs::remove_file(&default_ext_file);
    }
    if let Some(recorded_ext) = manifest.and_then(|m| m.spicetify_extension_path.as_ref())
        && recorded_ext
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(SIDEBAR_EXTENSION_FILE))
        && recorded_ext.is_file()
    {
        let _ = fs::remove_file(recorded_ext);
    }
    // Also check sibling `Extensions/lyricsync-sidebar.js` next to a custom `CustomApps/lyricsync` dir.
    if let Some(sibling_ext) = manifest
        .and_then(|m| m.spicetify_app_dir.as_ref())
        .and_then(|d| d.parent())
        .and_then(|custom_apps| custom_apps.parent())
        .map(|cfg_dir| cfg_dir.join("Extensions").join(SIDEBAR_EXTENSION_FILE))
        && sibling_ext.is_file()
    {
        let _ = fs::remove_file(&sibling_ext);
    }
}

fn resolve_config_and_apps_dirs(exe: &Path, app_data: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let fallback_dir = default_spicetify_config_dir(app_data);
    let fallback_ini = fallback_dir.join("config-xpui.ini");
    let fallback_apps = fallback_dir.join("CustomApps");
    let fallback_exts = fallback_dir.join("Extensions");

    if let Ok(out) = run_spicetify(exe, &["-c"])
        && out.success
    {
        let trimmed = out.stdout.trim();
        if !trimmed.is_empty() {
            let ini_path = PathBuf::from(trimmed);
            if ini_path.is_absolute()
                && let Some(parent) = ini_path.parent()
            {
                return (
                    ini_path.clone(),
                    parent.join("CustomApps"),
                    parent.join("Extensions"),
                );
            }
        }
    }

    (fallback_ini, fallback_apps, fallback_exts)
}

// ============================================================================
// Silent Spicetify CLI v2.x Download & Pure-Rust ZIP Extraction
// ============================================================================

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

fn select_v2_windows_asset(releases: &[GitHubRelease]) -> Option<(&str, &str)> {
    for rel in releases {
        if rel.draft || rel.prerelease {
            continue;
        }
        let Ok(ver) = parse_spicetify_version(&rel.tag_name) else {
            continue;
        };
        if ver.major != 2 {
            continue;
        }
        if let Some(asset) = rel.assets.iter().find(|a| {
            let lower = a.name.to_ascii_lowercase();
            lower.ends_with("windows-amd64.zip") || lower.ends_with("windows-x64.zip")
        }) {
            return Some((rel.tag_name.as_str(), asset.browser_download_url.as_str()));
        }
    }
    None
}

fn install_spicetify_cli_v2(target_dir: &Path, staging_parent: &Path) -> Result<(), SetupError> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| SetupError::Internal {
            message: format!("failed to initialize async runtime for Spicetify download: {e}"),
        })?;

    let zip_bytes = rt.block_on(download_spicetify_v2_zip())?;

    fs::create_dir_all(staging_parent).map_err(|source| SetupError::Io {
        path: staging_parent.to_path_buf(),
        source,
    })?;
    let zip_path = staging_parent.join(format!("spicetify-cli.{}.download", std::process::id()));
    let staging_dir = target_dir.with_file_name(format!("spicetify.staging.{}", std::process::id()));

    fs::write(&zip_path, &zip_bytes).map_err(|source| SetupError::Io {
        path: zip_path.clone(),
        source,
    })?;

    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }

    let extract_res = extract_zip_to_dir(&zip_path, &staging_dir);
    let _ = fs::remove_file(&zip_path);
    extract_res?;

    if !staging_dir.join("spicetify.exe").is_file() {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(SetupError::SpicetifyInstallFailed {
            reason: "downloaded Spicetify archive did not contain spicetify.exe".to_owned(),
        });
    }

    if target_dir.exists() {
        let _ = fs::remove_dir_all(target_dir);
    }
    if let Some(parent) = target_dir.parent() {
        fs::create_dir_all(parent).map_err(|source| SetupError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }
    fs::rename(&staging_dir, target_dir).map_err(|source| {
        let _ = fs::remove_dir_all(&staging_dir);
        SetupError::Io {
            path: target_dir.to_path_buf(),
            source,
        }
    })?;

    Ok(())
}

async fn download_spicetify_v2_zip() -> Result<Vec<u8>, SetupError> {
    let client = reqwest::Client::builder()
        .user_agent(DEFAULT_USER_AGENT)
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(120))
        .build()
        .map_err(|e| SetupError::SpicetifyInstallFailed {
            reason: format!("HTTP client error: {e}"),
        })?;

    // Try `/releases/latest` first; if latest moved to v3+, scan recent releases for latest v2.x.
    let mut download_url: Option<String> = None;

    if let Ok(resp) = client
        .get(SPICETIFY_LATEST_RELEASE_URL)
        .header(USER_AGENT, DEFAULT_USER_AGENT)
        .send()
        .await
        && resp.status().is_success()
        && let Ok(rel) = resp.json::<GitHubRelease>().await
        && let Some((_tag, url)) = select_v2_windows_asset(&[rel])
    {
        download_url = Some(url.to_owned());
    }

    if download_url.is_none() {
        let resp = client
            .get(SPICETIFY_RELEASES_LIST_URL)
            .header(USER_AGENT, DEFAULT_USER_AGENT)
            .send()
            .await
            .map_err(|e| SetupError::SpicetifyInstallFailed {
                reason: format!("failed to query Spicetify releases: {e}"),
            })?;
        if !resp.status().is_success() {
            return Err(SetupError::SpicetifyInstallFailed {
                reason: format!("GitHub API returned HTTP {}", resp.status()),
            });
        }
        let releases: Vec<GitHubRelease> =
            resp.json()
                .await
                .map_err(|e| SetupError::SpicetifyInstallFailed {
                    reason: format!("failed to parse Spicetify releases JSON: {e}"),
                })?;
        if let Some((_tag, url)) = select_v2_windows_asset(&releases) {
            download_url = Some(url.to_owned());
        }
    }

    let url = download_url.ok_or_else(|| SetupError::SpicetifyInstallFailed {
        reason: "no compatible Spicetify v2.x windows-amd64.zip release found".to_owned(),
    })?;

    let zip_resp = client
        .get(&url)
        .header(USER_AGENT, DEFAULT_USER_AGENT)
        .send()
        .await
        .map_err(|e| SetupError::SpicetifyInstallFailed {
            reason: format!("failed to download Spicetify CLI archive: {e}"),
        })?;
    if !zip_resp.status().is_success() {
        return Err(SetupError::SpicetifyInstallFailed {
            reason: format!("downloading Spicetify archive failed with HTTP {}", zip_resp.status()),
        });
    }

    let bytes = zip_resp
        .bytes()
        .await
        .map_err(|e| SetupError::SpicetifyInstallFailed {
            reason: format!("failed reading Spicetify archive body: {e}"),
        })?;

    Ok(bytes.to_vec())
}

/// Pure-Rust ZIP archive extractor (Stored method 0 & Deflate method 8) with strict zip-slip
/// path traversal protection and optional single-root-folder stripping.
pub fn extract_zip_to_dir(zip_path: &Path, dest_dir: &Path) -> Result<(), SetupError> {
    let data = fs::read(zip_path).map_err(|source| SetupError::Io {
        path: zip_path.to_path_buf(),
        source,
    })?;
    extract_zip_bytes(&data, dest_dir)
}

/// Extracts ZIP bytes into `dest_dir` with strict path traversal protection.
pub fn extract_zip_bytes(data: &[u8], dest_dir: &Path) -> Result<(), SetupError> {
    const EOCD_SIG: u32 = 0x0605_4b50;
    const CDH_SIG: u32 = 0x0201_4b50;
    const LFH_SIG: u32 = 0x0403_4b50;

    if data.len() < 22 {
        return Err(SetupError::SpicetifyInstallFailed {
            reason: "ZIP archive is truncated".to_owned(),
        });
    }

    let min_eocd = data.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (min_eocd..=data.len() - 22).rev() {
        if read_u32_le(data, pos) == Some(EOCD_SIG) {
            eocd_pos = Some(pos);
            break;
        }
    }
    let eocd = eocd_pos.ok_or_else(|| SetupError::SpicetifyInstallFailed {
        reason: "ZIP end-of-central-directory signature missing".to_owned(),
    })?;

    let entry_count = read_u16_le(data, eocd + 10).unwrap_or(0) as usize;
    let cd_offset = read_u32_le(data, eocd + 16).unwrap_or(0) as usize;

    struct ZipEntry {
        rel_path: PathBuf,
        is_dir: bool,
        method: u16,
        comp_size: usize,
        lfh_offset: usize,
    }

    let mut entries = Vec::with_capacity(entry_count);
    let mut cursor = cd_offset;

    for _ in 0..entry_count {
        if read_u32_le(data, cursor) != Some(CDH_SIG) {
            return Err(SetupError::SpicetifyInstallFailed {
                reason: "corrupt ZIP central directory header".to_owned(),
            });
        }
        let method = read_u16_le(data, cursor + 10).unwrap_or(u16::MAX);
        let comp_size = read_u32_le(data, cursor + 20).unwrap_or(0) as usize;
        let name_len = read_u16_le(data, cursor + 28).unwrap_or(0) as usize;
        let extra_len = read_u16_le(data, cursor + 30).unwrap_or(0) as usize;
        let comment_len = read_u16_le(data, cursor + 32).unwrap_or(0) as usize;
        let lfh_offset = read_u32_le(data, cursor + 42).unwrap_or(0) as usize;

        let name_start = cursor + 46;
        let name_end = name_start.saturating_add(name_len);
        if name_end > data.len() {
            return Err(SetupError::SpicetifyInstallFailed {
                reason: "ZIP entry filename exceeds archive bounds".to_owned(),
            });
        }
        let raw_name = std::str::from_utf8(&data[name_start..name_end]).map_err(|_| {
            SetupError::SpicetifyInstallFailed {
                reason: "ZIP entry filename is not valid UTF-8".to_owned(),
            }
        })?;
        let is_dir = raw_name.ends_with('/') || raw_name.ends_with('\\');
        let rel_path = sanitize_zip_entry_path(raw_name)?;

        entries.push(ZipEntry {
            rel_path,
            is_dir,
            method,
            comp_size,
            lfh_offset,
        });

        cursor = name_end
            .saturating_add(extra_len)
            .saturating_add(comment_len);
    }

    // Strip a shared top-level wrapper folder if every file sits under one root directory.
    let strip_prefix: Option<PathBuf> = {
        let mut first_roots = entries.iter().filter_map(|e| {
            e.rel_path
                .components()
                .next()
                .map(|c| PathBuf::from(c.as_os_str()))
        });
        if let Some(first) = first_roots.next() {
            let all_share = entries.iter().all(|e| {
                e.rel_path
                    .components()
                    .next()
                    .is_some_and(|c| c.as_os_str() == first.as_os_str())
            });
            let any_nested = entries.iter().any(|e| e.rel_path.components().count() > 1);
            if all_share && any_nested {
                Some(first)
            } else {
                None
            }
        } else {
            None
        }
    };

    fs::create_dir_all(dest_dir).map_err(|source| SetupError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;

    for entry in entries {
        let rel = if let Some(ref prefix) = strip_prefix {
            match entry.rel_path.strip_prefix(prefix) {
                Ok(stripped) if !stripped.as_os_str().is_empty() => stripped.to_path_buf(),
                _ => continue,
            }
        } else {
            entry.rel_path
        };

        let out_path = dest_dir.join(&rel);
        if entry.is_dir {
            fs::create_dir_all(&out_path).map_err(|source| SetupError::Io {
                path: out_path,
                source,
            })?;
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|source| SetupError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        if read_u32_le(data, entry.lfh_offset) != Some(LFH_SIG) {
            return Err(SetupError::SpicetifyInstallFailed {
                reason: "corrupt ZIP local file header".to_owned(),
            });
        }
        let lfh_name_len = read_u16_le(data, entry.lfh_offset + 26).unwrap_or(0) as usize;
        let lfh_extra_len = read_u16_le(data, entry.lfh_offset + 28).unwrap_or(0) as usize;
        let payload_start = entry.lfh_offset + 30 + lfh_name_len + lfh_extra_len;
        let payload_end = payload_start.saturating_add(entry.comp_size);
        if payload_end > data.len() {
            return Err(SetupError::SpicetifyInstallFailed {
                reason: "ZIP payload exceeds archive bounds".to_owned(),
            });
        }
        let compressed = &data[payload_start..payload_end];

        let mut out_file = File::create(&out_path).map_err(|source| SetupError::Io {
            path: out_path.clone(),
            source,
        })?;

        match entry.method {
            0 => {
                out_file
                    .write_all(compressed)
                    .map_err(|source| SetupError::Io {
                        path: out_path.clone(),
                        source,
                    })?;
            }
            8 => {
                let mut decoder = DeflateDecoder::new(compressed);
                io::copy(&mut decoder, &mut out_file).map_err(|source| SetupError::Io {
                    path: out_path.clone(),
                    source,
                })?;
            }
            other => {
                return Err(SetupError::SpicetifyInstallFailed {
                    reason: format!("unsupported ZIP compression method {other}"),
                });
            }
        }
    }

    Ok(())
}

fn sanitize_zip_entry_path(raw: &str) -> Result<PathBuf, SetupError> {
    let normalized = raw.replace('\\', "/");
    let mut clean = PathBuf::new();
    for comp in Path::new(&normalized).components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SetupError::SpicetifyInstallFailed {
                    reason: format!("ZIP entry escapes extraction directory: {raw:?}"),
                });
            }
        }
    }
    Ok(clean)
}

fn read_u16_le(data: &[u8], offset: usize) -> Option<u16> {
    let slice = data.get(offset..offset + 2)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let slice = data.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}
