//! GitHub Releases auto-check, resumable SHA-256/Ed25519-verified downloader, pure-Rust ZIP
//! extraction, and clean handoff to `lyricsync-setup.exe --update`.
//!
//! Design invariants:
//! - Checks `https://github.com/{GITHUB_REPO}/releases/latest/download/update.json` directly
//!   (zero GitHub REST API 60 req/hr rate-limit issues).
//! - NEVER installs updates or restarts Spotify silently in the background. Background checks
//!   only surface availability; installation runs ONLY when explicitly triggered by the user.
//! - Sweeps leftover `%LOCALAPPDATA%\LyricSync\cache\staging\` on startup (after verifying no
//!   active `lyricsync-setup.exe` update process is running) and on any failed/aborted install.

use std::fs::{self, File};
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lyricsync_core::{
    DEFAULT_USER_AGENT, RELEASE_PUBLIC_KEY_B64, RuntimePaths, UpdateAvailableInfo, UpdateError,
    UpdateManifest, UpdateStatus, is_newer_version, parse_and_validate_manifest,
    resolve_update_manifest_url, validate_manifest, verify_manifest_signature, verify_sha256_file,
};
use reqwest::header::USER_AGENT;
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use zip::ZipArchive;

use crate::assets::{AssetError, download_file_resumable};
use crate::diag::DiagnosticBuffer;

/// Delay after agent startup before running the first non-blocking update check.
pub const STARTUP_UPDATE_CHECK_DELAY: Duration = Duration::from_secs(10);

/// Periodic background update check interval (every 24 hours).
pub const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Hard safety cap on total extracted release archive bytes (512 MiB) to defend against zip bombs.
const MAX_EXTRACTED_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;

/// Hard safety cap on total entries inside a release archive.
const MAX_ARCHIVE_ENTRIES: usize = 4096;

/// Errors returned by the updater during check, download, verification, extraction, or launch.
#[derive(Debug, Error)]
pub enum UpdaterError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("manifest endpoint returned HTTP {status}")]
    HttpStatus { status: StatusCode },

    #[error("manifest validation failed: {0}")]
    Manifest(#[from] UpdateError),

    #[error("archive download failed: {0}")]
    Download(#[from] AssetError),

    #[error("no newer update is available (current v{current}, latest v{latest})")]
    AlreadyUpToDate { current: String, latest: String },

    #[error("update archive size mismatch: expected {expected} bytes, got {actual} bytes")]
    SizeMismatch { expected: u64, actual: u64 },

    #[error("invalid or unsafe ZIP archive: {0}")]
    InvalidZip(String),

    #[error("extracted release payload is missing required item: {0}")]
    MissingPayloadItem(String),

    #[error("an update is already in progress")]
    AlreadyInProgress,

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Callback invoked whenever `update_available` or `update_status` changes (e.g. refreshes tray).
pub type UpdateStateCallback =
    Arc<dyn Fn(Option<UpdateAvailableInfo>, UpdateStatus) + Send + Sync>;

/// Callback invoked once `lyricsync-setup.exe --update` has been spawned so the active agent can
/// gracefully cancel workers via Job Object and exit cleanly.
pub type UpdateShutdownCallback = Arc<dyn Fn() + Send + Sync>;

/// Injectable process launcher used by `start_update()` (defaults to detached `setup.exe --update`).
pub type UpdateLauncher =
    Arc<dyn Fn(&Path, &Path, u32) -> Result<(), UpdaterError> + Send + Sync>;

/// JSON payload returned by `GET /update` and `POST /update/check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateStateResponse {
    pub ok: bool,
    pub current_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_available: Option<UpdateAvailableInfo>,
    pub update_status: UpdateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_unix: Option<i64>,
}

/// JSON payload returned by `POST /update/install`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartUpdateResponse {
    pub ok: bool,
    pub started: bool,
    pub current_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_available: Option<UpdateAvailableInfo>,
    pub update_status: UpdateStatus,
}

/// Verified extracted payload paths inside `%LOCALAPPDATA%\LyricSync\cache\staging\unpacked\`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedUpdatePayload {
    pub unpacked_dir: PathBuf,
    pub setup_exe: PathBuf,
    pub agent_exe: PathBuf,
    pub worker_exe: PathBuf,
    pub spicetify_app_dir: PathBuf,
}

#[derive(Debug, Clone)]
struct UpdaterInner {
    available: Option<UpdateAvailableInfo>,
    manifest: Option<UpdateManifest>,
    status: UpdateStatus,
    last_checked_unix: Option<i64>,
    in_progress: bool,
}

