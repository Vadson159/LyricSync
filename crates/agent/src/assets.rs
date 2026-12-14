//! Resumable `HTTP Range` asset downloader with SHA-256 verification, atomic swap, pure-Rust
//! ZIP extraction, startup + 24-hour cache/asset maintenance, weekly atomic `yt-dlp_win.zip`
//! updater, and non-intrusive Spotify version check.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::read::DeflateDecoder;
use lyricsync_core::{
    AssetCleanupReport, CleanupReport, DEFAULT_STALE_ASSET_MAX_AGE_DAYS, DEFAULT_USER_AGENT,
    OrphanSweepReport, RuntimePaths, cleanup_stale_assets, record_asset_use,
    sweep_orphan_downloads,
};
use lyricsync_text::{ipadic_dict_id, ko_dic_dict_id, zh_dict_id};
use lyricsync_worker::aligner::AlignerModelVariant;
use reqwest::header::{RANGE, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::diag::DiagnosticBuffer;
use crate::settings::AgentStorage;
use crate::win_util::read_pe_file_version;

/// Scheduled maintenance cadence: once every 24 hours.
pub const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Weekly `yt-dlp_win.zip` update check cadence (7 days in seconds).
pub const YT_DLP_UPDATE_INTERVAL_SECS: i64 = 7 * 24 * 60 * 60;

/// Default GitHub Releases API endpoint for unpacked `yt-dlp_win.zip` updates.
pub const DEFAULT_YT_DLP_RELEASES_URL: &str =
    "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest";

/// Default filename for the optional Pass 2 vocal separation model.
pub const HTDEMUCS_MODEL_FILENAME: &str = "htdemucs_ft_vocals.onnx";

/// Default upstream download URL for quantized Pass 1 aligner (`model_q4.onnx`, ~241 MB).
pub const DEFAULT_ALIGNER_Q4_URL: &str =
    "https://huggingface.co/onnx-community/mms-300m-1130-forced-aligner-ONNX/resolve/main/onnx/model_q4.onnx";

/// Default upstream download URL for full-precision Pass 1 aligner (`model.onnx`, `fp32`).
pub const DEFAULT_ALIGNER_FP32_URL: &str =
    "https://huggingface.co/onnx-community/mms-300m-1130-forced-aligner-ONNX/resolve/main/onnx/model.onnx";

/// Default upstream download URL for optional Pass 2 vocal separator (`htdemucs_ft_vocals.onnx`).
pub const DEFAULT_HTDEMUCS_URL: &str =
    "https://huggingface.co/datasets/lyricsync/models/resolve/main/htdemucs_ft_vocals.onnx";

/// Errors returned by asset download, extraction, verification, and maintenance operations.
#[derive(Debug, Error)]
pub enum AssetError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("unexpected HTTP status {status} downloading {url}")]
    HttpStatus { status: StatusCode, url: String },

    #[error("SHA-256 verification failed for {path}: expected {expected}, got {actual}")]
    Sha256Mismatch {
        path: PathBuf,
        expected: String,
        actual: String,
    },

    #[error("download cancelled")]
    Cancelled,

    #[error("path escapes %LOCALAPPDATA%\\LyricSync\\ root: {0}")]
    PathEscape(PathBuf),

    #[error("invalid or corrupt ZIP archive: {0}")]
    InvalidZip(String),

    #[error("missing expected file in extracted archive: {0}")]
    MissingExtractedFile(String),

    #[error("no download source configured for asset {0:?}")]
    UnknownAsset(String),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("cache maintenance error: {0}")]
    Cache(#[from] lyricsync_core::CacheError),

    #[error("storage error: {0}")]
    Storage(#[from] crate::settings::StorageError),
}

/// Downloadable asset descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetSpec {
    pub url: String,
    /// Optional expected lowercase/uppercase 64-char SHA-256 hex digest.
    #[serde(default)]
    pub sha256: Option<String>,
}

/// Catalog of runtime-fetched models, lazy CJK dictionaries, and `yt-dlp` release endpoint.
#[derive(Debug, Clone)]
pub struct AssetCatalog {
    pub aligner_q4: AssetSpec,
    pub aligner_fp32: AssetSpec,
    pub htdemucs: AssetSpec,
    /// Map of versioned dictionary ID (e.g. `"ipadic-v3"`, `"ko-dic-v3"`, `"zh-v1"`) to ZIP spec.
    pub dicts: HashMap<String, AssetSpec>,
    pub yt_dlp_releases_url: String,
}

impl Default for AssetCatalog {
    fn default() -> Self {
        Self {
            aligner_q4: AssetSpec {
                url: DEFAULT_ALIGNER_Q4_URL.to_owned(),
                sha256: None,
            },
            aligner_fp32: AssetSpec {
                url: DEFAULT_ALIGNER_FP32_URL.to_owned(),
                sha256: None,
            },
            htdemucs: AssetSpec {
                url: DEFAULT_HTDEMUCS_URL.to_owned(),
                sha256: None,
            },
            dicts: HashMap::new(),
            yt_dlp_releases_url: DEFAULT_YT_DLP_RELEASES_URL.to_owned(),
        }
    }
}

/// Live streaming progress snapshot emitted during resumable downloads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    /// Fraction in `[0.0, 1.0]` (0.0 when total size is unknown).
    pub fraction: f32,
}

/// Combined summary returned by startup and 24-hour maintenance runs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MaintenanceReport {
    pub orphan_cache_sweep: OrphanSweepReport,
    pub orphan_bin_sweep: OrphanSweepReport,
    pub removed_obsolete_dicts: Vec<PathBuf>,
    pub removed_obsolete_dict_bytes: u64,
    pub db_cleanup: CleanupReport,
    pub stale_asset_cleanup: AssetCleanupReport,
}

impl MaintenanceReport {
    /// Total bytes freed across orphan downloads, obsolete dicts, cache DB, and stale assets.
    #[must_use]
    pub fn total_freed_bytes(&self) -> u64 {
        self.orphan_cache_sweep
            .freed_bytes
            .saturating_add(self.orphan_bin_sweep.freed_bytes)
            .saturating_add(self.removed_obsolete_dict_bytes)
            .saturating_add(self.db_cleanup.purged_published_bytes)
            .saturating_add(self.db_cleanup.evicted_lru_bytes)
            .saturating_add(self.db_cleanup.evicted_translations_lru_bytes)
            .saturating_add(self.stale_asset_cleanup.freed_bytes)
    }
}

/// Outcome of the weekly `yt-dlp_win.zip` atomic update check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum YtDlpUpdateOutcome {
    /// Checked within the last 7 days; skipped without network traffic.
    SkippedNotDue,
    /// Already running the latest release tag.
    AlreadyUpToDate { version: String },
    /// Downloaded, verified, extracted, and atomically swapped to a newer release.
    Updated {
        previous_version: Option<String>,
        new_version: String,
    },
    /// Upstream release did not list a `yt-dlp_win.zip` asset.
    AssetMissingInRelease { tag: String },
}

