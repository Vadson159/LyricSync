//! Clean payload discovery, atomic file deployment into `%LOCALAPPDATA%\LyricSync\`, Spicetify
//! Custom App deployment (with isolated `token.js`), and Defender-safe / reinstall-safe directory
//! removal (`%LOCALAPPDATA%\LyricSync.del.<uuid>`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use lyricsync_core::RuntimePaths;

use crate::SetupError;
use crate::manifest::{
    generate_uuid_v4, read_existing_auth_key, render_sidebar_extension_js, render_token_js,
    write_file_atomic,
};
use crate::spicetify::SIDEBAR_EXTENSION_FILE;

/// Embedded fallback Spicetify Custom App & sidebar extension assets so standalone setup
/// invocations still deploy the exact pure-JS frontend when no external `spicetify-app/` directory
/// sits beside the setup binary.
const EMBEDDED_MANIFEST_JSON: &[u8] = include_bytes!("../../../spicetify-app/manifest.json");
const EMBEDDED_INDEX_JS: &[u8] = include_bytes!("../../../spicetify-app/index.js");
const EMBEDDED_STYLE_CSS: &[u8] = include_bytes!("../../../spicetify-app/style.css");
const EMBEDDED_SIDEBAR_CARD_JS: &[u8] = include_bytes!("../../../spicetify-app/sidebar-card.js");

/// Discovered source artifacts ready to deploy into `%LOCALAPPDATA%\LyricSync\bin\`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcePayload {
    pub agent_exe: PathBuf,
    pub worker_exe: PathBuf,
    pub onnxruntime_dll: PathBuf,
    /// Unpacked `--onedir` `yt-dlp` directory containing `yt-dlp.exe`.
    pub yt_dlp_dir: PathBuf,
    pub qjs_exe: PathBuf,
    /// Optional on-disk `spicetify-app/` source directory (`None` falls back to embedded assets).
    pub spicetify_app_dir: Option<PathBuf>,
}

/// Deployed paths under `%LOCALAPPDATA%\LyricSync\bin\`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeployedBinaries {
    pub agent_exe: PathBuf,
    pub worker_exe: PathBuf,
    pub setup_exe: PathBuf,
    pub onnxruntime_dll: PathBuf,
    pub yt_dlp_dir: PathBuf,
    pub qjs_exe: PathBuf,
}

/// Discovered source artifacts for an in-place `--update` (binaries + UI files only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatePayload {
    pub agent_exe: PathBuf,
    pub worker_exe: PathBuf,
    pub setup_exe: PathBuf,
    pub onnxruntime_dll: Option<PathBuf>,
    pub spicetify_app_dir: PathBuf,
}

/// Files updated during an in-place `--update` operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdatedFilesSummary {
    pub agent_exe: PathBuf,
    pub worker_exe: PathBuf,
    pub setup_exe: PathBuf,
    pub onnxruntime_dll: Option<PathBuf>,
    pub spicetify_app_dir: PathBuf,
    pub spicetify_extension_path: PathBuf,
}

/// Result of Defender-safe & reinstall-safe removal of `%LOCALAPPDATA%\LyricSync\`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemovalOutcome {
    /// Directory was deleted cleanly with zero bytes left behind.
    RemovedImmediately,
    /// One or more files were momentarily locked (e.g., Defender or running uninstaller);
    /// directory was moved to `%LOCALAPPDATA%\LyricSync.del.<uuid>` so `%LOCALAPPDATA%\LyricSync\`
    /// is immediately free for clean reinstallation.
    RenamedForRunOnce { tombstone_dir: PathBuf, uuid: String },
}