/// Manages update discovery, resumable SHA-256 verified downloads, extraction, and handoff.
pub struct UpdateManager {
    paths: RuntimePaths,
    http: Client,
    manifest_url: String,
    current_version: String,
    public_key_b64: Option<String>,
    diag: Arc<DiagnosticBuffer>,
    inner: Mutex<UpdaterInner>,
    on_state_changed: Mutex<Option<UpdateStateCallback>>,
    on_shutdown_requested: Mutex<Option<UpdateShutdownCallback>>,
    launcher: UpdateLauncher,
}

impl UpdateManager {
    /// Creates an [`UpdateManager`] targeting `https://github.com/Vadson159/LyricSync/releases/latest/download/update.json`
    /// (or `LYRICSYNC_UPDATE_URL` when overridden for local testing).
    pub fn new(paths: RuntimePaths, diag: Arc<DiagnosticBuffer>) -> Result<Arc<Self>, UpdaterError> {
        Self::with_config(
            paths,
            resolve_update_manifest_url(),
            env!("CARGO_PKG_VERSION").to_owned(),
            RELEASE_PUBLIC_KEY_B64.map(ToOwned::to_owned),
            diag,
            Arc::new(spawn_detached_setup_update),
        )
    }

    /// Creates an [`UpdateManager`] with explicit URL, version, public key, and launcher (ideal
    /// for isolated integration tests).
    pub fn with_config(
        paths: RuntimePaths,
        manifest_url: String,
        current_version: String,
        public_key_b64: Option<String>,
        diag: Arc<DiagnosticBuffer>,
        launcher: UpdateLauncher,
    ) -> Result<Arc<Self>, UpdaterError> {
        let http = Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .build()?;

        Ok(Arc::new(Self {
            paths,
            http,
            manifest_url,
            current_version,
            public_key_b64,
            diag,
            inner: Mutex::new(UpdaterInner {
                available: None,
                manifest: None,
                status: UpdateStatus::Idle,
                last_checked_unix: None,
                in_progress: false,
            }),
            on_state_changed: Mutex::new(None),
            on_shutdown_requested: Mutex::new(None),
            launcher,
        }))
    }

    /// Registers a listener notified whenever update availability or status changes.
    pub fn set_state_changed_callback(&self, cb: UpdateStateCallback) {
        let mut guard = self
            .on_state_changed
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(cb);
    }

    /// Registers a shutdown hook invoked after `lyricsync-setup.exe --update` is spawned.
    pub fn set_shutdown_callback(&self, cb: UpdateShutdownCallback) {
        let mut guard = self
            .on_shutdown_requested
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(cb);
    }

    /// Returns the configured manifest URL.
    #[must_use]
    pub fn manifest_url(&self) -> &str {
        &self.manifest_url
    }

    /// Returns the running build version used for SemVer comparisons.
    #[must_use]
    pub fn current_version(&self) -> &str {
        &self.current_version
    }

