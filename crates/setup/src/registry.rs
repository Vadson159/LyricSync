//! Strictly per-user (`HKCU` only — ZERO `HKLM`, ZERO UAC) Windows Registry operations:
//! - `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\LyricSync`
//! - `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\LyricSync`
//! - `HKCU\Software\Microsoft\Windows\CurrentVersion\RunOnce\LyricSyncCleanup_<id>`
//! - `HKCU\Environment\Path` updates + `WM_SETTINGCHANGE` broadcast

use std::path::{Path, PathBuf};

use crate::SetupError;

/// Per-user auto-start registry subkey under `HKEY_CURRENT_USER`.
pub const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Per-user one-shot cleanup registry subkey under `HKEY_CURRENT_USER`.
pub const RUN_ONCE_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\RunOnce";
/// Per-user Windows "Installed Apps" registry subkey under `HKEY_CURRENT_USER`.
pub const UNINSTALL_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\LyricSync";
/// Per-user environment variables registry subkey under `HKEY_CURRENT_USER`.
pub const ENVIRONMENT_SUBKEY: &str = "Environment";

/// Value name stored under `HKCU\...\Run`.
pub const RUN_VALUE_NAME: &str = "LyricSync";
/// Value prefix used for one-shot `.del.<uuid>` cleanup under `HKCU\...\RunOnce`.
pub const RUN_ONCE_VALUE_PREFIX: &str = "LyricSyncCleanup_";

/// Metadata registered under `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\LyricSync`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallRegistration {
    pub display_name: String,
    pub display_version: String,
    pub publisher: String,
    pub install_location: PathBuf,
    pub display_icon: String,
    pub uninstall_string: String,
    pub quiet_uninstall_string: String,
    pub estimated_size_kb: u32,
}

impl UninstallRegistration {
    /// Constructs the standard Windows "Installed Apps" registration for `%LOCALAPPDATA%\LyricSync\`.
    #[must_use]
    pub fn for_install(
        install_root: &Path,
        setup_exe: &Path,
        agent_exe: &Path,
        version: &str,
        estimated_size_kb: u32,
    ) -> Self {
        Self {
            display_name: "LyricSync".to_owned(),
            display_version: version.to_owned(),
            publisher: "LyricSync Contributors".to_owned(),
            install_location: install_root.to_path_buf(),
            display_icon: format!("{},0", agent_exe.display()),
            uninstall_string: format!("\"{}\" --uninstall", setup_exe.display()),
            quiet_uninstall_string: format!("\"{}\" --uninstall --silent", setup_exe.display()),
            estimated_size_kb,
        }
    }
}

/// Normalizes a single Windows `PATH` segment for case-insensitive equality checks.
#[must_use]
pub fn normalize_path_segment(segment: &str) -> String {
    let mut s = segment.trim().trim_matches('"').trim().replace('/', "\\");
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s.to_ascii_lowercase()
}

/// Adds `dir` to a semicolon-separated Windows `PATH` string if not already present.
///
/// Returns `(updated_path, changed)`. Preserves all existing segments and ordering.
#[must_use]
pub fn add_path_entry(existing: &str, dir: &str) -> (String, bool) {
    let target_norm = normalize_path_segment(dir);
    if target_norm.is_empty() {
        return (existing.to_owned(), false);
    }

    let mut segments: Vec<&str> = Vec::new();
    for seg in existing.split(';') {
        let trimmed = seg.trim();
        if trimmed.is_empty() {
            continue;
        }
        if normalize_path_segment(trimmed) == target_norm {
            return (existing.to_owned(), false);
        }
        segments.push(trimmed);
    }

    segments.push(dir.trim());
    (segments.join(";"), true)
}