/// Discovers required binaries and runtime helpers from `source_dir` (supporting both the packaged
/// release layout `<source>/bin/...` and flat/in-place repair layouts).
pub fn discover_source_payload(
    source_dir: &Path,
    existing_bin_dir: &Path,
) -> Result<SourcePayload, SetupError> {
    let find_file = |name: &str| -> Option<PathBuf> {
        let candidates = [
            source_dir.join("bin").join(name),
            source_dir.join(name),
            existing_bin_dir.join(name),
        ];
        candidates.into_iter().find(|p| p.is_file())
    };

    let find_yt_dlp_dir = || -> Option<PathBuf> {
        let candidates = [
            source_dir.join("bin").join("yt-dlp"),
            source_dir.join("yt-dlp"),
            existing_bin_dir.join("yt-dlp"),
        ];
        candidates
            .into_iter()
            .find(|dir| dir.is_dir() && dir.join("yt-dlp.exe").is_file())
    };

    let find_spicetify_app = || -> Option<PathBuf> {
        let mut candidates = vec![source_dir.join("spicetify-app")];
        if let Some(parent) = source_dir.parent() {
            candidates.push(parent.join("spicetify-app"));
            if let Some(grandparent) = parent.parent() {
                candidates.push(grandparent.join("spicetify-app"));
            }
        }
        candidates
            .into_iter()
            .find(|dir| dir.join("manifest.json").is_file() && dir.join("index.js").is_file())
    };

    let mut missing = Vec::new();
    let agent_exe = find_file("lyricsync-agent.exe");
    if agent_exe.is_none() {
        missing.push("bin/lyricsync-agent.exe".to_owned());
    }
    let worker_exe = find_file("lyricsync-worker.exe");
    if worker_exe.is_none() {
        missing.push("bin/lyricsync-worker.exe".to_owned());
    }
    let onnxruntime_dll = find_file("onnxruntime.dll");
    if onnxruntime_dll.is_none() {
        missing.push("bin/onnxruntime.dll".to_owned());
    }
    let yt_dlp_dir = find_yt_dlp_dir();
    if yt_dlp_dir.is_none() {
        missing.push("bin/yt-dlp/yt-dlp.exe (--onedir)".to_owned());
    }
    let qjs_exe = find_file("qjs.exe");
    if qjs_exe.is_none() {
        missing.push("bin/qjs.exe".to_owned());
    }

    if !missing.is_empty() {
        return Err(SetupError::MissingPayload {
            missing,
            searched_dir: source_dir.to_path_buf(),
        });
    }

    Ok(SourcePayload {
        agent_exe: agent_exe.expect("checked above"),
        worker_exe: worker_exe.expect("checked above"),
        onnxruntime_dll: onnxruntime_dll.expect("checked above"),
        yt_dlp_dir: yt_dlp_dir.expect("checked above"),
        qjs_exe: qjs_exe.expect("checked above"),
        spicetify_app_dir: find_spicetify_app(),
    })
}

/// Deploys all binaries, `onnxruntime.dll`, unpacked `--onedir` `yt-dlp/`, `qjs.exe`, and
/// `lyricsync-setup.exe` (for uninstall) cleanly into `%LOCALAPPDATA%\LyricSync\bin\`.
pub fn deploy_binaries(
    paths: &RuntimePaths,
    payload: &SourcePayload,
    self_exe: &Path,
) -> Result<DeployedBinaries, SetupError> {
    paths.ensure_dirs().map_err(|e| SetupError::Internal {
        message: e.to_string(),
    })?;

    let bin_dir = paths.bin_dir();
    let dst_agent = bin_dir.join("lyricsync-agent.exe");
    let dst_worker = bin_dir.join("lyricsync-worker.exe");
    let dst_setup = bin_dir.join("lyricsync-setup.exe");
    let dst_ort = bin_dir.join("onnxruntime.dll");
    let dst_qjs = bin_dir.join("qjs.exe");
    let dst_yt_dlp = bin_dir.join("yt-dlp");

    copy_file_if_different(&payload.agent_exe, &dst_agent)?;
    copy_file_if_different(&payload.worker_exe, &dst_worker)?;
    copy_file_if_different(self_exe, &dst_setup)?;
    copy_file_if_different(&payload.onnxruntime_dll, &dst_ort)?;
    copy_file_if_different(&payload.qjs_exe, &dst_qjs)?;
    deploy_directory_atomic(&payload.yt_dlp_dir, &dst_yt_dlp)?;

    Ok(DeployedBinaries {
        agent_exe: dst_agent,
        worker_exe: dst_worker,
        setup_exe: dst_setup,
        onnxruntime_dll: dst_ort,
        yt_dlp_dir: dst_yt_dlp,
        qjs_exe: dst_qjs,
    })
}