    /// Snapshot of current `(update_available, update_status)` for `GET /health` and tray UI.
    #[must_use]
    pub fn health_snapshot(&self) -> (Option<UpdateAvailableInfo>, UpdateStatus) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        (guard.available.clone(), guard.status.clone())
    }

    /// Full JSON response snapshot for `GET /update`.
    #[must_use]
    pub fn state_response(&self) -> UpdateStateResponse {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        UpdateStateResponse {
            ok: true,
            current_version: self.current_version.clone(),
            update_available: guard.available.clone(),
            update_status: guard.status.clone(),
            last_checked_unix: guard.last_checked_unix,
        }
    }

    /// Returns `true` when an update installation is currently running.
    #[must_use]
    pub fn is_update_in_progress(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_progress
    }

    /// Startup hygiene: deletes leftover `%LOCALAPPDATA%\LyricSync\cache\staging\` ONLY when no
    /// active `lyricsync-setup.exe` update process is running and no download/install is in flight.
    ///
    /// Returns `true` when `cache\staging\` is clean (absent or deleted), or `false` if cleanup
    /// was deferred because a setup process is still running.
    pub fn sweep_staging_dir_if_idle(&self) -> bool {
        let staging = self.paths.staging_dir();
        if !staging.exists() {
            return true;
        }
        if self.is_update_in_progress() {
            return false;
        }
        if is_active_setup_update_process_running(&staging) {
            self.diag.info(
                "updater",
                "Deferring cache\\staging cleanup while lyricsync-setup.exe is still exiting",
            );
            return false;
        }
        match fs::remove_dir_all(&staging) {
            Ok(()) => {
                self.diag
                    .info("updater", "Swept leftover cache\\staging directory cleanly");
                true
            }
            Err(err) => {
                self.diag.warn(
                    "updater",
                    format!("Deferred cache\\staging cleanup ({err})"),
                );
                false
            }
        }
    }

    /// Checks `update.json` once and updates in-memory availability without downloading binaries.
    ///
    /// When `manual` is `false` (background startup / 24h check), network/404 errors keep status
    /// quietly at `Idle` so offline users never see spurious error banners.
    pub async fn check_for_update(&self, manual: bool) -> Result<Option<UpdateManifest>, UpdaterError> {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.in_progress {
                return Ok(guard.manifest.clone());
            }
            guard.status = UpdateStatus::Checking;
        }
        self.notify_state_changed();

        let fetch_res = self.fetch_and_verify_manifest().await;
        let now_secs = unix_now_secs();

        match fetch_res {
            Ok(manifest) => {
                let newer = is_newer_version(&self.current_version, &manifest.version);
                let result = if newer {
                    let info = manifest.to_available_info();
                    self.diag.info(
                        "updater",
                        format!(
                            "Update available: v{} -> v{}",
                            self.current_version, info.version
                        ),
                    );
                    {
                        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        guard.available = Some(info);
                        guard.manifest = Some(manifest.clone());
                        guard.status = UpdateStatus::Idle;
                        guard.last_checked_unix = Some(now_secs);
                    }
                    Some(manifest)
                } else {
                    self.diag.info(
                        "updater",
                        format!(
                            "LyricSync v{} is up to date (latest v{})",
                            self.current_version, manifest.version
                        ),
                    );
                    {
                        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        guard.available = None;
                        guard.manifest = None;
                        guard.status = UpdateStatus::Idle;
                        guard.last_checked_unix = Some(now_secs);
                    }
                    None
                };
                self.notify_state_changed();
                Ok(result)
            }
            Err(err) => {
                self.diag.warn(
                    "updater",
                    format!("Update check failed (manual={manual}): {err}"),
                );
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.last_checked_unix = Some(now_secs);
                    guard.status = if manual {
                        UpdateStatus::error(err.to_string())
                    } else {
                        UpdateStatus::Idle
                    };
                }
                self.notify_state_changed();
                Err(err)
            }
        }
    }

    /// Atomically reserves the install slot and spawns [`Self::start_update`] on the active Tokio
    /// runtime (used by `POST /update/install` and tray click).
    ///
    /// Returns immediately so the HTTP response finishes and the UI can poll `GET /update` for
    /// live download/extract/apply progress.
    pub fn trigger_update_async(self: &Arc<Self>) -> StartUpdateResponse {
        let started = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.in_progress {
                false
            } else {
                guard.in_progress = true;
                guard.status = UpdateStatus::Checking;
                true
            }
        };

        if started {
            self.notify_state_changed();
            let this = Arc::clone(self);
            tokio::spawn(async move {
                let _ = this.run_update_pipeline_reserved().await;
            });
        }

        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        StartUpdateResponse {
            ok: true,
            started,
            current_version: self.current_version.clone(),
            update_available: guard.available.clone(),
            update_status: guard.status.clone(),
        }
    }

    /// Executes the full explicit user-triggered update pipeline synchronously (async):
    /// 1. Re-fetch & verify `UpdateManifest` (SemVer + URL + SHA-256 format + optional Ed25519).
    /// 2. Download `.zip` into `cache\staging\release.zip.download` (resumable with live progress),
    ///    verify exact SHA-256 (and size), abort & delete staging on mismatch.
    /// 3. Extract `.zip` into `cache\staging\unpacked\` using pure-Rust `zip` (`deflate`) and
    ///    verify required binaries and `spicetify-app/`.
    /// 4. Spawn `cache\staging\unpacked\lyricsync-setup.exe --update --source "<unpacked>" --wait-pid <pid>`
    ///    detached.
    /// 5. Invoke the graceful agent shutdown callback (cancelling workers via Job Object & exiting).
    pub async fn start_update(&self) -> Result<VerifiedUpdatePayload, UpdaterError> {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.in_progress {
                return Err(UpdaterError::AlreadyInProgress);
            }
            guard.in_progress = true;
            guard.status = UpdateStatus::Checking;
        }
        self.notify_state_changed();
        self.run_update_pipeline_reserved().await
    }

    async fn run_update_pipeline_reserved(&self) -> Result<VerifiedUpdatePayload, UpdaterError> {
        let staging_dir = self.paths.staging_dir();
        let outcome = self.execute_update_steps(&staging_dir).await;

        match outcome {
            Ok(payload) => {
                // Keep status at `Applying` and trigger clean agent teardown after a tiny grace
                // window so an active Spotify UI poll can observe `"applying"`.
                let shutdown_cb = self
                    .on_shutdown_requested
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(cb) = shutdown_cb {
                    tokio::time::sleep(Duration::from_millis(350)).await;
                    cb();
                } else {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.in_progress = false;
                }
                Ok(payload)
            }
            Err(err) => {
                // Abort cleanly and delete ALL staging clutter on any verification/download failure.
                if staging_dir.exists() {
                    let _ = fs::remove_dir_all(&staging_dir);
                }
                self.diag
                    .error("updater", format!("Update aborted cleanly: {err}"));
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    guard.in_progress = false;
                    guard.status = UpdateStatus::error(err.to_string());
                }
                self.notify_state_changed();
                Err(err)
            }
        }
    }

    async fn execute_update_steps(
        &self,
        staging_dir: &Path,
    ) -> Result<VerifiedUpdatePayload, UpdaterError> {
        // Step 1: Re-fetch & verify `UpdateManifest` (SemVer + URL + optional Ed25519 signature).
        self.set_status(UpdateStatus::Checking);
        let manifest = self.fetch_and_verify_manifest().await?;
        if !is_newer_version(&self.current_version, &manifest.version) {
            return Err(UpdaterError::AlreadyUpToDate {
                current: self.current_version.clone(),
                latest: manifest.version,
            });
        }
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.available = Some(manifest.to_available_info());
            guard.manifest = Some(manifest.clone());
            guard.last_checked_unix = Some(unix_now_secs());
        }
        self.notify_state_changed();

        // Prepare clean `cache\staging\` directory (preserving `.download` for resume only if
        // `unpacked\` is cleared cleanly first).
        let unpacked_dir = staging_dir.join("unpacked");
        if unpacked_dir.exists() {
            let _ = fs::remove_dir_all(&unpacked_dir);
        }
        fs::create_dir_all(staging_dir).map_err(|source| UpdaterError::Io {
            path: staging_dir.to_path_buf(),
            source,
        })?;

        // Step 2: Resumable download into `cache\staging\release.zip.download` -> verified `release.zip`.
        self.set_status(UpdateStatus::downloading(0));
        let zip_dest = staging_dir.join("release.zip");
        if zip_dest.exists() {
            let _ = fs::remove_file(&zip_dest);
        }

        let cancel = AtomicBool::new(false);
        let manifest_size = manifest.size_bytes;
        let mut last_pct: u8 = 0;

        self.diag.info(
            "updater",
            format!(
                "Downloading LyricSync v{} from {}",
                manifest.version, manifest.download_url
            ),
        );

        download_file_resumable(
            &self.http,
            &manifest.download_url,
            &zip_dest,
            Some(&manifest.sha256),
            &cancel,
            |prog| {
                let pct = if let Some(total) = prog.total_bytes.filter(|&t| t > 0) {
                    ((prog.downloaded_bytes as f64 / total as f64) * 100.0)
                        .clamp(0.0, 100.0)
                        .round() as u8
                } else if manifest_size > 0 {
                    ((prog.downloaded_bytes as f64 / manifest_size as f64) * 100.0)
                        .clamp(0.0, 100.0)
                        .round() as u8
                } else {
                    (prog.fraction.clamp(0.0, 1.0) * 100.0).round() as u8
                };
                if pct != last_pct {
                    last_pct = pct;
                    self.set_status(UpdateStatus::downloading(pct));
                }
            },
        )
        .await?;

        // Independent defense-in-depth verification: exact size (when declared) + SHA-256 + signature.
        let actual_size = fs::metadata(&zip_dest)
            .map_err(|source| UpdaterError::Io {
                path: zip_dest.clone(),
                source,
            })?
            .len();
        if manifest.size_bytes > 0 && actual_size != manifest.size_bytes {
            return Err(UpdaterError::SizeMismatch {
                expected: manifest.size_bytes,
                actual: actual_size,
            });
        }
        verify_sha256_file(&zip_dest, &manifest.sha256)?;
        verify_manifest_signature(&manifest, self.public_key_b64.as_deref())?;

        // Step 3: Extract `.zip` into `cache\staging\unpacked\` using pure-Rust `zip` (`deflate`).
        self.set_status(UpdateStatus::Extracting);
        let zip_for_extract = zip_dest.clone();
        let unpacked_for_extract = unpacked_dir.clone();
        tokio::task::spawn_blocking(move || {
            extract_release_zip_safely(&zip_for_extract, &unpacked_for_extract)
        })
        .await
        .map_err(|e| UpdaterError::InvalidZip(format!("extract task panicked: {e}")))??;

        // Remove staging archive immediately after extraction so disk usage stays minimal.
        let _ = fs::remove_file(&zip_dest);

        // Verify required extracted payload entries exist before handing off to setup.
        let verified = verify_extracted_payload(&unpacked_dir)?;

        // Step 4: Spawn `cache\staging\unpacked\lyricsync-setup.exe --update --source "<unpacked>" --wait-pid <pid>`.
        self.set_status(UpdateStatus::Applying);
        let current_pid = std::process::id();
        self.diag.info(
            "updater",
            format!(
                "Launching {} --update --source {} --wait-pid {current_pid}",
                verified.setup_exe.display(),
                verified.unpacked_dir.display()
            ),
        );
        (self.launcher)(&verified.setup_exe, &verified.unpacked_dir, current_pid)?;

        Ok(verified)
    }

    async fn fetch_and_verify_manifest(&self) -> Result<UpdateManifest, UpdaterError> {
        let resp = self
            .http
            .get(&self.manifest_url)
            .header(USER_AGENT, DEFAULT_USER_AGENT)
            .timeout(Duration::from_secs(20))
            .send()
            .await?;

        if !resp.status().is_success() {
            return Err(UpdaterError::HttpStatus {
                status: resp.status(),
            });
        }

        let body = resp.text().await?;
        let manifest = parse_and_validate_manifest(&body)?;
        validate_manifest(&manifest)?;
        verify_manifest_signature(&manifest, self.public_key_b64.as_deref())?;
        Ok(manifest)
    }

    fn set_status(&self, status: UpdateStatus) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.status = status;
        }
        self.notify_state_changed();
    }

    fn notify_state_changed(&self) {
        let cb = self
            .on_state_changed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            let (avail, status) = self.health_snapshot();
            cb(avail, status);
        }
    }
}