/// Subset of `%LOCALAPPDATA%\LyricSync\install_manifest.json` inspected by the agent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallManifest {
    #[serde(default)]
    pub spotify_version: Option<String>,
    #[serde(default)]
    pub spotify_exe_path: Option<PathBuf>,
    #[serde(default)]
    pub xpui_spa_path: Option<PathBuf>,
    #[serde(default)]
    pub xpui_spa_sha256: Option<String>,
    #[serde(default)]
    pub spicetify_app_dir: Option<PathBuf>,
}

/// Non-intrusive Spotify update detection status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SpotifyVersionStatus {
    /// No `install_manifest.json` or `Spotify.exe` found; nothing to alert.
    Unknown,
    /// Installed Spotify version matches `install_manifest.json` and Spicetify app is intact.
    UpToDate { version: String },
    /// Spotify updated (or wiped `xpui.spa` / CustomApp); surface a non-intrusive tray prompt
    /// and NEVER kill Spotify mid-song in the background.
    Updated {
        installed_version: Option<String>,
        current_version: Option<String>,
        xpui_wiped: bool,
    },
}

/// Asset downloader, cache maintainer, weekly `yt-dlp` updater, and Spotify version checker.
#[derive(Debug, Clone)]
pub struct AssetManager {
    paths: RuntimePaths,
    catalog: AssetCatalog,
    http: Client,
    diag: Arc<DiagnosticBuffer>,
}

impl AssetManager {
    /// Creates an [`AssetManager`] anchored strictly to `%LOCALAPPDATA%\LyricSync\`.
    pub fn new(
        paths: RuntimePaths,
        catalog: AssetCatalog,
        diag: Arc<DiagnosticBuffer>,
    ) -> Result<Self, AssetError> {
        let http = Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .build()?;
        Ok(Self {
            paths,
            catalog,
            http,
            diag,
        })
    }

    #[must_use]
    pub fn paths(&self) -> &RuntimePaths {
        &self.paths
    }

    #[must_use]
    pub fn catalog(&self) -> &AssetCatalog {
        &self.catalog
    }

    /// Resolves the target on-disk path for a Pass 1 aligner variant.
    #[must_use]
    pub fn aligner_model_path(&self, variant: AlignerModelVariant) -> PathBuf {
        self.paths.models_dir().join(variant.default_filename())
    }

    /// Resolves the target on-disk path for Pass 2 `htdemucs_ft_vocals.onnx`.
    #[must_use]
    pub fn htdemucs_model_path(&self) -> PathBuf {
        self.paths.models_dir().join(HTDEMUCS_MODEL_FILENAME)
    }

    /// Ensures the requested Pass 1 aligner model (`model_q4.onnx` or `model.onnx`) is present on
    /// disk, performing a resumable `HTTP Range` download with SHA-256 verification if missing.
    pub async fn ensure_aligner_model<F>(
        &self,
        variant: AlignerModelVariant,
        cancel: &AtomicBool,
        on_progress: F,
    ) -> Result<PathBuf, AssetError>
    where
        F: FnMut(DownloadProgress),
    {
        let dest = self.aligner_model_path(variant);
        if dest.is_file() {
            return Ok(dest);
        }

        let spec = match variant {
            AlignerModelVariant::Q4 => &self.catalog.aligner_q4,
            AlignerModelVariant::Fp32 => &self.catalog.aligner_fp32,
        };

        self.diag.info(
            "assets",
            format!("Downloading aligner model {} from {}", dest.display(), spec.url),
        );
        self.download_managed_file(&spec.url, &dest, spec.sha256.as_deref(), cancel, on_progress)
            .await?;
        Ok(dest)
    }

    /// Ensures the optional Pass 2 `htdemucs_ft_vocals.onnx` model is present on disk and refreshes
    /// its 30-day TTL last-used timestamp in `asset_usage.json`.
    pub async fn ensure_htdemucs_model<F>(
        &self,
        cancel: &AtomicBool,
        on_progress: F,
    ) -> Result<PathBuf, AssetError>
    where
        F: FnMut(DownloadProgress),
    {
        let dest = self.htdemucs_model_path();
        if !dest.is_file() {
            let spec = &self.catalog.htdemucs;
            self.diag.info(
                "assets",
                format!("Downloading Pass 2 Demucs model from {}", spec.url),
            );
            self.download_managed_file(
                &spec.url,
                &dest,
                spec.sha256.as_deref(),
                cancel,
                on_progress,
            )
            .await?;
        }
        let _ = record_asset_use(
            &self.paths.cache_dir(),
            format!("models/{HTDEMUCS_MODEL_FILENAME}"),
        );
        Ok(dest)
    }

    /// Ensures a lazy versioned dictionary directory (e.g. `ipadic-v3`, `ko-dic-v3`, `zh-v1`) is
    /// present under `cache/dicts/<dict_id>/`, downloading and atomically extracting if configured.
    pub async fn ensure_dictionary<F>(
        &self,
        dict_id: &str,
        cancel: &AtomicBool,
        on_progress: F,
    ) -> Result<PathBuf, AssetError>
    where
        F: FnMut(DownloadProgress),
    {
        validate_single_segment(dict_id)?;
        let dict_dir = self.paths.dicts_dir().join(dict_id);
        if dict_dir.is_dir() {
            let _ = record_asset_use(&self.paths.cache_dir(), format!("dicts/{dict_id}"));
            return Ok(dict_dir);
        }

        let spec = self
            .catalog
            .dicts
            .get(dict_id)
            .ok_or_else(|| AssetError::UnknownAsset(dict_id.to_owned()))?;

        let zip_dest = self.paths.dicts_dir().join(format!("{dict_id}.zip"));
        self.download_managed_file(
            &spec.url,
            &zip_dest,
            spec.sha256.as_deref(),
            cancel,
            on_progress,
        )
        .await?;

        let staging_dir = self.paths.dicts_dir().join(format!("{dict_id}.staging"));
        if staging_dir.exists() {
            let _ = fs::remove_dir_all(&staging_dir);
        }

        let extract_res = extract_zip_to_dir(&zip_dest, &staging_dir, true);
        let _ = fs::remove_file(&zip_dest);
        extract_res?;

        atomic_swap_dir(&staging_dir, &dict_dir)?;
        let _ = record_asset_use(&self.paths.cache_dir(), format!("dicts/{dict_id}"));
        self.diag
            .info("assets", format!("Installed lazy dictionary {dict_id}"));
        Ok(dict_dir)
    }