/// Discovers updated binaries and `spicetify-app/` inside an extracted `--update --source <dir>`
/// payload (supporting both flat release layout and `bin/` layout).
pub fn discover_update_payload(
    source_dir: &Path,
    self_exe: &Path,
) -> Result<UpdatePayload, SetupError> {
    let find_file = |name: &str| -> Option<PathBuf> {
        let candidates = [source_dir.join(name), source_dir.join("bin").join(name)];
        candidates.into_iter().find(|p| p.is_file())
    };

    let mut missing = Vec::new();
    let agent_exe = find_file("lyricsync-agent.exe");
    if agent_exe.is_none() {
        missing.push("lyricsync-agent.exe".to_owned());
    }
    let worker_exe = find_file("lyricsync-worker.exe");
    if worker_exe.is_none() {
        missing.push("lyricsync-worker.exe".to_owned());
    }
    let setup_exe = find_file("lyricsync-setup.exe").or_else(|| {
        if self_exe.is_file() {
            Some(self_exe.to_path_buf())
        } else {
            None
        }
    });
    if setup_exe.is_none() {
        missing.push("lyricsync-setup.exe".to_owned());
    }

    let spicetify_app_dir = source_dir.join("spicetify-app");
    let has_ui = spicetify_app_dir.is_dir()
        && spicetify_app_dir.join("manifest.json").is_file()
        && spicetify_app_dir.join("index.js").is_file()
        && spicetify_app_dir.join("style.css").is_file()
        && spicetify_app_dir.join("sidebar-card.js").is_file();
    if !has_ui {
        missing.push("spicetify-app/ (manifest.json, index.js, style.css, sidebar-card.js)".to_owned());
    }

    if !missing.is_empty() {
        return Err(SetupError::MissingPayload {
            missing,
            searched_dir: source_dir.to_path_buf(),
        });
    }

    Ok(UpdatePayload {
        agent_exe: agent_exe.expect("checked above"),
        worker_exe: worker_exe.expect("checked above"),
        setup_exe: setup_exe.expect("checked above"),
        onnxruntime_dll: find_file("onnxruntime.dll"),
        spicetify_app_dir,
    })
}

/// Replaces ONLY LyricSync binaries and Spicetify UI files during `--update`:
/// - Atomically updates `bin/lyricsync-agent.exe`, `bin/lyricsync-worker.exe`,
///   `bin/lyricsync-setup.exe`, and `bin/onnxruntime.dll` (if present in payload) with ZERO `.old`
///   leftover files.
/// - Updates `%APPDATA%\spicetify\CustomApps\lyricsync\` from `<source>/spicetify-app/` and
///   `%APPDATA%\spicetify\Extensions\lyricsync-sidebar.js` from `<source>/spicetify-app/sidebar-card.js`,
///   regenerating isolated `token.js` from the EXISTING `%LOCALAPPDATA%\LyricSync\auth.key`.
/// - NEVER touches `auth.key`, `cache\models\`, `cache\dicts\`, `cache\cache.sqlite`, or any
///   unrelated user Spicetify themes/extensions.
pub fn apply_update_files(
    paths: &RuntimePaths,
    payload: &UpdatePayload,
    spicetify_app_dir: &Path,
    spicetify_extensions_root: &Path,
) -> Result<UpdatedFilesSummary, SetupError> {
    // Strictly READ-ONLY load of existing `auth.key` — never overwrites or regenerates it.
    let existing_token = read_existing_auth_key(&paths.auth_key_path())?;

    let bin_dir = paths.bin_dir();
    fs::create_dir_all(&bin_dir).map_err(|source| SetupError::Io {
        path: bin_dir.clone(),
        source,
    })?;

    let dst_agent = bin_dir.join("lyricsync-agent.exe");
    let dst_worker = bin_dir.join("lyricsync-worker.exe");
    let dst_setup = bin_dir.join("lyricsync-setup.exe");

    copy_file_if_different(&payload.agent_exe, &dst_agent)?;
    copy_file_if_different(&payload.worker_exe, &dst_worker)?;
    copy_file_if_different(&payload.setup_exe, &dst_setup)?;

    let dst_ort = if let Some(ref src_ort) = payload.onnxruntime_dll {
        let target = bin_dir.join("onnxruntime.dll");
        copy_file_if_different(src_ort, &target)?;
        Some(target)
    } else {
        None
    };

    deploy_spicetify_app(
        Some(&payload.spicetify_app_dir),
        spicetify_app_dir,
        &existing_token,
    )?;

    let deployed_ext = deploy_spicetify_sidebar_extension(
        Some(&payload.spicetify_app_dir),
        spicetify_extensions_root,
        &existing_token,
    )?;

    Ok(UpdatedFilesSummary {
        agent_exe: dst_agent,
        worker_exe: dst_worker,
        setup_exe: dst_setup,
        onnxruntime_dll: dst_ort,
        spicetify_app_dir: spicetify_app_dir.to_path_buf(),
        spicetify_extension_path: deployed_ext,
    })
}