/// Extracts a release `.zip` archive into `dest_dir` using the pure-Rust `zip` crate (`deflate`),
/// enforcing Zip Slip protection, archive size/entry limits, and automatic single-wrapper-dir
/// stripping (supporting both clean flat release layouts and nested `LyricSync/` archives).
pub fn extract_release_zip_safely(zip_path: &Path, dest_dir: &Path) -> Result<(), UpdaterError> {
    let file = File::open(zip_path).map_err(|source| UpdaterError::Io {
        path: zip_path.to_path_buf(),
        source,
    })?;
    let mut archive =
        ZipArchive::new(file).map_err(|e| UpdaterError::InvalidZip(e.to_string()))?;

    let entry_count = archive.len();
    if entry_count == 0 {
        return Err(UpdaterError::InvalidZip(
            "archive contains zero entries".to_owned(),
        ));
    }
    if entry_count > MAX_ARCHIVE_ENTRIES {
        return Err(UpdaterError::InvalidZip(format!(
            "archive contains {entry_count} entries (exceeds safety limit {MAX_ARCHIVE_ENTRIES})"
        )));
    }

    // Pass 1: Validate every path (`enclosed_name()` rejects `..`, absolute paths, prefixes) and
    // detect whether all entries sit beneath a single common top-level wrapper directory.
    let mut sanitized_paths: Vec<PathBuf> = Vec::with_capacity(entry_count);
    let mut common_root: Option<String> = None;
    let mut all_under_common_root = true;

    for i in 0..entry_count {
        let entry = archive
            .by_index(i)
            .map_err(|e| UpdaterError::InvalidZip(e.to_string()))?;
        let enclosed = entry.enclosed_name().ok_or_else(|| {
            UpdaterError::InvalidZip(format!("unsafe path rejected in archive: {:?}", entry.name()))
        })?;

        let mut comps = enclosed.components();
        let first = comps.next();
        let has_second = comps.next().is_some();

        match first {
            Some(Component::Normal(seg)) => {
                if !has_second && !entry.is_dir() {
                    // Top-level regular file directly inside archive root -> flat layout.
                    all_under_common_root = false;
                } else if all_under_common_root {
                    let seg_str = seg.to_string_lossy().into_owned();
                    match &common_root {
                        None => common_root = Some(seg_str),
                        Some(prev) if prev == &seg_str => {}
                        Some(_) => all_under_common_root = false,
                    }
                }
            }
            None => {}
            _ => {
                return Err(UpdaterError::InvalidZip(format!(
                    "unsafe path component in archive: {:?}",
                    entry.name()
                )));
            }
        }

        sanitized_paths.push(enclosed);
    }

    let strip_root = if all_under_common_root {
        common_root
    } else {
        None
    };

    fs::create_dir_all(dest_dir).map_err(|source| UpdaterError::Io {
        path: dest_dir.to_path_buf(),
        source,
    })?;

    // Pass 2: Extract entries while enforcing cumulative decompressed byte cap.
    let mut total_written: u64 = 0;

    for (i, enclosed) in sanitized_paths.iter().enumerate() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| UpdaterError::InvalidZip(e.to_string()))?;

        let rel_path: PathBuf = if let Some(ref root) = strip_root {
            match enclosed.strip_prefix(root) {
                Ok(rest) => rest.to_path_buf(),
                Err(_) => enclosed.clone(),
            }
        } else {
            enclosed.clone()
        };

        if rel_path.as_os_str().is_empty() {
            continue;
        }

        let out_path = dest_dir.join(&rel_path);
        if entry.is_dir() {
            fs::create_dir_all(&out_path).map_err(|source| UpdaterError::Io {
                path: out_path,
                source,
            })?;
            continue;
        }

        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|source| UpdaterError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }

        let mut out_file = File::create(&out_path).map_err(|source| UpdaterError::Io {
            path: out_path.clone(),
            source,
        })?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            let n = io::Read::read(&mut entry, &mut buf).map_err(|e| {
                UpdaterError::InvalidZip(format!("deflate read error in {}: {e}", entry.name()))
            })?;
            if n == 0 {
                break;
            }
            total_written = total_written.saturating_add(n as u64);
            if total_written > MAX_EXTRACTED_ARCHIVE_BYTES {
                return Err(UpdaterError::InvalidZip(
                    "extracted archive exceeds maximum allowed size".to_owned(),
                ));
            }
            out_file
                .write_all(&buf[..n])
                .map_err(|source| UpdaterError::Io {
                    path: out_path.clone(),
                    source,
                })?;
        }
    }

    Ok(())
}