    /// Downloads `url` into `<dest>.download` using resumable `HTTP Range`, verifies SHA-256 (if
    /// `expected_sha256` is supplied), and atomically renames to `dest`.
    pub async fn download_managed_file<F>(
        &self,
        url: &str,
        dest: &Path,
        expected_sha256: Option<&str>,
        cancel: &AtomicBool,
        on_progress: F,
    ) -> Result<(), AssetError>
    where
        F: FnMut(DownloadProgress),
    {
        if !self.paths.is_within_root(dest) {
            return Err(AssetError::PathEscape(dest.to_path_buf()));
        }
        download_file_resumable(&self.http, url, dest, expected_sha256, cancel, on_progress).await
    }

    /// Runs the full startup / 24-hour maintenance sweep:
    /// 1. Sweeps orphan `*.download` & `*.staging` files across `cache/` and `bin/`.
    /// 2. Removes obsolete versioned dictionary folders (`ipadic-v*`, `ko-dic-v*`, `zh-v*` !=
    ///    current schema).
    /// 3. Runs SQLite `cache.run_cleanup()` (48h post-publish purge + 15 MiB LRU + incremental
    ///    vacuum).
    /// 4. Runs 30-day TTL stale asset cleanup for `htdemucs` and lazy CJK dicts.
    pub fn run_maintenance(
        &self,
        storage: &mut AgentStorage,
    ) -> Result<MaintenanceReport, AssetError> {
        let orphan_cache_sweep = sweep_orphan_downloads(&self.paths.cache_dir())?;
        let orphan_bin_sweep = sweep_orphan_downloads(&self.paths.bin_dir())?;
        sweep_orphan_staging_dirs(&self.paths.bin_dir());
        sweep_orphan_staging_dirs(&self.paths.dicts_dir());

        let (removed_obsolete_dicts, removed_obsolete_dict_bytes) =
            cleanup_obsolete_dict_versions(&self.paths.dicts_dir())?;

        let db_cleanup = storage.run_cleanup(None::<fn(&str) -> bool>)?;
        let stale_asset_cleanup =
            cleanup_stale_assets(&self.paths.cache_dir(), DEFAULT_STALE_ASSET_MAX_AGE_DAYS)?;

        let report = MaintenanceReport {
            orphan_cache_sweep,
            orphan_bin_sweep,
            removed_obsolete_dicts,
            removed_obsolete_dict_bytes,
            db_cleanup,
            stale_asset_cleanup,
        };

        self.diag.info(
            "maintenance",
            format!(
                "Cleanup complete: freed={}B (orphans={}, obsolete_dicts={}, purged={}, lru_evicted={}, stale_assets={})",
                report.total_freed_bytes(),
                report.orphan_cache_sweep.removed_files.len()
                    + report.orphan_bin_sweep.removed_files.len(),
                report.removed_obsolete_dicts.len(),
                report.db_cleanup.purged_published_count,
                report.db_cleanup.evicted_lru_count,
                report.stale_asset_cleanup.removed_assets.len(),
            ),
        );

        Ok(report)
    }

    /// Runs the weekly atomic update check for unpacked `yt-dlp_win.zip`.
    ///
    /// Downloads to a `.download` staging archive, verifies SHA-256 (when `SHA2-256SUMS` is
    /// published in the release), extracts into a staging folder, verifies `yt-dlp.exe`, and swaps
    /// `bin/yt-dlp` cleanly without leaving `.old` junk behind.
    pub async fn check_and_update_yt_dlp(
        &self,
        storage: &std::sync::Mutex<AgentStorage>,
        force: bool,
        cancel: &AtomicBool,
    ) -> Result<YtDlpUpdateOutcome, AssetError> {
        let now_secs = unix_now_secs();
        let yt_dlp_dir = self.paths.bin_dir().join("yt-dlp");
        let yt_dlp_exe = yt_dlp_dir.join("yt-dlp.exe");

        let (last_check, current_version) = {
            let guard = storage.lock().unwrap_or_else(|e| e.into_inner());
            (
                guard.get_yt_dlp_last_check_unix()?,
                guard.get_yt_dlp_version()?,
            )
        };

        if !force
            && yt_dlp_exe.is_file()
            && let Some(prev_ts) = last_check
            && now_secs.saturating_sub(prev_ts) < YT_DLP_UPDATE_INTERVAL_SECS
        {
            return Ok(YtDlpUpdateOutcome::SkippedNotDue);
        }

        let resp = self
            .http
            .get(&self.catalog.yt_dlp_releases_url)
            .header(USER_AGENT, DEFAULT_USER_AGENT)
            .send()
            .await?;

        if !resp.status().is_success() {
            return Err(AssetError::HttpStatus {
                status: resp.status(),
                url: self.catalog.yt_dlp_releases_url.clone(),
            });
        }

        let release: GitHubRelease = resp.json().await?;

        if let Some(ref cur) = current_version
            && cur == &release.tag_name
            && yt_dlp_exe.is_file()
        {
            let guard = storage.lock().unwrap_or_else(|e| e.into_inner());
            let _ = guard.set_yt_dlp_last_check_unix(now_secs);
            return Ok(YtDlpUpdateOutcome::AlreadyUpToDate {
                version: release.tag_name,
            });
        }

        let Some(zip_asset) = release
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("yt-dlp_win.zip"))
        else {
            return Ok(YtDlpUpdateOutcome::AssetMissingInRelease {
                tag: release.tag_name,
            });
        };

        // Fetch SHA2-256SUMS if present in the release so the download is SHA-256 verified.
        let mut expected_sha256: Option<String> = None;
        if let Some(sums_asset) = release
            .assets
            .iter()
            .find(|a| a.name.eq_ignore_ascii_case("SHA2-256SUMS"))
            && let Ok(sums_resp) = self
                .http
                .get(&sums_asset.browser_download_url)
                .header(USER_AGENT, DEFAULT_USER_AGENT)
                .send()
                .await
            && sums_resp.status().is_success()
            && let Ok(sums_text) = sums_resp.text().await
        {
            expected_sha256 = parse_sha256sums_for_file(&sums_text, "yt-dlp_win.zip");
        }

        let zip_dest = self.paths.bin_dir().join("yt-dlp_win.zip");
        self.download_managed_file(
            &zip_asset.browser_download_url,
            &zip_dest,
            expected_sha256.as_deref(),
            cancel,
            |_| {},
        )
        .await?;

        let staging_dir = self.paths.bin_dir().join("yt-dlp.staging");
        if staging_dir.exists() {
            let _ = fs::remove_dir_all(&staging_dir);
        }

        let extract_res = extract_zip_to_dir(&zip_dest, &staging_dir, true);
        let _ = fs::remove_file(&zip_dest);
        extract_res?;

