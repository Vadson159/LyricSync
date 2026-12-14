//! Persistent installation manifest (`install_manifest.json`), 256-bit `auth.key` management,
//! isolated Spicetify `token.js` generation, UUID v4 generation, and post-apply `xpui`
//! fingerprinting.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::SetupError;

/// Current schema version written to `%LOCALAPPDATA%\LyricSync\install_manifest.json`.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

const fn default_schema_version() -> u32 {
    MANIFEST_SCHEMA_VERSION
}

/// Persistent installation manifest written to `%LOCALAPPDATA%\LyricSync\install_manifest.json`.
///
/// Field names (`spotify_version`, `spotify_exe_path`, `xpui_spa_path`, `xpui_spa_sha256`,
/// `spicetify_app_dir`) are kept wire-compatible with `lyricsync-agent`'s non-intrusive Spotify
/// update detector.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub installer_version: Option<String>,
    /// `true` if `lyricsync-setup` installed Spicetify CLI itself; `false` if the user already had
    /// Spicetify v2.x installed (whose themes, colors, and extensions must stay untouched).
    #[serde(default)]
    pub installed_spicetify_by_us: bool,
    /// Absolute path to `spicetify.exe` recorded at install time (never rely on `PATH`).
    #[serde(default)]
    pub spicetify_exe_path: Option<PathBuf>,
    /// Spicetify v2.x version string detected at install time.
    #[serde(default)]
    pub spicetify_version: Option<String>,
    /// Installed Spicetify Custom App directory (`%APPDATA%\spicetify\CustomApps\lyricsync`).
    #[serde(default)]
    pub spicetify_app_dir: Option<PathBuf>,
    /// Installed Spicetify companion sidebar extension (`%APPDATA%\spicetify\Extensions\lyricsync-sidebar.js`).
    #[serde(default)]
    pub spicetify_extension_path: Option<PathBuf>,
    /// Classic desktop Spotify executable path (`%APPDATA%\Spotify\Spotify.exe`).
    #[serde(default)]
    pub spotify_exe_path: Option<PathBuf>,
    /// PE file version of `Spotify.exe` at install time.
    #[serde(default)]
    pub spotify_version: Option<String>,
    /// Post-apply Spotify `xpui` sentinel file monitored by `lyricsync-agent`
    /// (`Apps\xpui\index.html` when extracted by Spicetify, or `Apps\xpui.spa`).
    #[serde(default)]
    pub xpui_spa_path: Option<PathBuf>,
    /// SHA-256 hex digest of `xpui_spa_path` captured immediately after `spicetify apply`.
    #[serde(default)]
    pub xpui_spa_sha256: Option<String>,
    /// Unix timestamp (seconds) when this manifest was written.
    #[serde(default)]
    pub installed_at_unix: Option<u64>,
}

/// Loads `install_manifest.json` if present; returns `Ok(None)` if the file does not exist.
pub fn load_manifest(path: &Path) -> Result<Option<InstallManifest>, SetupError> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = fs::read_to_string(path).map_err(|source| SetupError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let parsed = serde_json::from_str::<InstallManifest>(&raw).map_err(|e| {
        SetupError::ManifestParse {
            path: path.to_path_buf(),
            reason: e.to_string(),
        }
    })?;
    Ok(Some(parsed))
}

/// Atomically writes `install_manifest.json` via a sibling `.tmp` file.
pub fn save_manifest_atomic(path: &Path, manifest: &InstallManifest) -> Result<(), SetupError> {
    let serialized = serde_json::to_string_pretty(manifest).map_err(|e| SetupError::Internal {
        message: format!("failed to serialize install_manifest.json: {e}"),
    })?;
    write_file_atomic(path, format!("{serialized}\n").as_bytes())
}