/// Verifies that the extracted update directory contains `lyricsync-setup.exe`,
/// `lyricsync-agent.exe`, `lyricsync-worker.exe`, and `spicetify-app/`.
pub fn verify_extracted_payload(unpacked_dir: &Path) -> Result<VerifiedUpdatePayload, UpdaterError> {
    let find_bin = |name: &str| -> Option<PathBuf> {
        let flat = unpacked_dir.join(name);
        if flat.is_file() {
            return Some(flat);
        }
        let nested = unpacked_dir.join("bin").join(name);
        if nested.is_file() {
            return Some(nested);
        }
        None
    };

    let setup_exe = find_bin("lyricsync-setup.exe")
        .ok_or_else(|| UpdaterError::MissingPayloadItem("lyricsync-setup.exe".to_owned()))?;
    let agent_exe = find_bin("lyricsync-agent.exe")
        .ok_or_else(|| UpdaterError::MissingPayloadItem("lyricsync-agent.exe".to_owned()))?;
    let worker_exe = find_bin("lyricsync-worker.exe")
        .ok_or_else(|| UpdaterError::MissingPayloadItem("lyricsync-worker.exe".to_owned()))?;

    let spicetify_app_dir = unpacked_dir.join("spicetify-app");
    if !spicetify_app_dir.is_dir() {
        return Err(UpdaterError::MissingPayloadItem(
            "spicetify-app/".to_owned(),
        ));
    }
    for required_ui in ["manifest.json", "index.js", "style.css", "sidebar-card.js"] {
        if !spicetify_app_dir.join(required_ui).is_file() {
            return Err(UpdaterError::MissingPayloadItem(format!(
                "spicetify-app/{required_ui}"
            )));
        }
    }

    Ok(VerifiedUpdatePayload {
        unpacked_dir: unpacked_dir.to_path_buf(),
        setup_exe,
        agent_exe,
        worker_exe,
        spicetify_app_dir,
    })
}