/// Copies `spicetify-app/` into `%APPDATA%\spicetify\CustomApps\lyricsync\` (excluding
/// `token.js` and the companion `sidebar-card.js` extension) and writes the isolated `token.js`
/// module from `auth.key`.
pub fn deploy_spicetify_app(
    source_app_dir: Option<&Path>,
    dest_app_dir: &Path,
    auth_token: &str,
) -> Result<(), SetupError> {
    fs::create_dir_all(dest_app_dir).map_err(|source| SetupError::Io {
        path: dest_app_dir.to_path_buf(),
        source,
    })?;

    if let Some(src_dir) = source_app_dir {
        copy_dir_recursive_excluding(src_dir, dest_app_dir, &["token.js", "sidebar-card.js"])?;
    } else {
        write_file_atomic(&dest_app_dir.join("manifest.json"), EMBEDDED_MANIFEST_JSON)?;
        write_file_atomic(&dest_app_dir.join("index.js"), EMBEDDED_INDEX_JS)?;
        write_file_atomic(&dest_app_dir.join("style.css"), EMBEDDED_STYLE_CSS)?;
    }

    // Ensure no stray `sidebar-card.js` lingers inside the Custom App directory.
    let stray_sidebar = dest_app_dir.join("sidebar-card.js");
    if stray_sidebar.exists() {
        let _ = fs::remove_file(&stray_sidebar);
    }

    let token_js = render_token_js(auth_token)?;
    write_file_atomic(&dest_app_dir.join("token.js"), token_js.as_bytes())?;
    Ok(())
}

/// Deploys the companion right-sidebar compact lyrics card extension to
/// `%APPDATA%\spicetify\Extensions\lyricsync-sidebar.js` with the validated `auth.key` injected
/// strictly inside its IIFE closure (never on `window`, `globalThis`, or DOM storage).
pub fn deploy_spicetify_sidebar_extension(
    source_app_dir: Option<&Path>,
    extensions_root: &Path,
    auth_token: &str,
) -> Result<PathBuf, SetupError> {
    fs::create_dir_all(extensions_root).map_err(|source| SetupError::Io {
        path: extensions_root.to_path_buf(),
        source,
    })?;

    let template = if let Some(src_dir) = source_app_dir {
        let candidate = src_dir.join("sidebar-card.js");
        if candidate.is_file() {
            fs::read_to_string(&candidate).map_err(|source| SetupError::Io {
                path: candidate,
                source,
            })?
        } else {
            String::from_utf8(EMBEDDED_SIDEBAR_CARD_JS.to_vec()).map_err(|e| {
                SetupError::Internal {
                    message: format!("embedded sidebar-card.js is not valid UTF-8: {e}"),
                }
            })?
        }
    } else {
        String::from_utf8(EMBEDDED_SIDEBAR_CARD_JS.to_vec()).map_err(|e| SetupError::Internal {
            message: format!("embedded sidebar-card.js is not valid UTF-8: {e}"),
        })?
    };

    let rendered = render_sidebar_extension_js(&template, auth_token)?;
    let dest_path = extensions_root.join(SIDEBAR_EXTENSION_FILE);
    write_file_atomic(&dest_path, rendered.as_bytes())?;
    Ok(dest_path)
}

