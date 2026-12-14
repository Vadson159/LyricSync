//! Classic desktop Spotify verification, Microsoft Store detection, and PE file version reading.
//!
//! Never modifies Spotify or system state when verification fails.

use std::fs;
use std::path::{Path, PathBuf};

use crate::SetupError;

/// Verified classic desktop Spotify installation paths and PE version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyInstallInfo {
    /// `%APPDATA%\Spotify`
    pub dir: PathBuf,
    /// `%APPDATA%\Spotify\Spotify.exe`
    pub exe_path: PathBuf,
    /// `%APPDATA%\Spotify\prefs`
    pub prefs_path: PathBuf,
    /// PE `VS_FIXEDFILEINFO` file version (`major.minor.build.revision`) when readable.
    pub version: Option<String>,
}

/// Detects whether a Microsoft Store (UWP / MSIX) Spotify installation is present under
/// `%LOCALAPPDATA%`.
#[must_use]
pub fn detect_microsoft_store_spotify(local_app_data: &Path) -> bool {
    // 1. Check UWP AppExecutionAlias (`%LOCALAPPDATA%\Microsoft\WindowsApps\Spotify.exe`).
    // Use `symlink_metadata` because Windows AppExecutionAliases are NTFS reparse points.
    let alias = local_app_data
        .join("Microsoft")
        .join("WindowsApps")
        .join("Spotify.exe");
    if fs::symlink_metadata(&alias).is_ok() {
        return true;
    }

    // 2. Check `%LOCALAPPDATA%\Packages\SpotifyAB.SpotifyMusic_*`.
    let packages_dir = local_app_data.join("Packages");
    if let Ok(entries) = fs::read_dir(packages_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let lower = name.to_string_lossy().to_ascii_lowercase();
            if lower.starts_with("spotifyab.spotifymusic_") {
                return true;
            }
        }
    }

    false
}

/// Verifies that classic desktop Spotify (`%APPDATA%\Spotify\Spotify.exe` and
/// `%APPDATA%\Spotify\prefs`) is installed.
///
/// If classic desktop Spotify is missing or incomplete:
/// - Returns [`SetupError::MicrosoftStoreSpotifyDetected`] when Microsoft Store Spotify is found.
/// - Returns [`SetupError::SpotifyPrefsMissing`] when `Spotify.exe` exists but `prefs` does not.
/// - Returns [`SetupError::SpotifyNotFound`] otherwise.
pub fn verify_classic_spotify(
    app_data: &Path,
    local_app_data: &Path,
) -> Result<SpotifyInstallInfo, SetupError> {
    let dir = app_data.join("Spotify");
    let exe_path = dir.join("Spotify.exe");
    let prefs_path = dir.join("prefs");

    let has_exe = exe_path.is_file();
    let has_prefs = prefs_path.is_file();

    if has_exe && has_prefs {
        let version = read_pe_file_version(&exe_path);
        return Ok(SpotifyInstallInfo {
            dir,
            exe_path,
            prefs_path,
            version,
        });
    }

    if detect_microsoft_store_spotify(local_app_data) {
        return Err(SetupError::MicrosoftStoreSpotifyDetected);
    }

    if has_exe && !has_prefs {
        return Err(SetupError::SpotifyPrefsMissing(prefs_path));
    }

    Err(SetupError::SpotifyNotFound(exe_path))
}

/// Reads the Windows PE `VS_FIXEDFILEINFO` file version (`major.minor.build.revision`) from an
/// executable without spawning any subprocess.
#[must_use]
pub fn read_pe_file_version(path: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        use std::ptr::null_mut;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
        };

        use crate::ui::to_wide_null;

        if !path.is_file() {
            return None;
        }
        let wide_path = to_wide_null(&path.to_string_lossy());
        let mut handle: u32 = 0;
        let size = unsafe { GetFileVersionInfoSizeW(wide_path.as_ptr(), &mut handle) };
        if size == 0 {
            return None;
        }

        let mut data = vec![0u8; size as usize];
        let ok = unsafe {
            GetFileVersionInfoW(wide_path.as_ptr(), 0, size, data.as_mut_ptr().cast())
        };
        if ok == 0 {
            return None;
        }

        let subblock = to_wide_null("\\");
        let mut info_ptr: *mut core::ffi::c_void = null_mut();
        let mut info_len: u32 = 0;
        let ok = unsafe {
            VerQueryValueW(
                data.as_ptr().cast(),
                subblock.as_ptr(),
                &mut info_ptr,
                &mut info_len,
            )
        };
        if ok == 0
            || info_ptr.is_null()
            || (info_len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }

        // SAFETY: `VerQueryValueW("\\")` points to `VS_FIXEDFILEINFO` inside `data`.
        let fixed = unsafe { &*(info_ptr.cast::<VS_FIXEDFILEINFO>()) };
        let major = (fixed.dwFileVersionMS >> 16) & 0xFFFF;
        let minor = fixed.dwFileVersionMS & 0xFFFF;
        let build = (fixed.dwFileVersionLS >> 16) & 0xFFFF;
        let rev = fixed.dwFileVersionLS & 0xFFFF;
        Some(format!("{major}.{minor}.{build}.{rev}"))
    }

    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}