/// Removes any segment matching `target_dir` (or `%LOCALAPPDATA%\spicetify`) from a semicolon-separated
/// Windows `PATH` string, preserving all other entries untouched.
///
/// Returns `(updated_path, changed)`.
#[must_use]
pub fn remove_path_entry(
    existing: &str,
    target_dir: &str,
    extra_aliases: &[&str],
) -> (String, bool) {
    let mut targets = Vec::with_capacity(1 + extra_aliases.len());
    let primary = normalize_path_segment(target_dir);
    if !primary.is_empty() {
        targets.push(primary);
    }
    for alias in extra_aliases {
        let norm = normalize_path_segment(alias);
        if !norm.is_empty() && !targets.contains(&norm) {
            targets.push(norm);
        }
    }

    let mut kept: Vec<&str> = Vec::new();
    let mut changed = false;

    for seg in existing.split(';') {
        let trimmed = seg.trim();
        if trimmed.is_empty() {
            continue;
        }
        let norm = normalize_path_segment(trimmed);
        if targets.iter().any(|t| t == &norm) {
            changed = true;
            continue;
        }
        kept.push(trimmed);
    }

    if !changed {
        return (existing.to_owned(), false);
    }
    (kept.join(";"), true)
}

/// Validates that `tombstone_dir` is strictly a `LyricSync.del.<uuid>` directory and constructs a
/// headless (`conhost.exe --headless`, ZERO console flash, ZERO UAC) one-shot deletion command.
pub fn build_runonce_cleanup_command(
    tombstone_dir: &Path,
    system_root: &Path,
) -> Result<String, SetupError> {
    let dir_name = tombstone_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| SetupError::Internal {
            message: format!("invalid tombstone path: {}", tombstone_dir.display()),
        })?;

    let suffix = dir_name
        .strip_prefix("LyricSync.del.")
        .ok_or_else(|| SetupError::Internal {
            message: format!(
                "refusing to schedule RunOnce cleanup on non-tombstone path: {}",
                tombstone_dir.display()
            ),
        })?;

    if suffix.is_empty()
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return Err(SetupError::Internal {
            message: format!("invalid tombstone UUID suffix: {dir_name:?}"),
        });
    }

    let path_str = tombstone_dir.to_string_lossy();
    if path_str.contains('"') || path_str.contains('\n') || path_str.contains('\r') {
        return Err(SetupError::Internal {
            message: format!("unsafe characters in tombstone path: {path_str:?}"),
        });
    }

    let conhost = system_root.join("System32").join("conhost.exe");
    Ok(format!(
        "\"{}\" --headless cmd.exe /C rd /S /Q \"{}\"",
        conhost.display(),
        path_str
    ))
}

/// Registers `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\LyricSync`.
pub fn register_autorun(agent_exe: &Path) -> Result<(), SetupError> {
    let quoted = format!("\"{}\"", agent_exe.display());
    reg_set_sz_hkcu(RUN_SUBKEY, RUN_VALUE_NAME, &quoted)
}

/// Deletes `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\LyricSync` if present.
pub fn remove_autorun() -> Result<(), SetupError> {
    reg_delete_value_hkcu(RUN_SUBKEY, RUN_VALUE_NAME)
}

/// Registers `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\LyricSync`.
pub fn register_uninstall_entry(entry: &UninstallRegistration) -> Result<(), SetupError> {
    reg_set_sz_hkcu(UNINSTALL_SUBKEY, "DisplayName", &entry.display_name)?;
    reg_set_sz_hkcu(UNINSTALL_SUBKEY, "DisplayVersion", &entry.display_version)?;
    reg_set_sz_hkcu(UNINSTALL_SUBKEY, "Publisher", &entry.publisher)?;
    reg_set_sz_hkcu(
        UNINSTALL_SUBKEY,
        "InstallLocation",
        &entry.install_location.to_string_lossy(),
    )?;
    reg_set_sz_hkcu(UNINSTALL_SUBKEY, "DisplayIcon", &entry.display_icon)?;
    reg_set_sz_hkcu(UNINSTALL_SUBKEY, "UninstallString", &entry.uninstall_string)?;
    reg_set_sz_hkcu(
        UNINSTALL_SUBKEY,
        "QuietUninstallString",
        &entry.quiet_uninstall_string,
    )?;
    reg_set_dword_hkcu(UNINSTALL_SUBKEY, "NoModify", 1)?;
    reg_set_dword_hkcu(UNINSTALL_SUBKEY, "NoRepair", 1)?;
    reg_set_dword_hkcu(UNINSTALL_SUBKEY, "EstimatedSize", entry.estimated_size_kb)?;
    Ok(())
}