/// Removes `%LOCALAPPDATA%\LyricSync\` cleanly without UAC, without `MoveFileExW`, and without
/// spawning a flashing `cmd.exe` self-delete loop.
///
/// 1. Moves the current working directory out of `install_root` so our own process never locks it.
/// 2. Best-effort removes all unlocked files/subdirectories inside `install_root` immediately.
/// 3. Attempts `remove_dir_all(install_root)`.
/// 4. If any file remains locked (e.g., Windows Defender or the running `lyricsync-setup.exe`),
///    atomically renames `install_root` to `<local_app_data>\LyricSync.del.<uuid>` (or relocates
///    remaining locked files into that tombstone directory and removes `install_root`) so
///    immediate reinstallation into `%LOCALAPPDATA%\LyricSync\` is 100% safe.
pub fn remove_install_dir_safely(
    install_root: &Path,
    local_app_data: &Path,
) -> Result<RemovalOutcome, SetupError> {
    if !install_root.exists() {
        return Ok(RemovalOutcome::RemovedImmediately);
    }

    // Ensure our own CWD does not hold an open directory handle inside `install_root`.
    if let Ok(cwd) = std::env::current_dir()
        && is_same_or_child_path(&cwd, install_root)
    {
        let _ = std::env::set_current_dir(local_app_data);
    }

    // Best-effort purge all unlocked files immediately so zero user data/cache remains.
    best_effort_purge_contents(install_root);

    if fs::remove_dir_all(install_root).is_ok() || !install_root.exists() {
        return Ok(RemovalOutcome::RemovedImmediately);
    }

    // Momentarily locked (e.g., running uninstaller exe or Defender AV scan):
    // atomically rename to `%LOCALAPPDATA%\LyricSync.del.<uuid>`.
    let uuid = generate_uuid_v4()?;
    let tombstone_dir = local_app_data.join(format!("LyricSync.del.{uuid}"));

    if fs::rename(install_root, &tombstone_dir).is_ok() && !install_root.exists() {
        return Ok(RemovalOutcome::RenamedForRunOnce {
            tombstone_dir,
            uuid,
        });
    }

    // Fallback when an ancestor directory rename is refused by an open handle: move individual
    // remaining locked files across to `tombstone_dir` on the same volume, then remove the empty
    // `install_root`.
    fs::create_dir_all(&tombstone_dir).map_err(|source| SetupError::Io {
        path: tombstone_dir.clone(),
        source,
    })?;
    let mut counter: usize = 0;
    relocate_locked_files(install_root, &tombstone_dir, &mut counter);

    if let Err(source) = fs::remove_dir_all(install_root)
        && install_root.exists()
    {
        return Err(SetupError::Io {
            path: install_root.to_path_buf(),
            source,
        });
    }

    Ok(RemovalOutcome::RenamedForRunOnce {
        tombstone_dir,
        uuid,
    })
}

/// Opportunistically removes stale `%LOCALAPPDATA%\LyricSync.del.*` directories from earlier
/// uninstalls (called on install so zero tombstones accumulate).
pub fn sweep_stale_tombstones(local_app_data: &Path) -> usize {
    let mut removed = 0;
    let Ok(entries) = fs::read_dir(local_app_data) else {
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with("LyricSync.del.") {
            let path = entry.path();
            if path.is_dir() && fs::remove_dir_all(&path).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

/// Computes total recursive disk usage of `dir` in KiB (for Windows "Installed Apps" `EstimatedSize`).
#[must_use]
pub fn dir_size_kb(dir: &Path) -> u32 {
    let bytes = dir_size_bytes(dir);
    let kb = bytes.div_ceil(1024);
    u32::try_from(kb).unwrap_or(u32::MAX)
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            total = total.saturating_add(dir_size_bytes(&entry.path()));
        } else if let Ok(meta) = entry.metadata() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn copy_file_if_different(src: &Path, dst: &Path) -> Result<(), SetupError> {
    if paths_refer_to_same_file(src, dst) {
        return Ok(());
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|source| SetupError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    // Stage to a sibling `.staging` file and replace cleanly.
    let tmp_name = format!(
        ".{}.{}.staging",
        dst.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("payload"),
        std::process::id()
    );
    let tmp_path = dst.with_file_name(tmp_name);
    fs::copy(src, &tmp_path).map_err(|source| SetupError::Io {
        path: src.to_path_buf(),
        source,
    })?;

    if let Err(rename_err) = fs::rename(&tmp_path, dst) {
        if dst.exists() {
            let _ = fs::remove_file(dst);
            if let Err(retry_err) = fs::rename(&tmp_path, dst) {
                let _ = fs::remove_file(&tmp_path);
                return Err(SetupError::Io {
                    path: dst.to_path_buf(),
                    source: retry_err,
                });
            }
        } else {
            let _ = fs::remove_file(&tmp_path);
            return Err(SetupError::Io {
                path: dst.to_path_buf(),
                source: rename_err,
            });
        }
    }
    Ok(())
}

fn deploy_directory_atomic(src_dir: &Path, dst_dir: &Path) -> Result<(), SetupError> {
    if paths_refer_to_same_file(src_dir, dst_dir) {
        return Ok(());
    }

    let staging = dst_dir.with_file_name(format!(
        "{}.staging.{}",
        dst_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("dir"),
        std::process::id()
    ));
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }

    copy_dir_recursive_excluding(src_dir, &staging, &[])?;

    if dst_dir.exists() {
        let backup = dst_dir.with_file_name(format!(
            "{}.prev.{}",
            dst_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("dir"),
            std::process::id()
        ));
        if backup.exists() {
            let _ = fs::remove_dir_all(&backup);
        }
        fs::rename(dst_dir, &backup).map_err(|source| SetupError::Io {
            path: dst_dir.to_path_buf(),
            source,
        })?;
        if let Err(source) = fs::rename(&staging, dst_dir) {
            let _ = fs::rename(&backup, dst_dir);
            let _ = fs::remove_dir_all(&staging);
            return Err(SetupError::Io {
                path: dst_dir.to_path_buf(),
                source,
            });
        }
        let _ = fs::remove_dir_all(&backup);
    } else {
        fs::rename(&staging, dst_dir).map_err(|source| {
            let _ = fs::remove_dir_all(&staging);
            SetupError::Io {
                path: dst_dir.to_path_buf(),
                source,
            }
        })?;
    }

    Ok(())
}

fn copy_dir_recursive_excluding(
    src_dir: &Path,
    dst_dir: &Path,
    exclude_top_files: &[&str],
) -> Result<(), SetupError> {
    fs::create_dir_all(dst_dir).map_err(|source| SetupError::Io {
        path: dst_dir.to_path_buf(),
        source,
    })?;

    let entries = fs::read_dir(src_dir).map_err(|source| SetupError::Io {
        path: src_dir.to_path_buf(),
        source,
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|source| SetupError::Io {
            path: src_dir.to_path_buf(),
            source,
        })?;
        let ft = entry.file_type().map_err(|source| SetupError::Io {
            path: entry.path(),
            source,
        })?;
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if exclude_top_files
            .iter()
            .any(|ex| name_str.eq_ignore_ascii_case(ex))
        {
            continue;
        }
        let src_path = entry.path();
        let dst_path = dst_dir.join(&name);
        if ft.is_dir() {
            copy_dir_recursive_excluding(&src_path, &dst_path, &[])?;
        } else if ft.is_file() {
            fs::copy(&src_path, &dst_path).map_err(|source| SetupError::Io {
                path: src_path,
                source,
            })?;
        }
    }

    Ok(())
}

fn best_effort_purge_contents(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() && !ft.is_symlink() {
            best_effort_purge_contents(&path);
            let _ = fs::remove_dir(&path);
        } else {
            clear_readonly_if_needed(&path);
            let _ = fs::remove_file(&path);
        }
    }
}

fn relocate_locked_files(dir: &Path, tombstone_dir: &Path, counter: &mut usize) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() && !ft.is_symlink() {
            relocate_locked_files(&path, tombstone_dir, counter);
            let _ = fs::remove_dir(&path);
        } else {
            clear_readonly_if_needed(&path);
            if fs::remove_file(&path).is_err() {
                *counter += 1;
                let base_name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("locked.bin");
                let moved = tombstone_dir.join(format!("{counter}_{base_name}"));
                let _ = fs::rename(&path, &moved);
            }
        }
    }
}