        if !staging_dir.join("yt-dlp.exe").is_file() {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(AssetError::MissingExtractedFile("yt-dlp.exe".to_owned()));
        }

        atomic_swap_dir(&staging_dir, &yt_dlp_dir)?;

        {
            let guard = storage.lock().unwrap_or_else(|e| e.into_inner());
            let _ = guard.set_yt_dlp_version(&release.tag_name);
            let _ = guard.set_yt_dlp_last_check_unix(now_secs);
        }

        self.diag.info(
            "yt-dlp",
            format!(
                "Updated unpacked yt-dlp cleanly: {:?} -> {}",
                current_version, release.tag_name
            ),
        );

        Ok(YtDlpUpdateOutcome::Updated {
            previous_version: current_version,
            new_version: release.tag_name,
        })
    }

    /// Non-intrusive Spotify version check comparing `Spotify.exe` PE file version against
    /// `%LOCALAPPDATA%\LyricSync\install_manifest.json` (NEVER kills Spotify).
    #[must_use]
    pub fn check_spotify_version(&self) -> SpotifyVersionStatus {
        check_spotify_version_at(&self.paths.install_manifest_path(), None)
    }
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    assets: Vec<GitHubReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubReleaseAsset {
    name: String,
    browser_download_url: String,
}