/// Spawns `cache\staging\unpacked\lyricsync-setup.exe --update --source "<unpacked>" --wait-pid <pid>`
/// as a detached headless process (zero console window, no UAC).
pub fn spawn_detached_setup_update(
    setup_exe: &Path,
    unpacked_dir: &Path,
    wait_pid: u32,
) -> Result<(), UpdaterError> {
    let mut cmd = Command::new(setup_exe);
    cmd.arg("--update")
        .arg("--source")
        .arg(unpacked_dir)
        .arg("--wait-pid")
        .arg(wait_pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // Keep child CWD outside `cache\staging` so the directory handle isn't held unnecessarily.
    if let Some(install_root) = unpacked_dir
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        && install_root.is_dir()
    {
        cmd.current_dir(install_root);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    cmd.spawn().map_err(|source| UpdaterError::Io {
        path: setup_exe.to_path_buf(),
        source,
    })?;

    Ok(())
}

/// Checks whether any `lyricsync-setup.exe` process (or any process executing from `staging_dir`)
/// is currently alive, ensuring startup cleanup never deletes an active updater's files.
#[must_use]
pub fn is_active_setup_update_process_running(staging_dir: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        };

        let self_pid = std::process::id();
        let staging_norm = staging_dir
            .to_string_lossy()
            .replace('/', "\\")
            .to_ascii_lowercase();

        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snap.is_null() || snap == INVALID_HANDLE_VALUE {
            return false;
        }

        let mut found = false;
        let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

        if unsafe { Process32FirstW(snap, &mut entry) } != 0 {
            loop {
                let pid = entry.th32ProcessID;
                if pid != 0 && pid != self_pid {
                    let end = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let exe_name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                    if exe_name.eq_ignore_ascii_case("lyricsync-setup.exe") {
                        found = true;
                        break;
                    }

                    // Also check if any process is executing directly from inside `staging_dir`.
                    if !staging_norm.is_empty() {
                        let handle =
                            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
                        if !handle.is_null() {
                            let mut buf = vec![0u16; 1024];
                            let mut len = buf.len() as u32;
                            let ok = unsafe {
                                QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len)
                            };
                            unsafe {
                                CloseHandle(handle);
                            }
                            if ok != 0 && len > 0 {
                                buf.truncate(len as usize);
                                let full_norm = String::from_utf16_lossy(&buf)
                                    .replace('/', "\\")
                                    .to_ascii_lowercase();
                                if full_norm.starts_with(&staging_norm) {
                                    found = true;
                                    break;
                                }
                            }
                        }
                    }
                }

                if unsafe { Process32NextW(snap, &mut entry) } == 0 {
                    break;
                }
            }
        }

        unsafe {
            CloseHandle(snap);
        }
        found
    }

    #[cfg(not(windows))]
    {
        let _ = staging_dir;
        false
    }
}

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, Ordering};

    use lyricsync_core::sha256_hex_bytes;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use super::*;

    fn build_release_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut cursor);
            let opts =
                SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for &(name, data) in entries {
                writer.start_file(name, opts).unwrap();
                writer.write_all(data).unwrap();
            }
            writer.finish().unwrap();
        }
        cursor.into_inner()
    }

    async fn spawn_mock_release_server(
        manifest_json: String,
        zip_bytes: Vec<u8>,
    ) -> (String, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_url = format!("http://{addr}/update.json");
        let zip_url = format!("http://{addr}/release.zip");

        let manifest_body = manifest_json.replace("__ZIP_URL__", &zip_url);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let m_body = manifest_body.clone();
                let z_body = zip_bytes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    if first.starts_with("GET /update.json") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            m_body.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(m_body.as_bytes()).await;
                    } else if first.starts_with("GET /release.zip") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            z_body.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&z_body).await;
                    } else {
                        let _ = sock
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                });
            }
        });

        (manifest_url, zip_url)
    }

    #[tokio::test]
    async fn check_and_start_update_downloads_verifies_extracts_and_launches_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        paths.ensure_dirs().unwrap();

        let zip_bytes = build_release_zip(&[
            ("lyricsync-setup.exe", b"NEW_SETUP_EXE"),
            ("lyricsync-agent.exe", b"NEW_AGENT_EXE"),
            ("lyricsync-worker.exe", b"NEW_WORKER_EXE"),
            ("spicetify-app/manifest.json", b"{\"name\":\"LyricSync\"}"),
            ("spicetify-app/index.js", b"// updated ui"),
            ("spicetify-app/style.css", b"/* updated css */"),
            (
                "spicetify-app/sidebar-card.js",
                b"const T = \"__LYRICSYNC_TOKEN_PLACEHOLDER__\";",
            ),
            ("LICENSE", b"MIT"),
            ("README.md", b"# LyricSync"),
        ]);
        let sha = sha256_hex_bytes(&zip_bytes);

        let manifest_template = serde_json::json!({
            "version": "0.2.0",
            "tag": "v0.2.0",
            "published_at": "2026-12-14T15:00:00Z",
            "notes": "Auto-updater release",
            "download_url": "__ZIP_URL__",
            "sha256": sha,
            "size_bytes": zip_bytes.len()
        })
        .to_string();

        let (manifest_url, _) = spawn_mock_release_server(manifest_template, zip_bytes).await;
        let launched = Arc::new(Mutex::new(None::<(PathBuf, PathBuf, u32)>));
        let launched_ref = Arc::clone(&launched);
        let shutdown_called = Arc::new(AtomicBool::new(false));
        let shutdown_ref = Arc::clone(&shutdown_called);

        let diag = Arc::new(DiagnosticBuffer::new());
        let updater = UpdateManager::with_config(
            paths.clone(),
            manifest_url,
            "0.1.0".to_owned(),
            None,
            diag,
            Arc::new(move |setup_exe, unpacked_dir, pid| {
                *launched_ref.lock().unwrap() =
                    Some((setup_exe.to_path_buf(), unpacked_dir.to_path_buf(), pid));
                Ok(())
            }),
        )
        .unwrap();
        updater.set_shutdown_callback(Arc::new(move || {
            shutdown_ref.store(true, Ordering::SeqCst);
        }));

        // 1. Background check detects 0.2.0 without downloading anything.
        let found = updater.check_for_update(false).await.unwrap();
        assert_eq!(found.as_ref().map(|m| m.version.as_str()), Some("0.2.0"));
        assert!(!paths.staging_dir().exists());

        let (avail, st) = updater.health_snapshot();
        assert_eq!(avail.as_ref().map(|a| a.version.as_str()), Some("0.2.0"));
        assert_eq!(st, UpdateStatus::Idle);

        // 2. Explicit user-triggered start_update downloads, verifies SHA-256, extracts, and launches.
        let verified = updater.start_update().await.unwrap();
        assert_eq!(
            fs::read(&verified.setup_exe).unwrap(),
            b"NEW_SETUP_EXE"
        );
        assert_eq!(
            fs::read(&verified.agent_exe).unwrap(),
            b"NEW_AGENT_EXE"
        );
        assert_eq!(
            fs::read(&verified.worker_exe).unwrap(),
            b"NEW_WORKER_EXE"
        );
        assert!(verified.spicetify_app_dir.join("index.js").is_file());
        assert!(
            !paths.staging_dir().join("release.zip").exists(),
            "staging archive must be removed after extraction"
        );

        let launch_args = launched.lock().unwrap().clone().expect("launcher called");
        assert_eq!(launch_args.0, verified.setup_exe);
        assert_eq!(launch_args.1, verified.unpacked_dir);
        assert_eq!(launch_args.2, std::process::id());
        assert!(shutdown_called.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn tampered_zip_aborts_and_deletes_staging_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        paths.ensure_dirs().unwrap();

        let zip_bytes = build_release_zip(&[("lyricsync-setup.exe", b"TAMPERED")]);
        let wrong_sha = "f".repeat(64);
        let manifest_template = serde_json::json!({
            "version": "0.2.0",
            "tag": "v0.2.0",
            "published_at": "2026-12-14T15:00:00Z",
            "notes": "Tampered test",
            "download_url": "__ZIP_URL__",
            "sha256": wrong_sha,
            "size_bytes": zip_bytes.len()
        })
        .to_string();

        let (manifest_url, _) = spawn_mock_release_server(manifest_template, zip_bytes).await;
        let diag = Arc::new(DiagnosticBuffer::new());
        let updater = UpdateManager::with_config(
            paths.clone(),
            manifest_url,
            "0.1.0".to_owned(),
            None,
            diag,
            Arc::new(|_, _, _| panic!("launcher must NEVER run on SHA-256 mismatch")),
        )
        .unwrap();

        let err = updater.start_update().await.unwrap_err();
        assert!(matches!(err, UpdaterError::Download(AssetError::Sha256Mismatch { .. })));
        assert!(
            !paths.staging_dir().exists(),
            "staging directory must be deleted on tamper/mismatch"
        );
        let (_, st) = updater.health_snapshot();
        assert!(matches!(st, UpdateStatus::Error { .. }));
    }

    #[test]
    fn startup_hygiene_sweeps_leftover_staging_directory_without_touching_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        paths.ensure_dirs().unwrap();

        let leftover = paths.staging_dir().join("unpacked");
        fs::create_dir_all(&leftover).unwrap();
        fs::write(leftover.join("lyricsync-setup.exe"), b"old-staged-setup").unwrap();
        let model_file = paths.models_dir().join("model_q4.onnx");
        fs::write(&model_file, b"precious-model").unwrap();

        let diag = Arc::new(DiagnosticBuffer::new());
        let updater = UpdateManager::new(paths.clone(), diag).unwrap();
        assert!(updater.sweep_staging_dir_if_idle());
        assert!(!paths.staging_dir().exists());
        assert_eq!(fs::read(&model_file).unwrap(), b"precious-model");
    }

    #[test]
    fn zip_slip_entry_is_rejected_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let zip_bytes = build_release_zip(&[("../escape.exe", b"evil")]);
        let zip_path = tmp.path().join("bad.zip");
        fs::write(&zip_path, &zip_bytes).unwrap();
        let dest = tmp.path().join("unpacked");

        let err = extract_release_zip_safely(&zip_path, &dest).unwrap_err();
        assert!(matches!(err, UpdaterError::InvalidZip(_)));
        assert!(!tmp.path().join("escape.exe").exists());
    }
}