#[cfg(windows)]
fn clear_readonly_if_needed(path: &Path) {
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY, GetFileAttributesW,
        INVALID_FILE_ATTRIBUTES, SetFileAttributesW,
    };
    use crate::ui::to_wide_null;

    let wide = to_wide_null(&path.to_string_lossy());
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    if attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_READONLY) != 0 {
        let cleared = attrs & !FILE_ATTRIBUTE_READONLY;
        let next = if cleared == 0 {
            FILE_ATTRIBUTE_NORMAL
        } else {
            cleared
        };
        unsafe {
            SetFileAttributesW(wide.as_ptr(), next);
        }
    }
}

#[cfg(not(windows))]
fn clear_readonly_if_needed(_path: &Path) {}

fn paths_refer_to_same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn is_same_or_child_path(candidate: &Path, root: &Path) -> bool {
    let cand = fs::canonicalize(candidate).unwrap_or_else(|_| candidate.to_path_buf());
    let base = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let c_norm = cand
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let b_norm = base
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    c_norm == b_norm || c_norm.starts_with(&format!("{b_norm}\\"))
}

/// Launches `%LOCALAPPDATA%\LyricSync\bin\lyricsync-agent.exe` detached with zero console window.
pub fn launch_agent_detached(agent_exe: &Path) -> Result<(), SetupError> {
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(agent_exe);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Some(parent) = agent_exe.parent() {
        cmd.current_dir(parent);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    cmd.spawn().map_err(|source| SetupError::Io {
        path: agent_exe.to_path_buf(),
        source: io::Error::new(
            source.kind(),
            format!("failed to launch lyricsync-agent.exe: {source}"),
        ),
    })?;

    Ok(())
}