/// Parses a standard `SHA2-256SUMS` file (`<64-hex>  <filename>`) for `target_filename`.
#[must_use]
pub fn parse_sha256sums_for_file(sums_text: &str, target_filename: &str) -> Option<String> {
    for line in sums_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let raw_name = parts.next()?.trim_start_matches('*');
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && raw_name.eq_ignore_ascii_case(target_filename)
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Non-intrusive Spotify version & `xpui.spa` check (never touches running processes).
///
/// Accepts an optional `version_override` closure/value for deterministic testing.
#[must_use]
pub fn check_spotify_version_at(
    manifest_path: &Path,
    version_override: Option<&str>,
) -> SpotifyVersionStatus {
    let raw = match fs::read_to_string(manifest_path) {
        Ok(s) => s,
        Err(_) => return SpotifyVersionStatus::Unknown,
    };
    let manifest: InstallManifest = match serde_json::from_str(&raw) {
        Ok(m) => m,
        Err(_) => return SpotifyVersionStatus::Unknown,
    };

    let spotify_exe = manifest.spotify_exe_path.clone().or_else(|| {
        std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Spotify").join("Spotify.exe"))
    });

    let current_version = version_override
        .map(ToOwned::to_owned)
        .or_else(|| spotify_exe.as_deref().and_then(read_pe_file_version));

    // Check if Spicetify's installed custom app directory or modified xpui.spa was wiped/replaced.
    let mut xpui_wiped = false;
    if let Some(app_dir) = manifest.spicetify_app_dir.as_deref()
        && !app_dir.is_dir()
    {
        xpui_wiped = true;
    }
    if let (Some(xpui_path), Some(expected_hash)) = (
        manifest.xpui_spa_path.as_deref(),
        manifest.xpui_spa_sha256.as_deref(),
    ) {
        match compute_file_sha256(xpui_path) {
            Ok(actual) if !actual.eq_ignore_ascii_case(expected_hash) => {
                xpui_wiped = true;
            }
            Err(_) => {
                xpui_wiped = true;
            }
            Ok(_) => {}
        }
    }

    let version_changed = match (
        manifest.spotify_version.as_deref(),
        current_version.as_deref(),
    ) {
        (Some(installed), Some(current)) => installed.trim() != current.trim(),
        _ => false,
    };

    if version_changed || xpui_wiped {
        return SpotifyVersionStatus::Updated {
            installed_version: manifest.spotify_version,
            current_version,
            xpui_wiped,
        };
    }

    match current_version.or(manifest.spotify_version) {
        Some(version) => SpotifyVersionStatus::UpToDate { version },
        None => SpotifyVersionStatus::Unknown,
    }
}

/// Removes obsolete versioned dictionary directories under `dicts_dir` whose schema version does
/// not match the currently linked `lindera` / `zh` dictionary schema versions (`ipadic-v*`,
/// `ko-dic-v*`, `zh-v*`).
pub fn cleanup_obsolete_dict_versions(dicts_dir: &Path) -> Result<(Vec<PathBuf>, u64), AssetError> {
    let mut removed = Vec::new();
    let mut freed_bytes = 0u64;
    if !dicts_dir.is_dir() {
        return Ok((removed, freed_bytes));
    }

    let current_ipadic = ipadic_dict_id();
    let current_kodic = ko_dic_dict_id();
    let current_zh = zh_dict_id();

    let entries = fs::read_dir(dicts_dir).map_err(|source| AssetError::Io {
        path: dicts_dir.to_path_buf(),
        source,
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|source| AssetError::Io {
            path: dicts_dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let ft = entry.file_type().map_err(|source| AssetError::Io {
            path: path.clone(),
            source,
        })?;
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_obsolete = (name.starts_with("ipadic-v") && name != current_ipadic)
            || (name.starts_with("ko-dic-v") && name != current_kodic)
            || (name.starts_with("zh-v") && name != current_zh);

        if is_obsolete {
            let bytes = dir_disk_bytes(&path);
            fs::remove_dir_all(&path).map_err(|source| AssetError::Io {
                path: path.clone(),
                source,
            })?;
            freed_bytes = freed_bytes.saturating_add(bytes);
            removed.push(path);
        }
    }

    Ok((removed, freed_bytes))
}

/// Resumable `HTTP Range` download to `<dest>.download` with SHA-256 verification and atomic rename.
pub async fn download_file_resumable<F>(
    http: &Client,
    url: &str,
    dest: &Path,
    expected_sha256: Option<&str>,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<(), AssetError>
where
    F: FnMut(DownloadProgress),
{
    if cancel.load(Ordering::Relaxed) {
        return Err(AssetError::Cancelled);
    }

    if let Some(parent) = dest.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| AssetError::Io {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let staging = download_staging_path(dest);

    for attempt in 0..2 {
        let existing_len = fs::metadata(&staging).map(|m| m.len()).unwrap_or(0);

        let mut req = http.get(url).header(USER_AGENT, DEFAULT_USER_AGENT);
        if existing_len > 0 {
            req = req.header(RANGE, format!("bytes={existing_len}-"));
        }

        let mut resp = req.send().await?;
        let status = resp.status();

        // Handle 416 Range Not Satisfiable (partial file already complete or stale).
        if status == StatusCode::RANGE_NOT_SATISFIABLE && existing_len > 0 {
            if let Some(expected) = expected_sha256
                && compute_file_sha256(&staging)
                    .is_ok_and(|actual| actual.eq_ignore_ascii_case(expected))
            {
                on_progress(DownloadProgress {
                    downloaded_bytes: existing_len,
                    total_bytes: Some(existing_len),
                    fraction: 1.0,
                });
                atomic_replace_file(&staging, dest)?;
                return Ok(());
            }
            let _ = fs::remove_file(&staging);
            if attempt == 0 {
                continue;
            }
            return Err(AssetError::HttpStatus {
                status,
                url: url.to_owned(),
            });
        }

        if status != StatusCode::OK && status != StatusCode::PARTIAL_CONTENT {
            return Err(AssetError::HttpStatus {
                status,
                url: url.to_owned(),
            });
        }

        let (mut file, mut downloaded, total_bytes) = if status == StatusCode::PARTIAL_CONTENT
            && existing_len > 0
            && content_range_starts_at(&resp, existing_len)
        {
            let total = parse_content_range_total(&resp)
                .or_else(|| resp.content_length().map(|rem| existing_len + rem));
            let f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&staging)
                .map_err(|source| AssetError::Io {
                    path: staging.clone(),
                    source,
                })?;
            (f, existing_len, total)
        } else {
            let total = resp.content_length();
            let f = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&staging)
                .map_err(|source| AssetError::Io {
                    path: staging.clone(),
                    source,
                })?;
            (f, 0u64, total)
        };

        if downloaded > 0 {
            on_progress(make_progress(downloaded, total_bytes));
        }

        while let Some(chunk) = resp.chunk().await? {
            if cancel.load(Ordering::Relaxed) {
                // Keep `.download` intact so the next attempt can resume via HTTP Range!
                let _ = file.flush();
                return Err(AssetError::Cancelled);
            }
            file.write_all(&chunk).map_err(|source| AssetError::Io {
                path: staging.clone(),
                source,
            })?;
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            on_progress(make_progress(downloaded, total_bytes));
        }

        file.flush().map_err(|source| AssetError::Io {
            path: staging.clone(),
            source,
        })?;
        drop(file);

        // Verify SHA-256 over the full completed staging file before atomic rename.
        if let Some(expected) = expected_sha256 {
            let actual = compute_file_sha256(&staging)?;
            if !actual.eq_ignore_ascii_case(expected.trim()) {
                let _ = fs::remove_file(&staging);
                return Err(AssetError::Sha256Mismatch {
                    path: dest.to_path_buf(),
                    expected: expected.trim().to_ascii_lowercase(),
                    actual,
                });
            }
        }

        on_progress(DownloadProgress {
            downloaded_bytes: downloaded,
            total_bytes: total_bytes.or(Some(downloaded)),
            fraction: 1.0,
        });

        atomic_replace_file(&staging, dest)?;
        return Ok(());
    }

    Err(AssetError::HttpStatus {
        status: StatusCode::RANGE_NOT_SATISFIABLE,
        url: url.to_owned(),
    })
}

/// Computes lowercase hex SHA-256 of a file using streaming 64 KiB reads.
pub fn compute_file_sha256(path: &Path) -> Result<String, AssetError> {
    let mut file = File::open(path).map_err(|source| AssetError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|source| AssetError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        let _ = write!(hex, "{b:02x}");
    }
    Ok(hex)
}

/// Pure-Rust ZIP archive extractor supporting Stored (method 0) and Deflate (method 8) entries
/// with strict Zip Slip path-traversal protection (zero external unzip binaries).
///
/// When `strip_single_root_dir` is `true` and every entry inside the archive sits beneath one
/// common top-level directory (e.g. `yt-dlp/yt-dlp.exe`), that wrapper directory is stripped so
/// files land directly under `dest_dir`.
pub fn extract_zip_to_dir(
    zip_path: &Path,
    dest_dir: &Path,
    strip_single_root_dir: bool,
) -> Result<Vec<PathBuf>, AssetError> {
    let data = fs::read(zip_path).map_err(|source| AssetError::Io {
        path: zip_path.to_path_buf(),
        source,
    })?;

    let entries = parse_zip_central_directory(&data)?;
    if entries.is_empty() {
        return Err(AssetError::InvalidZip("archive contains no entries".to_owned()));
    }

    // Determine whether all entries share one common top-level directory segment.
    let strip_prefix: Option<String> = if strip_single_root_dir {
        let mut first_root: Option<&str> = None;
        let mut all_under_same_dir = true;
        for entry in &entries {
            let trimmed = entry.name.trim_end_matches('/');
            if trimmed.is_empty() {
                continue;
            }
            if let Some((root, _rest)) = trimmed.split_once('/') {
                match first_root {
                    None => first_root = Some(root),
                    Some(prev) if prev == root => {}
                    Some(_) => {
                        all_under_same_dir = false;
                        break;
                    }
                }
            } else if entry.name.ends_with('/') {
                match first_root {
                    None => first_root = Some(trimmed),
                    Some(prev) if prev == trimmed => {}
                    Some(_) => {
                        all_under_same_dir = false;
                        break;
                    }
                }
            } else {
                // Top-level regular file directly inside archive root -> do not strip.
                all_under_same_dir = false;
                break;
            }
        }
        if all_under_same_dir {
            first_root.map(|r| format!("{r}/"))
        } else {
            None
        }
    } else {
        None
    };

    fs::create_dir_all(dest_dir).map_err(|source| AssetError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;

    let mut extracted = Vec::new();

    for entry in &entries {
        let rel_str = if let Some(ref prefix) = strip_prefix {
            match entry.name.strip_prefix(prefix.as_str()) {
                Some("") => continue,
                Some(rest) => rest,
                None => entry.name.as_str(),
            }
        } else {
            entry.name.as_str()
        };

        let rel_path = sanitize_zip_relative_path(rel_str)?;
        if rel_path.as_os_str().is_empty() {
            continue;
        }
        let target = dest_dir.join(&rel_path);

        if entry.name.ends_with('/') {
            fs::create_dir_all(&target).map_err(|source| AssetError::Io {
                path: target.clone(),
                source,
            })?;
            continue;
        }

        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|source| AssetError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let payload = read_zip_entry_bytes(&data, entry)?;
        fs::write(&target, &payload).map_err(|source| AssetError::Io {
            path: target.clone(),
            source,
        })?;
        extracted.push(target);
    }

    Ok(extracted)
}

struct ZipCdEntry {
    name: String,
    method: u16,
    compressed_size: usize,
    uncompressed_size: usize,
    local_header_offset: usize,
}

fn parse_zip_central_directory(data: &[u8]) -> Result<Vec<ZipCdEntry>, AssetError> {
    const EOCD_SIG: [u8; 4] = [0x50, 0x4B, 0x05, 0x06];
    const CD_SIG: [u8; 4] = [0x50, 0x4B, 0x01, 0x02];

    if data.len() < 22 {
        return Err(AssetError::InvalidZip("file smaller than ZIP EOCD".to_owned()));
    }

    let search_start = data.len().saturating_sub(22 + 65_535);
    let eocd_pos = (search_start..=data.len() - 22)
        .rev()
        .find(|&i| data[i..i + 4] == EOCD_SIG)
        .ok_or_else(|| AssetError::InvalidZip("missing ZIP End-of-Central-Directory".to_owned()))?;

    let total_entries = u16::from_le_bytes([data[eocd_pos + 10], data[eocd_pos + 11]]) as usize;
    let cd_size = u32::from_le_bytes(data[eocd_pos + 12..eocd_pos + 16].try_into().unwrap()) as usize;
    let cd_offset = u32::from_le_bytes(data[eocd_pos + 16..eocd_pos + 20].try_into().unwrap()) as usize;

    let cd_end = cd_offset
        .checked_add(cd_size)
        .ok_or_else(|| AssetError::InvalidZip("central directory offset overflow".to_owned()))?;
    if cd_end > data.len() {
        return Err(AssetError::InvalidZip(
            "central directory extends past EOF".to_owned(),
        ));
    }

    let mut entries = Vec::with_capacity(total_entries);
    let mut pos = cd_offset;

    for _ in 0..total_entries {
        if pos + 46 > cd_end || data[pos..pos + 4] != CD_SIG {
            return Err(AssetError::InvalidZip(
                "corrupt central directory header".to_owned(),
            ));
        }

        let method = u16::from_le_bytes([data[pos + 10], data[pos + 11]]);
        let compressed_size =
            u32::from_le_bytes(data[pos + 20..pos + 24].try_into().unwrap()) as usize;
        let uncompressed_size =
            u32::from_le_bytes(data[pos + 24..pos + 28].try_into().unwrap()) as usize;
        let name_len = u16::from_le_bytes([data[pos + 28], data[pos + 29]]) as usize;
        let extra_len = u16::from_le_bytes([data[pos + 30], data[pos + 31]]) as usize;
        let comment_len = u16::from_le_bytes([data[pos + 32], data[pos + 33]]) as usize;
        let local_header_offset =
            u32::from_le_bytes(data[pos + 42..pos + 46].try_into().unwrap()) as usize;

        let name_start = pos + 46;
        let name_end = name_start + name_len;
        let next_pos = name_end + extra_len + comment_len;
        if next_pos > cd_end {
            return Err(AssetError::InvalidZip(
                "central directory entry truncated".to_owned(),
            ));
        }

        let name = std::str::from_utf8(&data[name_start..name_end])
            .map_err(|_| AssetError::InvalidZip("non-UTF-8 ZIP entry filename".to_owned()))?
            .replace('\\', "/");

        entries.push(ZipCdEntry {
            name,
            method,
            compressed_size,
            uncompressed_size,
            local_header_offset,
        });
        pos = next_pos;
    }

    Ok(entries)
}

fn read_zip_entry_bytes(data: &[u8], entry: &ZipCdEntry) -> Result<Vec<u8>, AssetError> {
    const LFH_SIG: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];

    let off = entry.local_header_offset;
    if off + 30 > data.len() || data[off..off + 4] != LFH_SIG {
        return Err(AssetError::InvalidZip(format!(
            "missing local file header for {}",
            entry.name
        )));
    }

    let name_len = u16::from_le_bytes([data[off + 26], data[off + 27]]) as usize;
    let extra_len = u16::from_le_bytes([data[off + 28], data[off + 29]]) as usize;
    let data_start = off + 30 + name_len + extra_len;
    let data_end = data_start
        .checked_add(entry.compressed_size)
        .ok_or_else(|| AssetError::InvalidZip("entry data range overflow".to_owned()))?;

    if data_end > data.len() {
        return Err(AssetError::InvalidZip(format!(
            "entry {} payload truncated",
            entry.name
        )));
    }

    let compressed = &data[data_start..data_end];
    match entry.method {
        0 => Ok(compressed.to_vec()),
        8 => {
            let mut decoder = DeflateDecoder::new(compressed);
            let mut out = Vec::with_capacity(entry.uncompressed_size);
            decoder
                .read_to_end(&mut out)
                .map_err(|e| AssetError::InvalidZip(format!("deflate error in {}: {e}", entry.name)))?;
            Ok(out)
        }
        other => Err(AssetError::InvalidZip(format!(
            "unsupported ZIP compression method {other} for {}",
            entry.name
        ))),
    }
}

fn sanitize_zip_relative_path(raw: &str) -> Result<PathBuf, AssetError> {
    if raw.contains('\0') {
        return Err(AssetError::InvalidZip("NUL byte in ZIP entry path".to_owned()));
    }
    let trimmed = raw.trim_start_matches('/');
    let mut clean = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(AssetError::InvalidZip(format!(
                    "unsafe Zip Slip path rejected: {raw:?}"
                )));
            }
        }
    }
    Ok(clean)
}