/// Loads an existing persistent 256-bit hex `auth.key` strictly READ-ONLY without ever creating
/// or overwriting the file (used by `--update` to guarantee `auth.key` is never overwritten).
pub fn read_existing_auth_key(path: &Path) -> Result<String, SetupError> {
    let raw = fs::read_to_string(path).map_err(|source| SetupError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let trimmed = raw.trim();
    if !is_valid_hex_token(trimmed) {
        return Err(SetupError::Internal {
            message: format!(
                "existing auth.key at {} is empty or invalid hex; refusing to overwrite during update",
                path.display()
            ),
        });
    }
    Ok(trimmed.to_owned())
}

/// Loads an existing persistent 256-bit hex `auth.key` (preserving it on upgrades), or generates a
/// fresh CSPRNG 256-bit hex key if missing or invalid.
pub fn load_or_create_auth_key(path: &Path) -> Result<String, SetupError> {
    if path.is_file()
        && let Ok(raw) = fs::read_to_string(path)
    {
        let trimmed = raw.trim();
        if is_valid_hex_token(trimmed) {
            return Ok(trimmed.to_owned());
        }
    }

    let token = random_hex(32)?;
    write_file_atomic(path, format!("{token}\n").as_bytes())?;
    Ok(token)
}

/// Returns `true` if `token` is a safe ASCII hex authentication token of at least 32 hex chars.
#[must_use]
pub fn is_valid_hex_token(token: &str) -> bool {
    token.len() >= 32 && token.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Placeholder literal embedded inside `spicetify-app/sidebar-card.js` that `lyricsync-setup`
/// replaces with the validated persistent hex `auth.key` when writing `lyricsync-sidebar.js`.
pub const SIDEBAR_TOKEN_PLACEHOLDER: &str = "__LYRICSYNC_TOKEN_PLACEHOLDER__";

/// Renders the isolated Spicetify Custom App `token.js` module from `auth.key`.
///
/// Security invariant:
/// - Never attaches or copies the token onto `window`, `globalThis`, or DOM storage.
/// - Validates strict ASCII hex characters before emitting the JS literal.
pub fn render_token_js(token: &str) -> Result<String, SetupError> {
    let trimmed = token.trim();
    if !is_valid_hex_token(trimmed) {
        return Err(SetupError::Internal {
            message: "refusing to render token.js from invalid non-hex auth key".to_owned(),
        });
    }
    Ok(format!(
        "// LyricSync isolated authentication token (generated by lyricsync-setup).\n\
         // Bundled strictly inside the Spicetify Custom App scope via `manifest.json` \"subfiles\".\n\
         // Never attach or copy this secret onto global `window`, `globalThis`, or DOM storage.\n\n\
         function getLyricSyncToken() {{\n\
         \x20 return \"{trimmed}\";\n\
         }}\n"
    ))
}

/// Renders the standalone companion Spicetify sidebar extension (`lyricsync-sidebar.js`) by
/// injecting the validated persistent hex `auth.key` strictly inside the extension's IIFE closure.
///
/// Security invariant:
/// - Validates strict ASCII hex characters before emitting the JS literal.
/// - Never attaches or copies the token onto `window`, `globalThis`, or DOM storage.
pub fn render_sidebar_extension_js(template: &str, token: &str) -> Result<String, SetupError> {
    let trimmed = token.trim();
    if !is_valid_hex_token(trimmed) {
        return Err(SetupError::Internal {
            message: "refusing to render lyricsync-sidebar.js from invalid non-hex auth key"
                .to_owned(),
        });
    }
    if !template.contains(SIDEBAR_TOKEN_PLACEHOLDER) {
        return Err(SetupError::Internal {
            message: format!(
                "sidebar-card.js template is missing token placeholder `{SIDEBAR_TOKEN_PLACEHOLDER}`"
            ),
        });
    }
    Ok(template.replace(SIDEBAR_TOKEN_PLACEHOLDER, trimmed))
}

/// Generates a CSPRNG hex string of `num_bytes` bytes (`2 * num_bytes` lowercase hex chars).
pub fn random_hex(num_bytes: usize) -> Result<String, SetupError> {
    let mut buf = vec![0u8; num_bytes];
    getrandom::getrandom(&mut buf).map_err(|e| SetupError::Internal {
        message: format!("OS CSPRNG failed: {e}"),
    })?;
    let mut out = String::with_capacity(num_bytes * 2);
    for byte in buf {
        let _ = write!(out, "{byte:02x}");
    }
    Ok(out)
}

/// Generates an RFC 4122 version 4 UUID string (`xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx`).
pub fn generate_uuid_v4() -> Result<String, SetupError> {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).map_err(|e| SetupError::Internal {
        message: format!("OS CSPRNG failed: {e}"),
    })?;
    b[6] = (b[6] & 0x0F) | 0x40;
    b[8] = (b[8] & 0x3F) | 0x80;
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    ))
}

/// Computes the lowercase hex SHA-256 digest of a regular file.
pub fn compute_file_sha256(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

/// Captures the post-`spicetify apply` sentinel file under `%APPDATA%\Spotify\Apps\`.
///
/// After Spicetify patches Spotify, `Apps\xpui.spa` is extracted into `Apps\xpui\` (containing
/// `index.html`). When Spotify later auto-updates, it wipes `Apps\xpui\` and restores `xpui.spa`.
/// Hashing `Apps\xpui\index.html` (or falling back to `Apps\xpui.spa` if present) lets
/// `lyricsync-agent` detect Spotify updates cleanly without false positives.
#[must_use]
pub fn capture_xpui_fingerprint(spotify_dir: &Path) -> (Option<PathBuf>, Option<String>) {
    let apps_dir = spotify_dir.join("Apps");
    let extracted_index = apps_dir.join("xpui").join("index.html");
    if extracted_index.is_file()
        && let Ok(hash) = compute_file_sha256(&extracted_index)
    {
        return (Some(extracted_index), Some(hash));
    }

    let spa_file = apps_dir.join("xpui.spa");
    if spa_file.is_file()
        && let Ok(hash) = compute_file_sha256(&spa_file)
    {
        return (Some(spa_file), Some(hash));
    }

    (None, None)
}

/// Returns the current Unix timestamp in seconds.
#[must_use]
pub fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Writes `bytes` atomically to `dest` via a sibling `.tmp` file.
pub fn write_file_atomic(dest: &Path, bytes: &[u8]) -> Result<(), SetupError> {
    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| SetupError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let tmp_name = format!(
        ".{}.{}.tmp",
        dest.file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("lyricsync"),
        std::process::id()
    );
    let tmp_path = dest.with_file_name(tmp_name);

    fs::write(&tmp_path, bytes).map_err(|source| SetupError::Io {
        path: tmp_path.clone(),
        source,
    })?;

    if let Err(rename_err) = fs::rename(&tmp_path, dest) {
        if dest.exists() {
            let _ = fs::remove_file(dest);
            if let Err(retry_err) = fs::rename(&tmp_path, dest) {
                let _ = fs::remove_file(&tmp_path);
                return Err(SetupError::Io {
                    path: dest.to_path_buf(),
                    source: retry_err,
                });
            }
        } else {
            let _ = fs::remove_file(&tmp_path);
            return Err(SetupError::Io {
                path: dest.to_path_buf(),
                source: rename_err,
            });
        }
    }

    Ok(())
}