/// Updates `DisplayVersion` (and `EstimatedSize`) in
/// `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\LyricSync` during an in-place update
/// without altering unrelated uninstall registration values.
pub fn update_uninstall_version(version: &str, estimated_size_kb: u32) -> Result<(), SetupError> {
    reg_set_sz_hkcu(UNINSTALL_SUBKEY, "DisplayVersion", version)?;
    reg_set_dword_hkcu(UNINSTALL_SUBKEY, "EstimatedSize", estimated_size_kb)?;
    Ok(())
}

/// Deletes the entire `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\LyricSync` key.
pub fn remove_uninstall_entry() -> Result<(), SetupError> {
    reg_delete_tree_hkcu(UNINSTALL_SUBKEY)
}

/// Schedules a one-shot headless cleanup of ONLY `tombstone_dir` (`%LOCALAPPDATA%\LyricSync.del.<uuid>`)
/// under `HKCU\Software\Microsoft\Windows\CurrentVersion\RunOnce`.
///
/// Uses `HKCU\...\RunOnce` + `conhost.exe --headless` (NO `MoveFileExW`, NO UAC, NO flashing `cmd.exe`).
pub fn schedule_runonce_cleanup(tombstone_dir: &Path, uuid: &str) -> Result<String, SetupError> {
    let sys_root = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));

    let cmd = build_runonce_cleanup_command(tombstone_dir, &sys_root)?;
    let short_id: String = uuid
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .take(8)
        .collect();
    let value_name = format!("{RUN_ONCE_VALUE_PREFIX}{short_id}");
    reg_set_sz_hkcu(RUN_ONCE_SUBKEY, &value_name, &cmd)?;
    Ok(value_name)
}

/// Adds `dir` to `HKCU\Environment\Path` (if not already present) and broadcasts `WM_SETTINGCHANGE`.
pub fn add_dir_to_user_path(dir: &Path) -> Result<bool, SetupError> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Registry::REG_EXPAND_SZ;

        let dir_str = dir.to_string_lossy();
        let (existing, reg_type) = reg_read_string_hkcu(ENVIRONMENT_SUBKEY, "Path")?
            .unwrap_or_else(|| (String::new(), REG_EXPAND_SZ));
        let (updated, changed) = add_path_entry(&existing, &dir_str);
        if !changed {
            return Ok(false);
        }
        reg_set_string_with_type_hkcu(ENVIRONMENT_SUBKEY, "Path", &updated, reg_type)?;
        broadcast_environment_change();
        Ok(true)
    }

    #[cfg(not(windows))]
    {
        let _ = dir;
        Ok(false)
    }
}

/// Removes `dir` (and `%LOCALAPPDATA%\spicetify` if `dir` is Spicetify) from `HKCU\Environment\Path`
/// and broadcasts `WM_SETTINGCHANGE`.
pub fn remove_dir_from_user_path(dir: &Path, extra_aliases: &[&str]) -> Result<bool, SetupError> {
    #[cfg(windows)]
    {
        let Some((existing, reg_type)) = reg_read_string_hkcu(ENVIRONMENT_SUBKEY, "Path")? else {
            return Ok(false);
        };
        let dir_str = dir.to_string_lossy();
        let (updated, changed) = remove_path_entry(&existing, &dir_str, extra_aliases);
        if !changed {
            return Ok(false);
        }
        reg_set_string_with_type_hkcu(ENVIRONMENT_SUBKEY, "Path", &updated, reg_type)?;
        broadcast_environment_change();
        Ok(true)
    }

    #[cfg(not(windows))]
    {
        let _ = (dir, extra_aliases);
        Ok(false)
    }
}

// ============================================================================
// Win32 HKCU Registry Primitives
// ============================================================================