fn validate_single_segment(name: &str) -> Result<(), AssetError> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
    {
        return Err(AssetError::PathEscape(PathBuf::from(name)));
    }
    Ok(())
}

fn download_staging_path(dest: &Path) -> PathBuf {
    let mut os = dest.as_os_str().to_os_string();
    os.push(".download");
    PathBuf::from(os)
}

fn atomic_replace_file(staging: &Path, dest: &Path) -> Result<(), AssetError> {
    match fs::rename(staging, dest) {
        Ok(()) => Ok(()),
        Err(_) if dest.exists() => {
            fs::remove_file(dest).map_err(|source| AssetError::Io {
                path: dest.to_path_buf(),
                source,
            })?;
            fs::rename(staging, dest).map_err(|source| AssetError::Io {
                path: dest.to_path_buf(),
                source,
            })
        }
        Err(source) => Err(AssetError::Io {
            path: dest.to_path_buf(),
            source,
        }),
    }
}

/// Cleanly replaces `target_dir` with `staging_dir` without leaving any `.old` junk behind.
fn atomic_swap_dir(staging_dir: &Path, target_dir: &Path) -> Result<(), AssetError> {
    if !target_dir.exists() {
        return fs::rename(staging_dir, target_dir).map_err(|source| AssetError::Io {
            path: target_dir.to_path_buf(),
            source,
        });
    }

    let mut transient = target_dir.as_os_str().to_os_string();
    transient.push(".swap");
    let transient_dir = PathBuf::from(transient);
    if transient_dir.exists() {
        let _ = fs::remove_dir_all(&transient_dir);
    }

    fs::rename(target_dir, &transient_dir).map_err(|source| AssetError::Io {
        path: target_dir.to_path_buf(),
        source,
    })?;

    match fs::rename(staging_dir, target_dir) {
        Ok(()) => {
            // Immediately delete previous directory so zero leftover `.old` / `.swap` junk remains.
            let _ = fs::remove_dir_all(&transient_dir);
            Ok(())
        }
        Err(source) => {
            // Roll back cleanly if the final swap failed.
            let _ = fs::rename(&transient_dir, target_dir);
            Err(AssetError::Io {
                path: target_dir.to_path_buf(),
                source,
            })
        }
    }
}

fn sweep_orphan_staging_dirs(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.ends_with(".staging") || name.ends_with(".swap") {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

fn content_range_starts_at(resp: &reqwest::Response, expected_start: u64) -> bool {
    let Some(raw) = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let prefix = format!("bytes {expected_start}-");
    raw.trim().starts_with(&prefix)
}

fn parse_content_range_total(resp: &reqwest::Response) -> Option<u64> {
    let raw = resp
        .headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())?;
    let (_, total_part) = raw.rsplit_once('/')?;
    total_part.trim().parse::<u64>().ok()
}

fn make_progress(downloaded: u64, total: Option<u64>) -> DownloadProgress {
    let fraction = match total {
        Some(t) if t > 0 => (downloaded as f64 / t as f64).clamp(0.0, 1.0) as f32,
        _ => 0.0,
    };
    DownloadProgress {
        downloaded_bytes: downloaded,
        total_bytes: total,
        fraction,
    }
}

fn dir_disk_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if meta.is_dir() {
        let mut total = 0u64;
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|ft| !ft.is_symlink()) {
                    total = total.saturating_add(dir_disk_bytes(&entry.path()));
                }
            }
        }
        return total;
    }
    0
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// Helper creating a valid in-memory ZIP archive with Stored & Deflate entries.
    fn build_test_zip(files: &[(&str, &[u8], bool)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for &(name, content, deflate) in files {
            let local_off = out.len() as u32;
            let (method, compressed) = if deflate {
                let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                enc.write_all(content).unwrap();
                (8u16, enc.finish().unwrap())
            } else {
                (0u16, content.to_vec())
            };

            let name_bytes = name.as_bytes();
            // Local file header
            out.extend_from_slice(&[0x50, 0x4B, 0x03, 0x04]);
            out.extend_from_slice(&20u16.to_le_bytes()); // version
            out.extend_from_slice(&0u16.to_le_bytes()); // flags
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // time/date
            out.extend_from_slice(&0u32.to_le_bytes()); // crc32
            out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            out.extend_from_slice(&(content.len() as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // extra len
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&compressed);

            // Central directory header
            cd.extend_from_slice(&[0x50, 0x4B, 0x01, 0x02]);
            cd.extend_from_slice(&20u16.to_le_bytes()); // ver made by
            cd.extend_from_slice(&20u16.to_le_bytes()); // ver needed
            cd.extend_from_slice(&0u16.to_le_bytes()); // flags
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes()); // time/date
            cd.extend_from_slice(&0u32.to_le_bytes()); // crc32
            cd.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(content.len() as u32).to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // extra
            cd.extend_from_slice(&0u16.to_le_bytes()); // comment
            cd.extend_from_slice(&0u16.to_le_bytes()); // disk
            cd.extend_from_slice(&0u16.to_le_bytes()); // int attr
            cd.extend_from_slice(&0u32.to_le_bytes()); // ext attr
            cd.extend_from_slice(&local_off.to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);

        // EOCD
        out.extend_from_slice(&[0x50, 0x4B, 0x05, 0x06]);
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&(files.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        let d = h.finalize();
        let mut s = String::with_capacity(64);
        for b in d {
            let _ = write!(s, "{b:02x}");
        }
        s
    }

    async fn spawn_range_server(payload: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for _ in 0..4 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut req_buf = [0u8; 4096];
                let n = sock.read(&mut req_buf).await.unwrap_or(0);
                let req_str = String::from_utf8_lossy(&req_buf[..n]);
                let range_start = req_str
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .and_then(|l| l.split('=').nth(1))
                    .and_then(|r| r.split('-').next())
                    .and_then(|s| s.trim().parse::<usize>().ok());

                if let Some(start) = range_start {
                    if start >= payload.len() {
                        let resp = format!(
                            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else {
                        let slice = &payload[start..];
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            start,
                            payload.len() - 1,
                            payload.len(),
                            slice.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(slice).await;
                    }
                } else {
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(&payload).await;
                }
            }
        });
        format!("http://{addr}/model_q4.onnx")
    }

    #[tokio::test]
    async fn resumable_range_download_verifies_sha256_and_renames_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let payload: Vec<u8> = (0..16_384).map(|i| (i % 251) as u8).collect();
        let expected_sha = sha256_hex(&payload);
        let url = spawn_range_server(payload.clone()).await;

        let dest = tmp.path().join("model_q4.onnx");
        let staging = download_staging_path(&dest);
        // Simulate an interrupted prior download holding the first 4096 bytes.
        fs::write(&staging, &payload[..4096]).unwrap();

        let client = Client::new();
        let cancel = AtomicBool::new(false);
        let mut last_fraction = 0.0f32;
        download_file_resumable(&client, &url, &dest, Some(&expected_sha), &cancel, |p| {
            last_fraction = p.fraction;
        })
        .await
        .unwrap();

        assert_eq!(last_fraction, 1.0);
        assert!(dest.is_file());
        assert!(!staging.exists(), ".download staging file must be atomically renamed");
        assert_eq!(fs::read(&dest).unwrap(), payload);
    }

    #[tokio::test]
    async fn sha256_mismatch_deletes_corrupt_staging_file() {
        let tmp = tempfile::tempdir().unwrap();
        let payload = b"corrupt-model-bytes".to_vec();
        let url = spawn_range_server(payload).await;

        let dest = tmp.path().join("bad.onnx");
        let staging = download_staging_path(&dest);
        let client = Client::new();
        let cancel = AtomicBool::new(false);

        let err = download_file_resumable(
            &client,
            &url,
            &dest,
            Some(&"0".repeat(64)),
            &cancel,
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, AssetError::Sha256Mismatch { .. }));
        assert!(!dest.exists());
        assert!(!staging.exists(), "corrupt .download file must be removed");
    }

    #[test]
    fn maintenance_sweeps_orphans_and_obsolete_dict_versions_without_touching_current() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        paths.ensure_dirs().unwrap();

        let current_ipadic = paths.dicts_dir().join(ipadic_dict_id());
        let obsolete_ipadic = paths.dicts_dir().join("ipadic-v0");
        let obsolete_kodic = paths.dicts_dir().join("ko-dic-v0");
        fs::create_dir_all(&current_ipadic).unwrap();
        fs::create_dir_all(&obsolete_ipadic).unwrap();
        fs::create_dir_all(&obsolete_kodic).unwrap();
        fs::write(current_ipadic.join("sys.dic"), b"current").unwrap();
        fs::write(obsolete_ipadic.join("sys.dic"), b"old-ipadic").unwrap();
        fs::write(obsolete_kodic.join("sys.dic"), b"old-kodic").unwrap();

        // Orphan .download files
        let orphan_model = paths.models_dir().join("model_q4.onnx.download");
        let orphan_bin = paths.bin_dir().join("yt-dlp_win.zip.download");
        fs::write(&orphan_model, b"partial").unwrap();
        fs::write(&orphan_bin, b"partial2").unwrap();

        let diag = Arc::new(DiagnosticBuffer::new());
        let mgr = AssetManager::new(paths.clone(), AssetCatalog::default(), diag).unwrap();
        let mut storage = AgentStorage::open_from_paths(&paths).unwrap();

        let report = mgr.run_maintenance(&mut storage).unwrap();
        assert_eq!(report.orphan_cache_sweep.removed_files.len(), 1);
        assert_eq!(report.orphan_bin_sweep.removed_files.len(), 1);
        assert_eq!(report.removed_obsolete_dicts.len(), 2);
        assert!(current_ipadic.is_dir());
        assert!(!obsolete_ipadic.exists());
        assert!(!obsolete_kodic.exists());
        assert!(!orphan_model.exists());
        assert!(!orphan_bin.exists());
    }

    #[tokio::test]
    async fn weekly_yt_dlp_atomic_update_swaps_cleanly_with_zero_old_junk() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        paths.ensure_dirs().unwrap();

        // Pre-populate an older unpacked yt-dlp installation.
        let yt_dir = paths.bin_dir().join("yt-dlp");
        fs::create_dir_all(&yt_dir).unwrap();
        fs::write(yt_dir.join("yt-dlp.exe"), b"old-yt-dlp").unwrap();

        let zip_bytes = build_test_zip(&[
            ("yt-dlp/yt-dlp.exe", b"new-yt-dlp-binary-v2026", true),
            ("yt-dlp/_internal/lib.pyd", b"internal-lib", false),
        ]);
        let zip_sha = sha256_hex(&zip_bytes);
        let sums_body = format!("{zip_sha}  yt-dlp_win.zip\n");

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let release_json = serde_json::json!({
            "tag_name": "2026.12.14",
            "assets": [
                {
                    "name": "yt-dlp_win.zip",
                    "browser_download_url": format!("http://{addr}/yt-dlp_win.zip")
                },
                {
                    "name": "SHA2-256SUMS",
                    "browser_download_url": format!("http://{addr}/SHA2-256SUMS")
                }
            ]
        })
        .to_string();

        tokio::spawn(async move {
            for _ in 0..5 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut req = [0u8; 4096];
                let n = sock.read(&mut req).await.unwrap_or(0);
                let first_line = String::from_utf8_lossy(&req[..n])
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_owned();
                let (ctype, body): (&str, Vec<u8>) = if first_line.contains("/latest") {
                    ("application/json", release_json.as_bytes().to_vec())
                } else if first_line.contains("/SHA2-256SUMS") {
                    ("text/plain", sums_body.as_bytes().to_vec())
                } else {
                    ("application/zip", zip_bytes.clone())
                };
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&body).await;
            }
        });

        let catalog = AssetCatalog {
            yt_dlp_releases_url: format!("http://{addr}/latest"),
            ..AssetCatalog::default()
        };
        let diag = Arc::new(DiagnosticBuffer::new());
        let mgr = AssetManager::new(paths.clone(), catalog, diag).unwrap();
        let storage = Mutex::new(AgentStorage::open_from_paths(&paths).unwrap());
        let cancel = AtomicBool::new(false);

        let outcome = mgr
            .check_and_update_yt_dlp(&storage, false, &cancel)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            YtDlpUpdateOutcome::Updated {
                previous_version: None,
                new_version: "2026.12.14".to_owned(),
            }
        );

        assert_eq!(fs::read(yt_dir.join("yt-dlp.exe")).unwrap(), b"new-yt-dlp-binary-v2026");
        assert_eq!(
            fs::read(yt_dir.join("_internal").join("lib.pyd")).unwrap(),
            b"internal-lib"
        );

        // Verify zero `.old`, `.swap`, `.staging`, or `.download` junk remains in `bin/`.
        let leftover: Vec<_> = fs::read_dir(paths.bin_dir())
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(leftover, vec!["yt-dlp"]);

        // Immediate second check is skipped because weekly interval has not elapsed.
        let second = mgr
            .check_and_update_yt_dlp(&storage, false, &cancel)
            .await
            .unwrap();
        assert_eq!(second, YtDlpUpdateOutcome::SkippedNotDue);
    }

    #[test]
    fn spotify_version_check_detects_update_and_wiped_xpui_non_intrusively() {
        let tmp = tempfile::tempdir().unwrap();
        let manifest_path = tmp.path().join("install_manifest.json");
        let app_dir = tmp.path().join("CustomApps").join("lyricsync");
        let xpui = tmp.path().join("xpui.spa");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(&xpui, b"patched-xpui-spa").unwrap();
        let expected_sha = sha256_hex(b"patched-xpui-spa");

        let manifest = InstallManifest {
            spotify_version: Some("1.2.50.335.0".to_owned()),
            spotify_exe_path: None,
            xpui_spa_path: Some(xpui.clone()),
            xpui_spa_sha256: Some(expected_sha),
            spicetify_app_dir: Some(app_dir.clone()),
        };
        fs::write(&manifest_path, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();

        assert_eq!(
            check_spotify_version_at(&manifest_path, Some("1.2.50.335.0")),
            SpotifyVersionStatus::UpToDate {
                version: "1.2.50.335.0".to_owned()
            }
        );

        // Spotify updated its version and overwrote xpui.spa.
        fs::write(&xpui, b"fresh-vanilla-spotify-xpui").unwrap();
        assert_eq!(
            check_spotify_version_at(&manifest_path, Some("1.2.52.100.0")),
            SpotifyVersionStatus::Updated {
                installed_version: Some("1.2.50.335.0".to_owned()),
                current_version: Some("1.2.52.100.0".to_owned()),
                xpui_wiped: true,
            }
        );
    }

    #[test]
    fn zip_extractor_blocks_zip_slip_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("evil.zip");
        let bad_zip = build_test_zip(&[("../escape.txt", b"pwned", false)]);
        fs::write(&zip_path, bad_zip).unwrap();

        let err = extract_zip_to_dir(&zip_path, &tmp.path().join("out"), false).unwrap_err();
        assert!(matches!(err, AssetError::InvalidZip(_)));
        assert!(!tmp.path().join("escape.txt").exists());
    }
}