#[cfg(windows)]
fn reg_set_sz_hkcu(subkey: &str, value_name: &str, data: &str) -> Result<(), SetupError> {
    use windows_sys::Win32::System::Registry::REG_SZ;
    reg_set_string_with_type_hkcu(subkey, value_name, data, REG_SZ)
}

#[cfg(windows)]
fn reg_set_string_with_type_hkcu(
    subkey: &str,
    value_name: &str,
    data: &str,
    reg_type: u32,
) -> Result<(), SetupError> {
    use std::io;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, RegCloseKey,
        RegCreateKeyExW, RegSetValueExW,
    };

    use crate::ui::to_wide_null;

    let w_subkey = to_wide_null(subkey);
    let w_name = to_wide_null(value_name);
    let w_data = to_wide_null(data);

    let mut hkey: HKEY = null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            w_subkey.as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            null(),
            &mut hkey,
            null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(SetupError::Os {
            op: "RegCreateKeyExW(HKCU)",
            source: io::Error::from_raw_os_error(status as i32),
        });
    }

    let byte_len = (w_data.len() * std::mem::size_of::<u16>()) as u32;
    let set_status = unsafe {
        RegSetValueExW(
            hkey,
            w_name.as_ptr(),
            0,
            reg_type,
            w_data.as_ptr().cast::<u8>(),
            byte_len,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }

    if set_status != ERROR_SUCCESS {
        return Err(SetupError::Os {
            op: "RegSetValueExW(HKCU)",
            source: io::Error::from_raw_os_error(set_status as i32),
        });
    }
    Ok(())
}

#[cfg(windows)]
fn reg_set_dword_hkcu(subkey: &str, value_name: &str, value: u32) -> Result<(), SetupError> {
    use std::io;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, RegCloseKey,
        RegCreateKeyExW, RegSetValueExW,
    };

    use crate::ui::to_wide_null;

    let w_subkey = to_wide_null(subkey);
    let w_name = to_wide_null(value_name);
    let mut hkey: HKEY = null_mut();
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            w_subkey.as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            null(),
            &mut hkey,
            null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(SetupError::Os {
            op: "RegCreateKeyExW(HKCU)",
            source: io::Error::from_raw_os_error(status as i32),
        });
    }

    let bytes = value.to_le_bytes();
    let set_status = unsafe {
        RegSetValueExW(
            hkey,
            w_name.as_ptr(),
            0,
            REG_DWORD,
            bytes.as_ptr(),
            bytes.len() as u32,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }

    if set_status != ERROR_SUCCESS {
        return Err(SetupError::Os {
            op: "RegSetValueExW(REG_DWORD)",
            source: io::Error::from_raw_os_error(set_status as i32),
        });
    }
    Ok(())
}

#[cfg(windows)]
fn reg_read_string_hkcu(subkey: &str, value_name: &str) -> Result<Option<(String, u32)>, SetupError> {
    use std::io;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, REG_EXPAND_SZ, REG_SZ, RegCloseKey,
        RegOpenKeyExW, RegQueryValueExW,
    };

    use crate::ui::to_wide_null;

    let w_subkey = to_wide_null(subkey);
    let w_name = to_wide_null(value_name);

    let mut hkey: HKEY = null_mut();
    let open_status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w_subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if open_status == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if open_status != ERROR_SUCCESS {
        return Err(SetupError::Os {
            op: "RegOpenKeyExW(HKCU)",
            source: io::Error::from_raw_os_error(open_status as i32),
        });
    }

    let mut reg_type: u32 = 0;
    let mut byte_len: u32 = 0;
    let query_size = unsafe {
        RegQueryValueExW(
            hkey,
            w_name.as_ptr(),
            null_mut(),
            &mut reg_type,
            null_mut(),
            &mut byte_len,
        )
    };
    if query_size == ERROR_FILE_NOT_FOUND {
        unsafe {
            RegCloseKey(hkey);
        }
        return Ok(None);
    }
    if query_size != ERROR_SUCCESS {
        unsafe {
            RegCloseKey(hkey);
        }
        return Err(SetupError::Os {
            op: "RegQueryValueExW(size)",
            source: io::Error::from_raw_os_error(query_size as i32),
        });
    }

    if reg_type != REG_SZ && reg_type != REG_EXPAND_SZ {
        unsafe {
            RegCloseKey(hkey);
        }
        return Ok(None);
    }

    let wide_len = (byte_len as usize).div_ceil(2);
    let mut wide_buf = vec![0u16; wide_len];
    let mut actual_bytes = (wide_buf.len() * 2) as u32;
    let query_val = unsafe {
        RegQueryValueExW(
            hkey,
            w_name.as_ptr(),
            null_mut(),
            &mut reg_type,
            wide_buf.as_mut_ptr().cast::<u8>(),
            &mut actual_bytes,
        )
    };
    unsafe {
        RegCloseKey(hkey);
    }

    if query_val != ERROR_SUCCESS {
        return Err(SetupError::Os {
            op: "RegQueryValueExW(data)",
            source: io::Error::from_raw_os_error(query_val as i32),
        });
    }

    let units = (actual_bytes as usize) / 2;
    let slice = &wide_buf[..units.min(wide_buf.len())];
    let trimmed = match slice.iter().position(|&c| c == 0) {
        Some(pos) => &slice[..pos],
        None => slice,
    };
    Ok(Some((String::from_utf16_lossy(trimmed), reg_type)))
}

#[cfg(windows)]
fn reg_delete_value_hkcu(subkey: &str, value_name: &str) -> Result<(), SetupError> {
    use std::io;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, RegCloseKey, RegDeleteValueW, RegOpenKeyExW,
    };

    use crate::ui::to_wide_null;

    let w_subkey = to_wide_null(subkey);
    let w_name = to_wide_null(value_name);

    let mut hkey: HKEY = null_mut();
    let open_status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w_subkey.as_ptr(),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if open_status == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    if open_status != ERROR_SUCCESS {
        return Err(SetupError::Os {
            op: "RegOpenKeyExW(HKCU)",
            source: io::Error::from_raw_os_error(open_status as i32),
        });
    }

    let del_status = unsafe { RegDeleteValueW(hkey, w_name.as_ptr()) };
    unsafe {
        RegCloseKey(hkey);
    }
    if del_status != ERROR_SUCCESS && del_status != ERROR_FILE_NOT_FOUND {
        return Err(SetupError::Os {
            op: "RegDeleteValueW(HKCU)",
            source: io::Error::from_raw_os_error(del_status as i32),
        });
    }
    Ok(())
}

#[cfg(windows)]
fn reg_delete_tree_hkcu(subkey: &str) -> Result<(), SetupError> {
    use std::io;
    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteTreeW};

    use crate::ui::to_wide_null;

    let w_subkey = to_wide_null(subkey);
    let status = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, w_subkey.as_ptr()) };
    if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
        return Err(SetupError::Os {
            op: "RegDeleteTreeW(HKCU)",
            source: io::Error::from_raw_os_error(status as i32),
        });
    }
    Ok(())
}

#[cfg(windows)]
fn broadcast_environment_change() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        HWND_BROADCAST, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_SETTINGCHANGE,
    };

    use crate::ui::to_wide_null;

    let env_name = to_wide_null("Environment");
    let mut result: usize = 0;
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            env_name.as_ptr() as isize,
            SMTO_ABORTIFHUNG,
            2000,
            &mut result,
        );
    }
}

#[cfg(not(windows))]
fn reg_set_sz_hkcu(_subkey: &str, _value_name: &str, _data: &str) -> Result<(), SetupError> {
    Ok(())
}

#[cfg(not(windows))]
fn reg_set_dword_hkcu(_subkey: &str, _value_name: &str, _value: u32) -> Result<(), SetupError> {
    Ok(())
}

#[cfg(not(windows))]
fn reg_delete_value_hkcu(_subkey: &str, _value_name: &str) -> Result<(), SetupError> {
    Ok(())
}

#[cfg(not(windows))]
fn reg_delete_tree_hkcu(_subkey: &str) -> Result<(), SetupError> {
    Ok(())
}
