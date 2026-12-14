//! Single-task sync orchestrator, session negative cache (capped at 500 entries), Windows Job
//! Object worker supervision, warm 3-minute TTL Pass 1 aligner lifecycle, and parent-owned
//! `CreateFileMapping` Pass 2 (`htdemucs` -> `aligner`) zero-disk shared memory ownership.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lyricsync_audio::{
    AudioDownloader, AudioDownloaderConfig, DecodedPcm, DownloadedAudio, MAX_AUDIO_BYTES,
    PASS1_SAMPLE_RATE, PASS2_SAMPLE_RATE, decode_for_pass1, decode_for_pass2, decode_to_target,
    load_local_audio, load_local_audio_with_limits,
};
use lyricsync_core::{
    ConfidenceGateInput, LrclibClient, LrclibError, LrclibPublishStatus, LyricsAttribution,
    LyricsDocument, LyricsSource, NewLyricsCacheEntry, PublishReceipt, RuntimePaths,
    SyncJobStatus, SyncMode, SyncedLine, SyncedWord, TrackMetadata, parse_lyricsfile_yaml,
    should_auto_publish, to_lrc, to_lyricsfile_yaml,
};
use lyricsync_text::{
    FetchProvider, FetchRequest, FetchResult, LyricsFetcher, LyricsQualityTier,
    MissingDictionaryPolicy, MultiProviderConfig, MultiProviderResolver, RomanizeError, Romanizer,
    RomanizerConfig, SpotifyLyricsInput, parse_spotify_input,
};
use lyricsync_worker::aligner::AlignerModelVariant;
use lyricsync_worker::ipc::{DEFAULT_IDLE_TTL_SECS, WorkerRequest, WorkerResponse};
use lyricsync_worker::shm::{
    SHM_HEADER_VERSION, ShmPcmHeader, ShmPcmLayout, ShmPcmStage,
};
use lyricsync_worker::viterbi::AlignmentOutput;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::assets::AssetManager;
use crate::diag::DiagnosticBuffer;
use crate::settings::AgentStorage;
use crate::win_util::{
    SecureNamedShm, WorkerJobObject, generate_shm_name, random_hex, total_physical_memory_bytes,
};

/// Maximum entries retained in the session-scoped in-memory negative cache.
pub const MAX_NEGATIVE_CACHE_ENTRIES: usize = 500;

/// Maximum externally resolved synced lyrics kept in the bounded in-memory RAM LRU cache.
pub const MAX_RESOLVE_RAM_CACHE_ENTRIES: usize = 128;

/// TTL for externally resolved synced lyrics held in RAM (15 minutes).
pub const RESOLVE_RAM_CACHE_TTL: Duration = Duration::from_secs(15 * 60);

/// Maximum static lyric payloads cached in RAM between `/resolve` and `/sync`.
const MAX_RESOLVED_STATIC_CACHE_ENTRIES: usize = 64;

/// Maximum per-track LRCLIB publish status entries tracked in RAM.
const MAX_PUBLISH_STATUS_ENTRIES: usize = 256;

/// Soft duration limit for automatic syncs (`12 minutes = 720,000 ms`).
/// Manual syncs (`trigger == "manual"`) bypass this soft limit.
pub const AUTO_SYNC_MAX_DURATION_MS: u64 = 12 * 60 * 1000;

/// Upper duration safety ceiling for explicit manual syncs (60 minutes).
const MANUAL_SYNC_MAX_DURATION_SECS: f64 = 60.0 * 60.0;

/// Idle TTL for the warm Pass 1 aligner worker subprocess (`3 minutes = 180 seconds`).
pub const WORKER_IDLE_TTL: Duration = Duration::from_secs(DEFAULT_IDLE_TTL_SECS);

/// Trigger origin for `POST /sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncTrigger {
    Auto,
    #[default]
    Manual,
}

/// Reason a Spotify track URI was recorded in the session-scoped in-memory negative cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NegativeCacheReason {
    Instrumental,
    DownloadFailed,
    LyricsNotFound,
    UserCancelled,
    AlignmentFailed,
}

impl NegativeCacheReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Instrumental => "instrumental",
            Self::DownloadFailed => "download_failed",
            Self::LyricsNotFound => "lyrics_not_found",
            Self::UserCancelled => "user_cancelled",
            Self::AlignmentFailed => "alignment_failed",
        }
    }
}

/// Session-scoped in-memory negative cache strictly capped at [`MAX_NEGATIVE_CACHE_ENTRIES`] (500).
///
/// Prevents auto-sync from repeatedly burning CPU when the user loops an instrumental, failed,
/// unfound, or manually cancelled track.
#[derive(Debug)]
pub struct NegativeCache {
    capacity: usize,
    order: VecDeque<String>,
    entries: HashMap<String, NegativeCacheReason>,
}

impl Default for NegativeCache {
    fn default() -> Self {
        Self::new(MAX_NEGATIVE_CACHE_ENTRIES)
    }
}

impl NegativeCache {
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::with_capacity(capacity.min(MAX_NEGATIVE_CACHE_ENTRIES)),
            entries: HashMap::with_capacity(capacity.min(MAX_NEGATIVE_CACHE_ENTRIES)),
        }
    }

    /// Inserts or updates a track URI's skip reason, evicting the oldest entry if at capacity.
    pub fn insert(&mut self, track_uri: impl Into<String>, reason: NegativeCacheReason) {
        let uri = track_uri.into();
        if let Some(existing) = self.entries.get_mut(&uri) {
            *existing = reason;
            return;
        }
        while self.entries.len() >= self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(uri.clone());
        self.entries.insert(uri, reason);
    }

    /// Looks up whether `track_uri` is currently skipped for auto-sync in this session.
    #[must_use]
    pub fn get(&self, track_uri: &str) -> Option<NegativeCacheReason> {
        self.entries.get(track_uri).copied()
    }

    /// Removes `track_uri` from the negative cache (e.g. when user triggers a manual sync).
    pub fn remove(&mut self, track_uri: &str) -> bool {
        if self.entries.remove(track_uri).is_some() {
            if let Some(pos) = self.order.iter().position(|u| u == track_uri) {
                self.order.remove(pos);
            }
            true
        } else {
            false
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Request payload accepted by `POST /resolve`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveRequest {
    pub track: TrackMetadata,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub spotify_lyrics: Option<SpotifyLyricsInput>,
}

/// Resolution outcome returned by `POST /resolve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveStatus {
    Synced,
    Static,
    Instrumental,
    NotFound,
}

/// Response payload returned by `POST /resolve`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolveResponse {
    pub status: ResolveStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<LyricsDocument>,
    pub offset_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_skipped_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    #[serde(default)]
    pub from_local_cache: bool,
    #[serde(default)]
    pub published_to_lrclib: bool,
    #[serde(default)]
    pub lrclib_publish_status: LrclibPublishStatus,
    #[serde(default)]
    pub instrumental: bool,
}

/// Request payload accepted by `POST /sync`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncRequest {
    #[serde(default)]
    pub trigger: SyncTrigger,
    pub track: TrackMetadata,
    #[serde(default, alias = "unsynced_lyrics")]
    pub spotify_unsynced_lyrics: Option<String>,
    /// Pre-resolved static lyrics returned by `POST /resolve` so `POST /sync` aligns directly
    /// without re-fetching external providers.
    #[serde(default)]
    pub resolved_static_lyrics: Option<String>,
    /// Source provenance of `resolved_static_lyrics` (defaults to `External`).
    #[serde(default)]
    pub resolved_static_source: Option<LyricsSource>,
    #[serde(default)]
    pub user_lyrics: Option<String>,
    #[serde(default)]
    pub force_pass2: bool,
    #[serde(default)]
    pub ignore_instrumental: bool,
    #[serde(default)]
    pub local_audio_path: Option<PathBuf>,
    #[serde(default)]
    pub lang_hint: Option<String>,
}

/// Request payload accepted by `POST /confirm`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfirmRequest {
    pub job_id: String,
    #[serde(default)]
    pub confirmed: bool,
    #[serde(default)]
    pub user_lyrics: Option<String>,
    #[serde(default)]
    pub local_audio_path: Option<PathBuf>,
}

/// Request payload accepted by `POST /cancel`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CancelRequest {
    #[serde(default)]
    pub job_id: Option<String>,
    #[serde(default, alias = "uri", alias = "spotify_uri")]
    pub track_uri: Option<String>,
    #[serde(default)]
    pub user_initiated: bool,
}

/// Polling state machine wire-compatible with [`SyncJobStatus`] plus `needs_confirmation` and
/// `skipped` states for the Spicetify inline prompt and graceful auto-sync skipping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum PollJobStatus {
    Idle,
    Skipped { reason: String },
    DownloadingModel { progress: f32 },
    FetchingLyrics,
    NeedsConfirmation,
    FetchingAudio,
    AligningPass1,
    SeparatingVocals,
    AligningPass2,
    Ready,
    NeedsLyricsInput,
    Error { message: String },
}

impl From<SyncJobStatus> for PollJobStatus {
    fn from(value: SyncJobStatus) -> Self {
        match value {
            SyncJobStatus::Idle => Self::Idle,
            SyncJobStatus::DownloadingModel { progress } => Self::DownloadingModel { progress },
            SyncJobStatus::FetchingLyrics => Self::FetchingLyrics,
            SyncJobStatus::FetchingAudio => Self::FetchingAudio,
            SyncJobStatus::AligningPass1 => Self::AligningPass1,
            SyncJobStatus::SeparatingVocals => Self::SeparatingVocals,
            SyncJobStatus::AligningPass2 => Self::AligningPass2,
            SyncJobStatus::Ready => Self::Ready,
            SyncJobStatus::NeedsLyricsInput => Self::NeedsLyricsInput,
            SyncJobStatus::Error { message } => Self::Error { message },
        }
    }
}

impl PollJobStatus {
    /// Coarse progress percentage (`0.0..=100.0`) suitable for rendering a smooth progress bar.
    #[must_use]
    pub fn progress_pct(&self) -> f32 {
        match self {
            Self::Idle | Self::Skipped { .. } => 0.0,
            Self::FetchingLyrics => 10.0,
            Self::NeedsConfirmation | Self::NeedsLyricsInput => 15.0,
            Self::DownloadingModel { progress } => {
                let p = if progress.is_finite() {
                    progress.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                (p * 100.0).round()
            }
            Self::FetchingAudio => 30.0,
            Self::AligningPass1 => 65.0,
            Self::SeparatingVocals => 78.0,
            Self::AligningPass2 => 90.0,
            Self::Ready => 100.0,
            Self::Error { .. } => 0.0,
        }
    }

    #[must_use]
    pub fn is_active_work(&self) -> bool {
        matches!(
            self,
            Self::DownloadingModel { .. }
                | Self::FetchingLyrics
                | Self::FetchingAudio
                | Self::AligningPass1
                | Self::SeparatingVocals
                | Self::AligningPass2
        )
    }
}

/// Preview metadata returned when fuzzy/ambiguous lyrics require inline user confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfirmationPreview {
    pub preview_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<FetchProvider>,
}

/// Response returned by `POST /sync`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartSyncResponse {
    pub accepted: bool,
    pub skipped: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    pub track_uri: String,
    pub status: PollJobStatus,
}

/// Lightweight polling response returned by `GET /status?job_id=...`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobStatusResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_uri: Option<String>,
    pub status: PollJobStatus,
    pub progress_pct: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmation_preview: Option<ConfirmationPreview>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<LyricsDocument>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    pub published_to_lrclib: bool,
    #[serde(default)]
    pub lrclib_publish_status: LrclibPublishStatus,
    pub auto_publish_held: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auto_publish_reasons: Vec<String>,
}

/// Response returned by `POST /cancel`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelResponse {
    pub ok: bool,
    pub cancelled: bool,
    pub added_to_negative_cache: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_uri: Option<String>,
}

/// Tray status line snapshot emitted whenever the orchestrator starts or finishes a job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrayStatus {
    Idle,
    Syncing {
        artist: String,
        track: String,
        trigger: SyncTrigger,
    },
}

impl TrayStatus {
    /// Formats the exact minimal tray menu status line (`Idle` / `Auto-Syncing: <Artist - Track>`).
    #[must_use]
    pub fn menu_label(&self) -> String {
        match self {
            Self::Idle => "Idle".to_owned(),
            Self::Syncing {
                artist,
                track,
                trigger,
            } => {
                let prefix = match trigger {
                    SyncTrigger::Auto => "Auto-Syncing",
                    SyncTrigger::Manual => "Syncing",
                };
                format!("{prefix}: {artist} - {track}")
            }
        }
    }
}

/// Errors returned by orchestrator control operations (`POST /sync`, `/confirm`, `/publish`).
#[derive(Debug, Error)]
pub enum OrchestratorError {
    #[error("invalid Spotify track URI: {0:?}")]
    InvalidTrackUri(String),

    #[error("unknown or expired job_id: {0:?}")]
    JobNotFound(String),

    #[error("job {0:?} is not awaiting confirmation or lyrics input")]
    JobNotAwaitingInput(String),

    #[error("no synchronized lyrics found for {0:?} to publish")]
    LyricsNotFoundForPublish(String),

    #[error("LRCLIB publish error: {0}")]
    PublishFailed(#[from] lyricsync_core::LrclibError),

    #[error("storage error: {0}")]
    Storage(#[from] crate::settings::StorageError),

    #[error("failed to parse cached Lyricsfile YAML: {0}")]
    InvalidCachedLyrics(String),
}

/// Configuration for [`SyncOrchestrator`].
#[derive(Debug, Clone)]
pub struct OrchestratorConfig {
    /// Optional explicit path to `lyricsync-worker.exe` (otherwise auto-discovered).
    pub worker_exe: Option<PathBuf>,
    /// Optional override for detected system RAM in bytes (defaults to `GlobalMemoryStatusEx`).
    pub total_ram_override_bytes: Option<u64>,
    /// Idle TTL before the warm Pass 1 aligner worker terminates (default: 3 minutes).
    pub worker_idle_ttl: Duration,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            worker_exe: None,
            total_ram_override_bytes: None,
            worker_idle_ttl: WORKER_IDLE_TTL,
        }
    }
}

/// Callback invoked whenever the orchestrator's tray status changes.
pub type TrayStatusCallback = Arc<dyn Fn(TrayStatus) + Send + Sync>;

#[derive(Debug, Clone)]
struct PendingConfirmation {
    full_text: String,
    source: LyricsSource,
}

#[derive(Debug, Clone)]
struct JobRecord {
    job_id: String,
    request: SyncRequest,
    status: PollJobStatus,
    confirmation_preview: Option<ConfirmationPreview>,
    pending_confirmation: Option<PendingConfirmation>,
    document: Option<LyricsDocument>,
    source_label: Option<String>,
    published_to_lrclib: bool,
    lrclib_publish_status: LrclibPublishStatus,
    auto_publish_held: bool,
    auto_publish_reasons: Vec<String>,
}

impl JobRecord {
    fn to_status_response(&self) -> JobStatusResponse {
        JobStatusResponse {
            job_id: Some(self.job_id.clone()),
            track_uri: Some(self.request.track.spotify_uri.clone()),
            status: self.status.clone(),
            progress_pct: self.status.progress_pct(),
            confirmation_preview: self.confirmation_preview.clone(),
            document: self.document.clone(),
            source_label: self.source_label.clone(),
            published_to_lrclib: self.published_to_lrclib,
            lrclib_publish_status: self.lrclib_publish_status.clone(),
            auto_publish_held: self.auto_publish_held,
            auto_publish_reasons: self.auto_publish_reasons.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct ResolveRamEntry {
    document: LyricsDocument,
    quality: LyricsQualityTier,
    provider: String,
    cached_at: Instant,
}

#[derive(Debug, Default)]
struct ResolveRamCache {
    order: VecDeque<String>,
    entries: HashMap<String, ResolveRamEntry>,
}

impl ResolveRamCache {
    fn get(&mut self, uri: &str) -> Option<ResolveRamEntry> {
        let expired = self
            .entries
            .get(uri)
            .is_some_and(|e| e.cached_at.elapsed() >= RESOLVE_RAM_CACHE_TTL);
        if expired {
            self.remove(uri);
            return None;
        }
        let entry = self.entries.get(uri)?.clone();
        // Bump LRU recency.
        if let Some(pos) = self.order.iter().position(|u| u == uri) {
            self.order.remove(pos);
        }
        self.order.push_back(uri.to_owned());
        Some(entry)
    }

    fn insert(&mut self, uri: String, entry: ResolveRamEntry) {
        if self.entries.contains_key(&uri) {
            if let Some(pos) = self.order.iter().position(|u| u == &uri) {
                self.order.remove(pos);
            }
            self.order.push_back(uri.clone());
            self.entries.insert(uri, entry);
            return;
        }
        while self.entries.len() >= MAX_RESOLVE_RAM_CACHE_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(uri.clone());
        self.entries.insert(uri, entry);
    }

    fn remove(&mut self, uri: &str) {
        if self.entries.remove(uri).is_some()
            && let Some(pos) = self.order.iter().position(|u| u == uri)
        {
            self.order.remove(pos);
        }
    }

    fn update_offset(&mut self, uri: &str, offset_ms: i64) {
        if let Some(entry) = self.entries.get_mut(uri) {
            entry.document.offset_ms = offset_ms;
        }
    }
}

#[derive(Debug, Default)]
struct ResolvedStaticCache {
    order: VecDeque<String>,
    entries: HashMap<String, (String, LyricsSource)>,
}

impl ResolvedStaticCache {
    fn get(&self, uri: &str) -> Option<(String, LyricsSource)> {
        self.entries.get(uri).cloned()
    }

    fn insert(&mut self, uri: String, text: String, source: LyricsSource) {
        if let Some(existing) = self.entries.get_mut(&uri) {
            *existing = (text, source);
            return;
        }
        while self.entries.len() >= MAX_RESOLVED_STATIC_CACHE_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(uri.clone());
        self.entries.insert(uri, (text, source));
    }

    fn remove(&mut self, uri: &str) {
        if self.entries.remove(uri).is_some()
            && let Some(pos) = self.order.iter().position(|u| u == uri)
        {
            self.order.remove(pos);
        }
    }
}

#[derive(Debug, Default)]
struct PublishStatusCache {
    order: VecDeque<String>,
    entries: HashMap<String, LrclibPublishStatus>,
}

impl PublishStatusCache {
    fn get(&self, uri: &str) -> Option<LrclibPublishStatus> {
        self.entries.get(uri).cloned()
    }

    fn insert(&mut self, uri: String, status: LrclibPublishStatus) {
        if let Some(existing) = self.entries.get_mut(&uri) {
            *existing = status;
            return;
        }
        while self.entries.len() >= MAX_PUBLISH_STATUS_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(uri.clone());
        self.entries.insert(uri, status);
    }

    fn remove(&mut self, uri: &str) {
        if self.entries.remove(uri).is_some()
            && let Some(pos) = self.order.iter().position(|u| u == uri)
        {
            self.order.remove(pos);
        }
    }
}

struct OrchestratorInner {
    current_job: Option<JobRecord>,
    negative_cache: NegativeCache,
    resolve_ram_cache: ResolveRamCache,
    resolved_static_cache: ResolvedStaticCache,
    publish_statuses: PublishStatusCache,
    active_cancel: Option<Arc<AtomicBool>>,
    active_task: Option<tokio::task::JoinHandle<()>>,
    /// Active Pass 2 (`htdemucs`) worker Job Object — terminated immediately on `/cancel` or track change.
    active_pass2_job: Option<Arc<WorkerJobObject>>,
    /// Active busy Pass 1 aligner worker Job Object — terminated immediately if cancelled mid-inference.
    active_aligner_job: Option<Arc<WorkerJobObject>>,
    tray_status: TrayStatus,
}

/// Running warm Pass 1 `lyricsync-worker.exe ipc` subprocess kept alive for 3 minutes TTL.
struct WarmAlignerWorker {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    job_object: Arc<WorkerJobObject>,
    last_used: Instant,
}

impl WarmAlignerWorker {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn shutdown(mut self) {
        let req = WorkerRequest::Shutdown { id: None };
        if let Ok(line) = serde_json::to_string(&req) {
            let _ = writeln!(self.stdin, "{line}");
            let _ = self.stdin.flush();
        }
        drop(self.stdin);
        let _ = self.job_object.terminate(0);
        let _ = self.child.wait();
    }
}

/// Core single-task sync orchestrator supervising worker subprocesses and shared memory.
pub struct SyncOrchestrator {
    paths: RuntimePaths,
    config: OrchestratorConfig,
    storage: Arc<Mutex<AgentStorage>>,
    assets: Arc<AssetManager>,
    fetcher: Arc<LyricsFetcher>,
    resolver: Arc<MultiProviderResolver>,
    lrclib: Arc<LrclibClient>,
    audio_downloader: Arc<AudioDownloader>,
    diag: Arc<DiagnosticBuffer>,
    inner: Mutex<OrchestratorInner>,
    warm_worker: tokio::sync::Mutex<Option<WarmAlignerWorker>>,
    tray_callback: Mutex<Option<TrayStatusCallback>>,
}

impl SyncOrchestrator {
    /// Constructs a [`SyncOrchestrator`] with production clients and defaults.
    pub fn new(
        paths: RuntimePaths,
        storage: Arc<Mutex<AgentStorage>>,
        assets: Arc<AssetManager>,
        diag: Arc<DiagnosticBuffer>,
        config: OrchestratorConfig,
    ) -> Result<Arc<Self>, String> {
        let fetcher = LyricsFetcher::new().map_err(|e| format!("LyricsFetcher init: {e}"))?;
        let resolver =
            MultiProviderResolver::new().map_err(|e| format!("MultiProviderResolver init: {e}"))?;
        let lrclib = LrclibClient::new().map_err(|e| format!("LrclibClient init: {e}"))?;
        let audio_downloader =
            AudioDownloader::new(AudioDownloaderConfig::from_runtime_paths(&paths))
                .map_err(|e| format!("AudioDownloader init: {e}"))?;

        Ok(Self::with_dependencies_and_resolver(
            paths,
            storage,
            assets,
            Arc::new(fetcher),
            Arc::new(resolver),
            Arc::new(lrclib),
            Arc::new(audio_downloader),
            diag,
            config,
        ))
    }

    /// Constructs a [`SyncOrchestrator`] with explicit injectable clients and an offline resolver
    /// (ideal for deterministic tests that do not exercise external multi-provider HTTP).
    #[allow(clippy::too_many_arguments)]
    pub fn with_dependencies(
        paths: RuntimePaths,
        storage: Arc<Mutex<AgentStorage>>,
        assets: Arc<AssetManager>,
        fetcher: Arc<LyricsFetcher>,
        lrclib: Arc<LrclibClient>,
        audio_downloader: Arc<AudioDownloader>,
        diag: Arc<DiagnosticBuffer>,
        config: OrchestratorConfig,
    ) -> Arc<Self> {
        let resolver = Arc::new(
            MultiProviderResolver::with_config(None, MultiProviderConfig::disabled())
                .expect("offline resolver init"),
        );
        Self::with_dependencies_and_resolver(
            paths,
            storage,
            assets,
            fetcher,
            resolver,
            lrclib,
            audio_downloader,
            diag,
            config,
        )
    }

    /// Constructs a [`SyncOrchestrator`] with explicit injectable clients including [`MultiProviderResolver`].
    #[allow(clippy::too_many_arguments)]
    pub fn with_dependencies_and_resolver(
        paths: RuntimePaths,
        storage: Arc<Mutex<AgentStorage>>,
        assets: Arc<AssetManager>,
        fetcher: Arc<LyricsFetcher>,
        resolver: Arc<MultiProviderResolver>,
        lrclib: Arc<LrclibClient>,
        audio_downloader: Arc<AudioDownloader>,
        diag: Arc<DiagnosticBuffer>,
        config: OrchestratorConfig,
    ) -> Arc<Self> {
        Arc::new(Self {
            paths,
            config,
            storage,
            assets,
            fetcher,
            resolver,
            lrclib,
            audio_downloader,
            diag,
            inner: Mutex::new(OrchestratorInner {
                current_job: None,
                negative_cache: NegativeCache::default(),
                resolve_ram_cache: ResolveRamCache::default(),
                resolved_static_cache: ResolvedStaticCache::default(),
                publish_statuses: PublishStatusCache::default(),
                active_cancel: None,
                active_task: None,
                active_pass2_job: None,
                active_aligner_job: None,
                tray_status: TrayStatus::Idle,
            }),
            warm_worker: tokio::sync::Mutex::new(None),
            tray_callback: Mutex::new(None),
        })
    }

    /// Resolves the highest-quality lyrics for `req.track` (`POST /resolve`):
    /// 1. Checks persistent `lyrics_cache` (SQLite) + `track_offsets` first -> immediate hit.
    /// 2. Checks bounded in-memory RAM LRU cache for recently resolved third-party synced tracks.
    /// 3. Queries the concurrent multi-provider cascade (`crates/text`) together with any native
    ///    Spotify `color-lyrics` forwarded from `spicetify-app` (`WordSynced > LineSynced > Static`).
    ///
    /// Third-party pre-synced lyrics are cached briefly in RAM respecting LRU and are NEVER
    /// auto-published or re-published to LRCLIB.
    pub async fn resolve_lyrics(
        &self,
        req: ResolveRequest,
    ) -> Result<ResolveResponse, OrchestratorError> {
        if !req.track.has_valid_spotify_uri() {
            return Err(OrchestratorError::InvalidTrackUri(
                req.track.spotify_uri.clone(),
            ));
        }

        let uri = req.track.spotify_uri.clone();
        let auto_skipped_reason = self
            .negative_cache_reason(&uri)
            .map(|r| r.as_str().to_owned());

        // 1. Check persistent SQLite `lyrics_cache` + `track_offsets` first.
        let (cached_row, offset_ms) = {
            let storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
            let cached = storage.get_lyrics(&uri)?;
            let offset = storage.get_track_offset(&uri).ok().flatten().unwrap_or(0);
            (cached, offset)
        };

        if let Some(row) = cached_row {
            if let Ok(mut doc) = reconstruct_document_from_cache(
                &uri,
                &row.lyricsfile_yaml,
                row.sync_mode,
                offset_ms,
            ) && !doc.lines.is_empty()
            {
                let source_label = doc
                    .source_label
                    .clone()
                    .unwrap_or_else(|| derive_source_label(doc.attribution.as_ref()));
                let publish_status =
                    self.effective_publish_status(&uri, &doc, row.published_to_lrclib);
                doc.source_label = Some(source_label.clone());
                doc.lrclib_publish_status = publish_status.clone();
                return Ok(ResolveResponse {
                    status: ResolveStatus::Synced,
                    document: Some(doc),
                    offset_ms,
                    auto_skipped_reason,
                    provider: Some("local_cache".to_owned()),
                    source_label: Some(source_label),
                    from_local_cache: true,
                    published_to_lrclib: publish_status.is_published(),
                    lrclib_publish_status: publish_status,
                    instrumental: false,
                });
            }

            // Self-heal poisoned empty / instrumental cache rows so online providers are never blocked.
            let storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
            let _ = storage.delete_lyrics(&uri);
        }

        // 2. Check bounded RAM LRU cache for externally resolved synced lyrics.
        let incoming_spotify_quality = req
            .spotify_lyrics
            .as_ref()
            .and_then(|s| parse_spotify_input(s, req.track.duration_ms))
            .filter(|c| !c.parsed.instrumental && !c.parsed.lines.is_empty())
            .map(|c| c.parsed.quality);

        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut hit) = guard.resolve_ram_cache.get(&uri)
                && !hit.document.lines.is_empty()
                && incoming_spotify_quality.is_none_or(|sq| hit.quality >= sq)
            {
                hit.document.offset_ms = offset_ms;
                hit.document.lrclib_publish_status = LrclibPublishStatus::NotApplicable;
                let source_label = hit
                    .document
                    .source_label
                    .clone()
                    .or_else(|| Some(derive_source_label(hit.document.attribution.as_ref())));
                hit.document.source_label = source_label.clone();
                return Ok(ResolveResponse {
                    status: ResolveStatus::Synced,
                    document: Some(hit.document),
                    offset_ms,
                    auto_skipped_reason,
                    provider: Some(hit.provider),
                    source_label,
                    from_local_cache: false,
                    published_to_lrclib: false,
                    lrclib_publish_status: LrclibPublishStatus::NotApplicable,
                    instrumental: false,
                });
            }
        }

        // 3. Run concurrent multi-provider online cascade together with native Spotify input.
        let resolved = self
            .resolver
            .resolve_online_lyrics(&req.track, req.isrc.as_deref(), req.spotify_lyrics.as_ref())
            .await;

        let Some(resolved) = resolved else {
            // Only treat a track as soft Instrumental when NO provider returned non-empty lyrics
            // AND either title/album explicitly says Instrumental/Minus/Karaoke/Type Beat OR the
            // local worker previously confirmed near-zero vocal activity.
            let soft_instrumental = req.track.has_explicit_instrumental_metadata()
                || self.negative_cache_reason(&uri) == Some(NegativeCacheReason::Instrumental);
            return Ok(ResolveResponse {
                status: if soft_instrumental {
                    ResolveStatus::Instrumental
                } else {
                    ResolveStatus::NotFound
                },
                document: None,
                offset_ms,
                auto_skipped_reason: if soft_instrumental {
                    auto_skipped_reason.or_else(|| Some("instrumental".to_owned()))
                } else {
                    auto_skipped_reason
                },
                provider: None,
                source_label: None,
                from_local_cache: false,
                published_to_lrclib: false,
                lrclib_publish_status: LrclibPublishStatus::NotApplicable,
                instrumental: soft_instrumental,
            });
        };

        let quality = resolved.winner.parsed.quality;
        let provider_key = resolved.winner.provider.as_str().to_owned();
        let source_label = resolved.winner.provider.display_label().to_owned();
        let lyrics_source = resolved.winner.provider.lyrics_source();
        let mut doc = resolved
            .winner
            .into_lyrics_document(req.track.clone(), offset_ms);
        doc.source_label = Some(source_label.clone());
        doc.lrclib_publish_status = LrclibPublishStatus::NotApplicable;

        if quality.is_synced() && !doc.lines.is_empty() {
            let effective_offset = doc.offset_ms;
            {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.resolve_ram_cache.insert(
                    uri.clone(),
                    ResolveRamEntry {
                        document: doc.clone(),
                        quality,
                        provider: provider_key.clone(),
                        cached_at: Instant::now(),
                    },
                );
            }
            self.diag.info(
                "resolve",
                format!("Resolved {uri} -> {quality:?} from {provider_key}"),
            );
            return Ok(ResolveResponse {
                status: ResolveStatus::Synced,
                document: Some(doc),
                offset_ms: effective_offset,
                auto_skipped_reason,
                provider: Some(provider_key),
                source_label: Some(source_label),
                from_local_cache: false,
                published_to_lrclib: false,
                lrclib_publish_status: LrclibPublishStatus::NotApplicable,
                instrumental: false,
            });
        }

        // Only static lyrics found (empty `lines: []` is NEVER labeled synced) -> cache plain text
        // in RAM so subsequent `POST /sync` aligns directly without re-fetching external providers.
        doc.sync_mode = SyncMode::Unsynced;
        if !doc.plain.trim().is_empty() {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .resolved_static_cache
                .insert(uri.clone(), doc.plain.clone(), lyrics_source);
            self.diag.info(
                "resolve",
                format!("Resolved {uri} -> static text from {provider_key}"),
            );

            return Ok(ResolveResponse {
                status: ResolveStatus::Static,
                document: Some(doc),
                offset_ms,
                auto_skipped_reason,
                provider: Some(provider_key),
                source_label: Some(source_label),
                from_local_cache: false,
                published_to_lrclib: false,
                lrclib_publish_status: LrclibPublishStatus::NotApplicable,
                instrumental: false,
            });
        }

        let soft_instrumental = req.track.has_explicit_instrumental_metadata()
            || self.negative_cache_reason(&uri) == Some(NegativeCacheReason::Instrumental);
        Ok(ResolveResponse {
            status: if soft_instrumental {
                ResolveStatus::Instrumental
            } else {
                ResolveStatus::NotFound
            },
            document: None,
            offset_ms,
            auto_skipped_reason: if soft_instrumental {
                auto_skipped_reason.or_else(|| Some("instrumental".to_owned()))
            } else {
                auto_skipped_reason
            },
            provider: None,
            source_label: None,
            from_local_cache: false,
            published_to_lrclib: false,
            lrclib_publish_status: LrclibPublishStatus::NotApplicable,
            instrumental: soft_instrumental,
        })
    }

    /// Registers a listener invoked whenever the tray status (`Idle` / `Auto-Syncing: ...`) changes.
    pub fn set_tray_callback(&self, cb: TrayStatusCallback) {
        let mut guard = self.tray_callback.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(cb);
    }

    /// Current tray status line snapshot.
    #[must_use]
    pub fn tray_status(&self) -> TrayStatus {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tray_status
            .clone()
    }

    /// Returns `true` when any sync job is actively executing work.
    #[must_use]
    pub fn is_busy(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .current_job
            .as_ref()
            .is_some_and(|j| j.status.is_active_work())
    }

    /// Computes the authoritative [`LrclibPublishStatus`] for a cached or resolved document.
    #[must_use]
    pub fn effective_publish_status(
        &self,
        spotify_uri: &str,
        doc: &LyricsDocument,
        row_published: bool,
    ) -> LrclibPublishStatus {
        if doc.attribution.is_some() || doc.track.is_local_track() || doc.lines.is_empty() {
            return LrclibPublishStatus::NotApplicable;
        }
        if row_published {
            return LrclibPublishStatus::Published;
        }
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(status) = guard.publish_statuses.get(spotify_uri) {
            return status;
        }
        LrclibPublishStatus::HeldForReview {
            reasons: Vec::new(),
        }
    }

    /// Looks up whether `spotify_uri` is in the session-scoped negative cache.
    #[must_use]
    pub fn negative_cache_reason(&self, spotify_uri: &str) -> Option<NegativeCacheReason> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .negative_cache
            .get(spotify_uri)
    }

    /// Inserts a reason into the session-scoped negative cache.
    pub fn record_negative_cache(&self, spotify_uri: &str, reason: NegativeCacheReason) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.negative_cache.insert(spotify_uri.to_owned(), reason);
    }

    /// Resolves which Pass 1 aligner model variant (`model_q4.onnx` vs `model.onnx`) to use based
    /// on persisted user preference and host physical RAM.
    #[must_use]
    pub fn selected_aligner_variant(&self) -> AlignerModelVariant {
        let pref = self
            .storage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .load_settings()
            .map(|s| s.model_variant)
            .unwrap_or_default();
        let ram = self
            .config
            .total_ram_override_bytes
            .unwrap_or_else(total_physical_memory_bytes);
        pref.resolve_for_ram_bytes(ram)
    }

    /// Starts a new sync job (enforcing max 1 active job keyed by `track_uri`).
    pub fn start_sync(
        self: &Arc<Self>,
        req: SyncRequest,
    ) -> Result<StartSyncResponse, OrchestratorError> {
        if !req.track.has_valid_spotify_uri() {
            return Err(OrchestratorError::InvalidTrackUri(
                req.track.spotify_uri.clone(),
            ));
        }

        let uri = req.track.spotify_uri.clone();
        let auto_sync_enabled = self
            .storage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .load_settings()?
            .auto_sync_enabled;

        // Auto-sync admission guards (manual trigger bypasses negative cache, auto_sync_enabled,
        // and the 12-minute soft duration limit).
        if req.trigger == SyncTrigger::Auto {
            if !auto_sync_enabled {
                return Ok(skipped_response(uri, "auto_sync_disabled"));
            }
            if let Some(reason) = self.negative_cache_reason(&uri) {
                return Ok(skipped_response(uri, reason.as_str()));
            }
            if req.track.is_local_track() {
                return Ok(skipped_response(uri, "local_track_requires_audio_path"));
            }
            if req.track.duration_ms > AUTO_SYNC_MAX_DURATION_MS {
                return Ok(skipped_response(uri, "duration_exceeds_12m"));
            }

            // If an active job is already running for this exact track URI, avoid restarting it.
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = &guard.current_job
                && existing.request.track.spotify_uri == uri
                && existing.status.is_active_work()
            {
                return Ok(StartSyncResponse {
                    accepted: true,
                    skipped: false,
                    skip_reason: None,
                    job_id: Some(existing.job_id.clone()),
                    track_uri: uri,
                    status: existing.status.clone(),
                });
            }
        }

        // Terminate any prior active job cleanly via its cancel flag + Windows Job Object.
        let job_id = random_hex(12).unwrap_or_else(|_| format!("job-{}", std::process::id()));
        let cancel = Arc::new(AtomicBool::new(false));
        let has_pre_supplied_lyrics = req
            .user_lyrics
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || req
                .resolved_static_lyrics
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || req
                .spotify_unsynced_lyrics
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        let initial_status = if has_pre_supplied_lyrics {
            PollJobStatus::FetchingAudio
        } else {
            PollJobStatus::FetchingLyrics
        };

        let new_tray = TrayStatus::Syncing {
            artist: req.track.artist_name.clone(),
            track: req.track.track_name.clone(),
            trigger: req.trigger,
        };

        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if req.trigger == SyncTrigger::Manual || req.ignore_instrumental {
                guard.negative_cache.remove(&uri);
                guard.publish_statuses.remove(&uri);
            }
            terminate_active_locked(&mut guard);

            guard.current_job = Some(JobRecord {
                job_id: job_id.clone(),
                request: req.clone(),
                status: initial_status.clone(),
                confirmation_preview: None,
                pending_confirmation: None,
                document: None,
                source_label: Some("Local AI".to_owned()),
                published_to_lrclib: false,
                lrclib_publish_status: LrclibPublishStatus::NotApplicable,
                auto_publish_held: false,
                auto_publish_reasons: Vec::new(),
            });
            guard.active_cancel = Some(Arc::clone(&cancel));
            guard.tray_status = new_tray.clone();
        }
        self.notify_tray(new_tray);

        self.diag.info(
            "orchestrator",
            format!(
                "Started {:?} sync job {} for {} ({} - {})",
                req.trigger, job_id, uri, req.track.artist_name, req.track.track_name
            ),
        );

        let this = Arc::clone(self);
        let jid = job_id.clone();
        let handle = tokio::spawn(async move {
            this.run_initial_sync_task(jid, req, cancel).await;
        });

        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .current_job
                .as_ref()
                .is_some_and(|j| j.job_id == job_id)
            {
                guard.active_task = Some(handle);
            } else {
                handle.abort();
            }
        }

        Ok(StartSyncResponse {
            accepted: true,
            skipped: false,
            skip_reason: None,
            job_id: Some(job_id),
            track_uri: uri,
            status: initial_status,
        })
    }

    /// Returns lightweight polling status for `job_id` (or the current job if `job_id` is omitted).
    #[must_use]
    pub fn get_status(&self, job_id: Option<&str>) -> JobStatusResponse {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = &guard.current_job {
            if job_id.is_none() || job_id == Some(job.job_id.as_str()) {
                return job.to_status_response();
            }
        }
        JobStatusResponse {
            job_id: job_id.map(ToOwned::to_owned),
            track_uri: None,
            status: PollJobStatus::Idle,
            progress_pct: 0.0,
            confirmation_preview: None,
            document: None,
            source_label: None,
            published_to_lrclib: false,
            lrclib_publish_status: LrclibPublishStatus::NotApplicable,
            auto_publish_held: false,
            auto_publish_reasons: Vec::new(),
        }
    }

    /// Confirms a pending fuzzy match or supplies pasted lyrics inline, immediately resuming the
    /// alignment pipeline under the same `job_id`.
    pub fn confirm_job(
        self: &Arc<Self>,
        req: ConfirmRequest,
    ) -> Result<JobStatusResponse, OrchestratorError> {
        let cancel = Arc::new(AtomicBool::new(false));
        let (sync_req, lyrics_text, lyrics_source, tray_status, snapshot) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(job) = guard.current_job.as_mut() else {
                return Err(OrchestratorError::JobNotFound(req.job_id));
            };
            if job.job_id != req.job_id {
                return Err(OrchestratorError::JobNotFound(req.job_id));
            }
            if !matches!(
                job.status,
                PollJobStatus::NeedsConfirmation | PollJobStatus::NeedsLyricsInput
            ) {
                return Err(OrchestratorError::JobNotAwaitingInput(req.job_id));
            }

            if let Some(path) = req.local_audio_path.clone() {
                job.request.local_audio_path = Some(path);
            }

            let resolved = if let Some(pasted) = req
                .user_lyrics
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some((pasted.to_owned(), LyricsSource::UserPasted))
            } else if req.confirmed {
                job.pending_confirmation
                    .take()
                    .map(|p| (p.full_text, p.source))
            } else {
                // User rejected the fuzzy match without pasting lyrics yet -> switch cleanly to
                // `NeedsLyricsInput` so the UI shows the inline paste box.
                job.pending_confirmation = None;
                job.confirmation_preview = None;
                job.status = PollJobStatus::NeedsLyricsInput;
                return Ok(job.to_status_response());
            };

            let Some((lyrics_text, lyrics_source)) = resolved else {
                job.status = PollJobStatus::NeedsLyricsInput;
                return Ok(job.to_status_response());
            };

            let track_uri = job.request.track.spotify_uri.clone();
            let sync_req = job.request.clone();
            job.confirmation_preview = None;
            job.pending_confirmation = None;
            job.status = PollJobStatus::FetchingAudio;
            let snapshot = job.to_status_response();

            let tray = TrayStatus::Syncing {
                artist: sync_req.track.artist_name.clone(),
                track: sync_req.track.track_name.clone(),
                trigger: SyncTrigger::Manual,
            };

            guard.negative_cache.remove(&track_uri);
            terminate_active_locked(&mut guard);
            guard.active_cancel = Some(Arc::clone(&cancel));
            guard.tray_status = tray.clone();

            (sync_req, lyrics_text, lyrics_source, tray, snapshot)
        };

        self.notify_tray(tray_status);
        self.diag.info(
            "orchestrator",
            format!("Confirmed lyrics for job {}; resuming pipeline", req.job_id),
        );

        let this = Arc::clone(self);
        let jid = req.job_id.clone();
        let handle = tokio::spawn(async move {
            this.run_alignment_stages(jid, sync_req, lyrics_text, lyrics_source, cancel)
                .await;
        });

        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .current_job
                .as_ref()
                .is_some_and(|j| j.job_id == req.job_id)
            {
                guard.active_task = Some(handle);
            } else {
                handle.abort();
            }
        }

        Ok(snapshot)
    }

    /// Cancels the active sync task immediately and terminates child workers via Windows Job Object.
    ///
    /// When `req.user_initiated == true`, adds `track_uri` to the session-scoped negative cache
    /// (`UserCancelled`) so auto-sync does NOT immediately restart on the same song.
    pub fn cancel_sync(&self, req: CancelRequest) -> CancelResponse {
        let (cancelled, added_neg, resolved_uri) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

            let active_uri = guard
                .current_job
                .as_ref()
                .map(|j| j.request.track.spotify_uri.clone());
            let matches_job = match (req.job_id.as_deref(), guard.current_job.as_ref()) {
                (Some(wanted), Some(cur)) => cur.job_id == wanted,
                (None, Some(_)) => true,
                _ => false,
            };

            let mut cancelled = false;
            if matches_job {
                terminate_active_locked(&mut guard);
                if let Some(job) = guard.current_job.as_mut() {
                    job.status = PollJobStatus::Idle;
                    job.confirmation_preview = None;
                    job.pending_confirmation = None;
                }
                guard.tray_status = TrayStatus::Idle;
                cancelled = true;
            }

            let target_uri = req.track_uri.or(active_uri);
            let mut added_neg = false;
            if req.user_initiated
                && let Some(ref uri) = target_uri
                && !uri.trim().is_empty()
            {
                guard
                    .negative_cache
                    .insert(uri.clone(), NegativeCacheReason::UserCancelled);
                added_neg = true;
            }

            (cancelled, added_neg, target_uri)
        };

        if cancelled {
            self.notify_tray(TrayStatus::Idle);
        }
        self.diag.info(
            "orchestrator",
            format!(
                "Cancel requested (cancelled={cancelled}, user_initiated={}, negative_cached={added_neg}, uri={resolved_uri:?})",
                req.user_initiated
            ),
        );

        CancelResponse {
            ok: true,
            cancelled,
            added_to_negative_cache: added_neg,
            track_uri: resolved_uri,
        }
    }

    /// Updates the cached `offset_ms` in memory if the active/latest job or RAM resolve cache matches `spotify_uri`.
    pub fn update_in_memory_offset(&self, spotify_uri: &str, offset_ms: i64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.resolve_ram_cache.update_offset(spotify_uri, offset_ms);
        if let Some(job) = guard.current_job.as_mut()
            && job.request.track.spotify_uri == spotify_uri
            && let Some(doc) = job.document.as_mut()
        {
            doc.offset_ms = offset_ms;
        }
    }

    /// Manual LRCLIB publish trigger (`POST /publish`, used when auto-publish gate held back).
    pub async fn publish_manual(
        &self,
        spotify_uri: &str,
        job_id: Option<&str>,
    ) -> Result<PublishReceipt, OrchestratorError> {
        let doc = self.resolve_document_for_publish(spotify_uri, job_id)?;
        self.set_track_publish_status(spotify_uri, LrclibPublishStatus::Publishing);

        let receipt = match self.lrclib.publish_lyrics(&doc).await {
            Ok(r) => r,
            Err(err) => {
                let next_status = match &err {
                    LrclibError::PublishBlocked(_) => LrclibPublishStatus::NotApplicable,
                    _ => LrclibPublishStatus::Failed,
                };
                self.set_track_publish_status(spotify_uri, next_status);
                return Err(OrchestratorError::PublishFailed(err));
            }
        };

        {
            let storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
            let _ = storage.mark_published(spotify_uri);
        }
        self.set_track_publish_status(spotify_uri, LrclibPublishStatus::Published);

        self.diag.info(
            "lrclib",
            format!(
                "Manual publish succeeded for {spotify_uri} (PoW {} ms)",
                receipt.pow_elapsed.as_millis()
            ),
        );

        Ok(receipt)
    }

    fn set_track_publish_status(&self, spotify_uri: &str, status: LrclibPublishStatus) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .publish_statuses
            .insert(spotify_uri.to_owned(), status.clone());
        if let Some(job) = guard.current_job.as_mut()
            && job.request.track.spotify_uri == spotify_uri
        {
            job.published_to_lrclib = status.is_published();
            job.auto_publish_held = status.is_held_for_review() || matches!(status, LrclibPublishStatus::Failed);
            if let LrclibPublishStatus::HeldForReview { ref reasons } = status {
                job.auto_publish_reasons = reasons.clone();
            } else if status.is_published() || matches!(status, LrclibPublishStatus::NotApplicable) {
                job.auto_publish_reasons.clear();
            }
            job.lrclib_publish_status = status.clone();
            if let Some(doc) = job.document.as_mut() {
                doc.lrclib_publish_status = status;
            }
        }
    }

    /// Reaps the warm Pass 1 aligner worker if it has been idle for `>= worker_idle_ttl` (3 min).
    pub async fn reap_idle_worker_if_expired(&self) {
        let mut lock = self.warm_worker.lock().await;
        if let Some(worker) = lock.as_mut() {
            let dead = !worker.is_alive();
            let expired = worker.last_used.elapsed() >= self.config.worker_idle_ttl;
            if dead || expired {
                if let Some(w) = lock.take() {
                    w.shutdown();
                    self.diag.info(
                        "worker",
                        format!(
                            "Terminated warm Pass 1 aligner worker (dead={dead}, idle_ttl_expired={expired})"
                        ),
                    );
                }
            }
        }
    }

    /// Gracefully shuts down any active sync job and warm worker subprocesses (called on Tray Exit).
    pub async fn shutdown_all(&self) {
        self.cancel_sync(CancelRequest {
            job_id: None,
            track_uri: None,
            user_initiated: false,
        });
        let mut lock = self.warm_worker.lock().await;
        if let Some(worker) = lock.take() {
            worker.shutdown();
        }
    }

    // ------------------------------------------------------------------------
    // Internal Sync Pipeline
    // ------------------------------------------------------------------------

    async fn run_initial_sync_task(
        self: Arc<Self>,
        job_id: String,
        req: SyncRequest,
        cancel: Arc<AtomicBool>,
    ) {
        if cancel.load(Ordering::Relaxed) {
            return;
        }

        // Fast-path 1: user explicitly supplied lyrics inline.
        if let Some(pasted) = req
            .user_lyrics
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.run_alignment_stages(
                job_id,
                req.clone(),
                pasted.to_owned(),
                LyricsSource::UserPasted,
                cancel,
            )
            .await;
            return;
        }

        // Fast-path 2: static lyrics returned by `POST /resolve` (either sent directly in the
        // `/sync` request or cached in memory from the prior `/resolve` call) — align directly
        // without re-fetching external providers.
        if let Some(static_text) = req
            .resolved_static_lyrics
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let source = req
                .resolved_static_source
                .unwrap_or(LyricsSource::External);
            self.run_alignment_stages(job_id, req.clone(), static_text.to_owned(), source, cancel)
                .await;
            return;
        }

        if let Some(sp_unsynced) = req
            .spotify_unsynced_lyrics
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.run_alignment_stages(
                job_id,
                req.clone(),
                sp_unsynced.to_owned(),
                LyricsSource::SpotifyUnsynced,
                cancel,
            )
            .await;
            return;
        }

        let cached_static = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .resolved_static_cache
                .get(&req.track.spotify_uri)
        };
        if let Some((text, source)) = cached_static
            && !text.trim().is_empty()
        {
            self.run_alignment_stages(job_id, req.clone(), text, source, cancel)
                .await;
            return;
        }

        self.update_job_status(&job_id, PollJobStatus::FetchingLyrics);

        let detailed = self
            .fetcher
            .fetch_detailed(
                &req.track,
                FetchRequest {
                    spotify_unsynced_lyrics: req.spotify_unsynced_lyrics.as_deref(),
                    track_description: None,
                    bandcamp_html: None,
                },
            )
            .await;

        if cancel.load(Ordering::Relaxed) {
            return;
        }

        match detailed.result {
            FetchResult::Exact(text) => {
                let source = detailed
                    .provider
                    .map_or(LyricsSource::External, FetchProvider::lyrics_source);
                self.run_alignment_stages(job_id, req, text, source, cancel)
                    .await;
            }
            FetchResult::NeedsConfirmation {
                preview_lines,
                full_text,
            } => {
                // NEVER waste CPU downloading audio when confirmation is required!
                let source = detailed
                    .provider
                    .map_or(LyricsSource::External, FetchProvider::lyrics_source);
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(job) = guard.current_job.as_mut()
                        && job.job_id == job_id
                    {
                        job.status = PollJobStatus::NeedsConfirmation;
                        job.confirmation_preview = Some(ConfirmationPreview {
                            preview_lines,
                            provider: detailed.provider,
                        });
                        job.pending_confirmation = Some(PendingConfirmation { full_text, source });
                    }
                    guard.tray_status = TrayStatus::Idle;
                }
                self.notify_tray(TrayStatus::Idle);
                self.diag.info(
                    "orchestrator",
                    format!("Job {job_id} awaiting user confirmation (skipped audio download)"),
                );
            }
            FetchResult::NotFound => {
                // NEVER waste CPU downloading audio when no lyrics were found!
                {
                    let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(job) = guard.current_job.as_mut()
                        && job.job_id == job_id
                    {
                        job.status = PollJobStatus::NeedsLyricsInput;
                    }
                    if req.trigger == SyncTrigger::Auto {
                        guard.negative_cache.insert(
                            req.track.spotify_uri.clone(),
                            NegativeCacheReason::LyricsNotFound,
                        );
                    }
                    guard.tray_status = TrayStatus::Idle;
                }
                self.notify_tray(TrayStatus::Idle);
                self.diag.info(
                    "orchestrator",
                    format!("Job {job_id}: no lyrics found -> NeedsLyricsInput"),
                );
            }
        }
    }

    async fn run_alignment_stages(
        self: Arc<Self>,
        job_id: String,
        req: SyncRequest,
        lyrics_text: String,
        lyrics_source: LyricsSource,
        cancel: Arc<AtomicBool>,
    ) {
        let uri = req.track.spotify_uri.clone();

        // 1. Lazily download any required external CJK dictionary before spawning inference.
        if let Err(RomanizeError::MissingDictionary(dict_id)) = Romanizer::new(RomanizerConfig {
            dicts_dir: Some(self.paths.dicts_dir()),
            missing_dictionary_policy: MissingDictionaryPolicy::SignalMissing,
            lang_hint: req.lang_hint.clone(),
            abjad_internal_star_vowels: true,
        })
        .tokenize_lyrics(&lyrics_text, req.lang_hint.as_deref())
        {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let this_ref = Arc::clone(&self);
            let jid_ref = job_id.clone();
            if let Err(err) = self
                .assets
                .ensure_dictionary(&dict_id, &cancel, move |prog| {
                    this_ref.update_job_status(
                        &jid_ref,
                        PollJobStatus::DownloadingModel {
                            progress: prog.fraction,
                        },
                    );
                })
                .await
            {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                self.diag.warn(
                    "assets",
                    format!("Lazy dictionary {dict_id} unavailable ({err}); using fallback"),
                );
            }
        }

        // 2. Ensure Pass 1 aligner model (`model_q4.onnx` <= 8 GB RAM, `model.onnx` >= 16 GB RAM).
        let variant = self.selected_aligner_variant();
        let aligner_model_path = {
            let this_ref = Arc::clone(&self);
            let jid_ref = job_id.clone();
            match self
                .assets
                .ensure_aligner_model(variant, &cancel, move |prog| {
                    this_ref.update_job_status(
                        &jid_ref,
                        PollJobStatus::DownloadingModel {
                            progress: prog.fraction,
                        },
                    );
                })
                .await
            {
                Ok(p) => p,
                Err(err) => {
                    if !cancel.load(Ordering::Relaxed) {
                        self.fail_job(
                            &job_id,
                            &uri,
                            format!("failed to download aligner model: {err}"),
                            None,
                        );
                    }
                    return;
                }
            }
        };

        if cancel.load(Ordering::Relaxed) {
            return;
        }

        // 3. Acquire encoded audio purely in RAM (never touching `%TEMP%`).
        self.update_job_status(&job_id, PollJobStatus::FetchingAudio);
        let downloaded = match self.acquire_audio_in_ram(&req).await {
            Ok(audio) => audio,
            Err(msg) => {
                if !cancel.load(Ordering::Relaxed) {
                    self.fail_job(&job_id, &uri, msg, Some(NegativeCacheReason::DownloadFailed));
                }
                return;
            }
        };

        if cancel.load(Ordering::Relaxed) {
            return;
        }

        // 4. Execute Pass 1 (unless `force_pass2` is set) and optionally Pass 2 (`htdemucs` -> `aligner`).
        let mut alignment_output: Option<AlignmentOutput> = None;
        let mut need_pass2 = req.force_pass2;

        if !need_pass2 {
            self.update_job_status(&job_id, PollJobStatus::AligningPass1);
            match self
                .run_pass1_alignment(
                    &downloaded,
                    &aligner_model_path,
                    &lyrics_text,
                    req.lang_hint.as_deref(),
                    req.trigger,
                    req.ignore_instrumental,
                    &cancel,
                )
                .await
            {
                Ok(out) => {
                    if out.lines.is_empty() && out.instrumental && !req.ignore_instrumental {
                        self.record_negative_cache(&uri, NegativeCacheReason::Instrumental);
                    } else if out.diagnostics.recommend_pass2 {
                        need_pass2 = true;
                    }
                    alignment_output = Some(out);
                }
                Err(msg) => {
                    if !cancel.load(Ordering::Relaxed) {
                        self.fail_job(
                            &job_id,
                            &uri,
                            msg,
                            Some(NegativeCacheReason::AlignmentFailed),
                        );
                    }
                    return;
                }
            }
        }

        if cancel.load(Ordering::Relaxed) {
            return;
        }

        if need_pass2 {
            let this_ref = Arc::clone(&self);
            let jid_ref = job_id.clone();
            match self
                .assets
                .ensure_htdemucs_model(&cancel, move |prog| {
                    this_ref.update_job_status(
                        &jid_ref,
                        PollJobStatus::DownloadingModel {
                            progress: prog.fraction,
                        },
                    );
                })
                .await
            {
                Ok(demucs_path) => {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    self.update_job_status(&job_id, PollJobStatus::SeparatingVocals);
                    match self
                        .run_pass2_separate_then_align(
                            &job_id,
                            &downloaded,
                            &demucs_path,
                            &aligner_model_path,
                            &lyrics_text,
                            req.lang_hint.as_deref(),
                            req.trigger,
                            req.ignore_instrumental,
                            &cancel,
                        )
                        .await
                    {
                        Ok(out) => {
                            if out.lines.is_empty() && out.instrumental && !req.ignore_instrumental {
                                self.record_negative_cache(&uri, NegativeCacheReason::Instrumental);
                            }
                            alignment_output = Some(out);
                        }
                        Err(msg) => {
                            if cancel.load(Ordering::Relaxed) {
                                return;
                            }
                            if alignment_output.is_none() {
                                self.fail_job(
                                    &job_id,
                                    &uri,
                                    msg,
                                    Some(NegativeCacheReason::AlignmentFailed),
                                );
                                return;
                            }
                            self.diag.warn(
                                "orchestrator",
                                format!("Pass 2 failed ({msg}); keeping Pass 1 result"),
                            );
                        }
                    }
                }
                Err(err) => {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    if alignment_output.is_none() {
                        self.fail_job(
                            &job_id,
                            &uri,
                            format!("failed to download Pass 2 Demucs model: {err}"),
                            Some(NegativeCacheReason::AlignmentFailed),
                        );
                        return;
                    }
                    self.diag.warn(
                        "orchestrator",
                        format!("Pass 2 Demucs model unavailable ({err}); keeping Pass 1 result"),
                    );
                }
            }
        }

        // Drop encoded audio buffer immediately once inference completes.
        drop(downloaded);

        let Some(output) = alignment_output else {
            return;
        };
        if cancel.load(Ordering::Relaxed) {
            return;
        }

        // 5. Build `LyricsDocument`, apply persisted `track_offsets`, and cache in `cache.sqlite`.
        let (saved_offset, auto_publish_enabled) = {
            let storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
            let offset = storage.get_track_offset(&uri).ok().flatten().unwrap_or(0);
            let auto_pub = storage
                .load_settings()
                .map(|s| s.auto_publish_enabled)
                .unwrap_or(true);
            (offset, auto_pub)
        };

        let has_lines = !output.lines.is_empty();
        let effective_sync_mode = if has_lines {
            output.sync_mode
        } else {
            SyncMode::Unsynced
        };
        let effective_instrumental = !has_lines && output.instrumental && !req.ignore_instrumental;

        let mut doc = LyricsDocument {
            track: req.track.clone(),
            sync_mode: effective_sync_mode,
            source: lyrics_source,
            language: req.lang_hint.clone(),
            instrumental: effective_instrumental,
            offset_ms: saved_offset,
            lines: output.lines.clone(),
            plain: lyrics_text.clone(),
            attribution: None,
            source_label: Some("Local AI".to_owned()),
            lrclib_publish_status: LrclibPublishStatus::NotApplicable,
        };

        // Evict any prior external RAM resolve entry now that locally aligned lyrics exist.
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.resolve_ram_cache.remove(&uri);
            guard.resolved_static_cache.remove(&uri);
        }

        // Only persist valid non-empty synced alignments into SQLite `lyrics_cache`!
        if has_lines {
            let yaml = to_lyricsfile_yaml(&doc);
            let lrc = to_lrc(&doc);

            let storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = storage.put_lyrics(&NewLyricsCacheEntry {
                spotify_uri: uri.clone(),
                lyricsfile_yaml: yaml,
                lrc_text: lrc,
                sync_mode: doc.sync_mode,
                published_to_lrclib: false,
                published_at: None,
            }) {
                self.diag
                    .warn("cache", format!("Failed to persist lyrics cache: {err}"));
            }
        }

        // 6. Evaluate 5-factor auto-publish confidence gate.
        let gate = should_auto_publish(&ConfidenceGateInput {
            document: &doc,
            audio_duration_ms: output.audio_duration_ms,
            is_asr_derived: false,
            ctc_vocal_metrics: output.vocal_metrics,
        });

        let should_publish_now = has_lines
            && auto_publish_enabled
            && gate.allowed
            && !output.diagnostics.block_auto_publish
            && !doc.track.is_local_track();

        let hold_reasons: Vec<String> = if should_publish_now || !has_lines || doc.track.is_local_track() {
            Vec::new()
        } else {
            let mut r: Vec<String> = gate.reasons.iter().map(|x| format!("{x:?}")).collect();
            if output.diagnostics.block_auto_publish {
                r.push("alignment_diagnostics_blocked_auto_publish".to_owned());
            }
            if !auto_publish_enabled {
                r.push("auto_publish_disabled_in_settings".to_owned());
            }
            r
        };

        let publish_status = if !has_lines || doc.track.is_local_track() {
            LrclibPublishStatus::NotApplicable
        } else if should_publish_now {
            LrclibPublishStatus::Publishing
        } else {
            LrclibPublishStatus::HeldForReview {
                reasons: hold_reasons.clone(),
            }
        };
        doc.lrclib_publish_status = publish_status.clone();

        // 7. Transition job cleanly to `Ready` and return tray to `Idle`.
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if has_lines {
                guard
                    .publish_statuses
                    .insert(uri.clone(), publish_status.clone());
            }
            if let Some(job) = guard.current_job.as_mut()
                && job.job_id == job_id
            {
                job.status = PollJobStatus::Ready;
                job.document = Some(doc.clone());
                job.source_label = Some("Local AI".to_owned());
                job.published_to_lrclib = false;
                job.lrclib_publish_status = publish_status;
                job.auto_publish_held =
                    has_lines && !should_publish_now && !doc.track.is_local_track();
                job.auto_publish_reasons = hold_reasons;
            }
            guard.tray_status = TrayStatus::Idle;
        }
        self.notify_tray(TrayStatus::Idle);
        self.diag.info(
            "orchestrator",
            format!(
                "Job {job_id} Ready ({}, mean_conf={:.2}, auto_publish={should_publish_now})",
                doc.sync_mode, output.diagnostics.mean_word_confidence
            ),
        );

        // 8. Non-blocking background LRCLIB auto-publish when 5-factor confidence gate passed.
        if should_publish_now {
            let this = Arc::clone(&self);
            let uri_bg = uri;
            let doc_bg = doc;
            tokio::spawn(async move {
                match this.lrclib.publish_lyrics(&doc_bg).await {
                    Ok(receipt) => {
                        {
                            let storage = this.storage.lock().unwrap_or_else(|e| e.into_inner());
                            let _ = storage.mark_published(&uri_bg);
                        }
                        this.set_track_publish_status(&uri_bg, LrclibPublishStatus::Published);
                        this.diag.info(
                            "lrclib",
                            format!(
                                "Auto-published {uri_bg} (PoW {} ms)",
                                receipt.pow_elapsed.as_millis()
                            ),
                        );
                    }
                    Err(err) => {
                        let next_status = match &err {
                            LrclibError::PublishBlocked(_) => LrclibPublishStatus::NotApplicable,
                            _ => LrclibPublishStatus::Failed,
                        };
                        this.set_track_publish_status(&uri_bg, next_status);
                        this.diag.warn(
                            "lrclib",
                            format!("Auto-publish skipped/failed for {uri_bg}: {err}"),
                        );
                    }
                }
            });
        }
    }

    async fn acquire_audio_in_ram(&self, req: &SyncRequest) -> Result<DownloadedAudio, String> {
        if let Some(local_path) = req.local_audio_path.as_deref() {
            let path = local_path.to_path_buf();
            let trigger = req.trigger;
            return tokio::task::spawn_blocking(move || {
                if trigger == SyncTrigger::Manual {
                    load_local_audio_with_limits(&path, MAX_AUDIO_BYTES, MANUAL_SYNC_MAX_DURATION_SECS)
                } else {
                    load_local_audio(&path)
                }
            })
            .await
            .map_err(|e| format!("local audio task join error: {e}"))?
            .map_err(|e| format!("failed to load local audio: {e}"));
        }

        self.audio_downloader
            .fetch_track(&req.track)
            .await
            .map_err(|e| format!("failed to fetch audio: {e}"))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_pass1_alignment(
        &self,
        downloaded: &DownloadedAudio,
        model_path: &Path,
        lyrics: &str,
        lang_hint: Option<&str>,
        trigger: SyncTrigger,
        ignore_instrumental: bool,
        cancel: &Arc<AtomicBool>,
    ) -> Result<AlignmentOutput, String> {
        let data = downloaded.data.clone();
        let hint = downloaded.container_hint.clone();
        let decoded: DecodedPcm = tokio::task::spawn_blocking(move || {
            if trigger == SyncTrigger::Manual {
                decode_to_target(
                    data,
                    hint.as_deref(),
                    PASS1_SAMPLE_RATE,
                    false,
                    MANUAL_SYNC_MAX_DURATION_SECS,
                )
            } else {
                decode_for_pass1(data, hint.as_deref())
            }
        })
        .await
        .map_err(|e| format!("Pass 1 decode task join error: {e}"))?
        .map_err(|e| format!("Pass 1 decode failed: {e}"))?;

        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_owned());
        }

        // Parent creates current-user-only named pagefile section (`Local\LyricSync_<pid>_<rand128>`).
        let shm_name = generate_shm_name().map_err(|e| e.to_string())?;
        let total_bytes = ShmPcmHeader::total_mapping_bytes_for_samples(decoded.interleaved.len());
        let mut shm = SecureNamedShm::create_user_only(&shm_name, total_bytes)
            .map_err(|e| format!("failed to create Pass 1 SHM: {e}"))?;

        let header = ShmPcmHeader {
            version: SHM_HEADER_VERSION,
            stage: ShmPcmStage::RawInput,
            sample_rate: decoded.sample_rate,
            channels: u32::from(decoded.channels),
            layout: ShmPcmLayout::Interleaved,
            num_frames: decoded.frames() as u64,
            payload_capacity_bytes: (decoded.interleaved.len() * std::mem::size_of::<f32>()) as u64,
            out_shm_name: None,
        };
        shm.write_pcm(&header, &decoded.interleaved)
            .map_err(|e| format!("failed to write Pass 1 SHM: {e}"))?;
        // Free decoded PCM in agent RAM before worker maps the section.
        drop(decoded);

        let result = self
            .invoke_warm_aligner_shm(
                shm.name(),
                model_path,
                lyrics,
                lang_hint,
                ignore_instrumental,
                cancel,
            )
            .await;

        // Immediately close the parent-owned mapping handle after alignment returns.
        drop(shm);
        result
    }

    /// Executes Pass 2 sequential pipeline (`htdemucs` -> `aligner`) with parent-owned
    /// `CreateFileMapping` (`Local\LyricSync_<pid>_<rand128>`, current-user-only DACL):
    ///
    /// 1. Parent creates `in_shm` (44.1 kHz stereo) & `out_shm` (~19 MB 16 kHz mono).
    /// 2. Spawns `lyricsync-worker separate` inside a `WorkerJobObject` and waits for exit
    ///    (reclaiming ~0.9 GB Demucs RAM while keeping the ~19 MB `out_shm` alive).
    /// 3. Immediately closes `in_shm`.
    /// 4. Notifies/spawns warm `lyricsync-worker` aligner (`AlignShm` on `out_shm`).
    /// 5. Immediately closes `out_shm` after alignment.
    #[allow(clippy::too_many_arguments)]
    async fn run_pass2_separate_then_align(
        &self,
        job_id: &str,
        downloaded: &DownloadedAudio,
        demucs_model_path: &Path,
        aligner_model_path: &Path,
        lyrics: &str,
        lang_hint: Option<&str>,
        trigger: SyncTrigger,
        ignore_instrumental: bool,
        cancel: &Arc<AtomicBool>,
    ) -> Result<AlignmentOutput, String> {
        let data = downloaded.data.clone();
        let hint = downloaded.container_hint.clone();
        let decoded_44k: DecodedPcm = tokio::task::spawn_blocking(move || {
            if trigger == SyncTrigger::Manual {
                decode_to_target(
                    data,
                    hint.as_deref(),
                    PASS2_SAMPLE_RATE,
                    true,
                    MANUAL_SYNC_MAX_DURATION_SECS,
                )
            } else {
                decode_for_pass2(data, hint.as_deref())
            }
        })
        .await
        .map_err(|e| format!("Pass 2 decode task join error: {e}"))?
        .map_err(|e| format!("Pass 2 decode failed: {e}"))?;

        if cancel.load(Ordering::Relaxed) {
            return Err("cancelled".to_owned());
        }

        let in_frames = decoded_44k.frames();
        let out_est_frames =
            ((in_frames as u64).saturating_mul(u64::from(PASS1_SAMPLE_RATE))
                / u64::from(PASS2_SAMPLE_RATE))
                .saturating_add(8_192) as usize;

        let in_shm_name = generate_shm_name().map_err(|e| e.to_string())?;
        let out_shm_name = generate_shm_name().map_err(|e| e.to_string())?;

        let in_bytes = ShmPcmHeader::total_mapping_bytes_for_samples(decoded_44k.interleaved.len());
        let out_bytes = ShmPcmHeader::total_mapping_bytes_for_samples(out_est_frames);

        // Parent creates both current-user-DACL pagefile mappings.
        let mut in_shm = SecureNamedShm::create_user_only(&in_shm_name, in_bytes)
            .map_err(|e| format!("failed to create Pass 2 input SHM: {e}"))?;
        let out_shm = SecureNamedShm::create_user_only(&out_shm_name, out_bytes)
            .map_err(|e| format!("failed to create Pass 2 output SHM: {e}"))?;

        let in_header = ShmPcmHeader {
            version: SHM_HEADER_VERSION,
            stage: ShmPcmStage::RawInput,
            sample_rate: decoded_44k.sample_rate,
            channels: u32::from(decoded_44k.channels),
            layout: ShmPcmLayout::Interleaved,
            num_frames: in_frames as u64,
            payload_capacity_bytes: (decoded_44k.interleaved.len() * std::mem::size_of::<f32>())
                as u64,
            out_shm_name: Some(out_shm_name.clone()),
        };
        in_shm
            .write_pcm(&in_header, &decoded_44k.interleaved)
            .map_err(|e| format!("failed to write Pass 2 input SHM: {e}"))?;
        drop(decoded_44k);

        // Spawn `lyricsync-worker separate` inside a dedicated Job Object (`KILL_ON_JOB_CLOSE`).
        let worker_exe = self.resolve_worker_exe()?;
        let sep_job = Arc::new(
            WorkerJobObject::new_kill_on_close()
                .map_err(|e| format!("failed to create Pass 2 Job Object: {e}"))?,
        );

        let mut cmd = tokio::process::Command::new(&worker_exe);
        cmd.arg("separate")
            .arg("--shm")
            .arg(&in_shm_name)
            .arg("--out-shm")
            .arg(&out_shm_name)
            .arg("--model")
            .arg(demucs_model_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_windows_worker_tokio_cmd(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn lyricsync-worker separate: {e}"))?;
        if let Some(pid) = child.id() {
            let _ = sep_job.assign_pid(pid);
        }

        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.active_pass2_job = Some(Arc::clone(&sep_job));
        }

        // Wait for `lyricsync-worker separate` to finish (reclaiming ~0.9 GB RAM upon exit).
        let wait_res = loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = sep_job.terminate(1);
                let _ = child.wait().await;
                break Err("cancelled".to_owned());
            }
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => tokio::time::sleep(Duration::from_millis(50)).await,
                Err(e) => break Err(format!("wait separate worker failed: {e}")),
            }
        };

        // Clear Pass 2 Job Object handle and immediately release the ~105 MB 44.1 kHz input SHM
        // while keeping the ~19 MB 16 kHz mono vocals `out_shm` alive!
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.active_pass2_job = None;
        }
        drop(sep_job);
        drop(in_shm);

        let exit_status = wait_res?;
        if !exit_status.success() {
            drop(out_shm);
            return Err(format!(
                "lyricsync-worker separate failed with exit status {exit_status}"
            ));
        }

        if cancel.load(Ordering::Relaxed) {
            drop(out_shm);
            return Err("cancelled".to_owned());
        }

        // Now run Pass 2 forced alignment against the ~19 MB isolated vocals mapping.
        self.update_job_status(job_id, PollJobStatus::AligningPass2);
        let align_res = self
            .invoke_warm_aligner_shm(
                out_shm.name(),
                aligner_model_path,
                lyrics,
                lang_hint,
                ignore_instrumental,
                cancel,
            )
            .await;

        // Immediately close the parent-owned output mapping handle after alignment completes.
        drop(out_shm);
        align_res
    }

    async fn invoke_warm_aligner_shm(
        &self,
        shm_name: &str,
        model_path: &Path,
        lyrics: &str,
        lang_hint: Option<&str>,
        ignore_instrumental: bool,
        cancel: &Arc<AtomicBool>,
    ) -> Result<AlignmentOutput, String> {
        let mut guard = self.warm_worker.lock().await;

        // Spawn a fresh warm aligner worker if none is running or if previous TTL expired.
        let needs_spawn = guard.as_mut().is_none_or(|w| !w.is_alive());
        if needs_spawn {
            if let Some(old) = guard.take() {
                old.shutdown();
            }
            *guard = Some(self.spawn_warm_aligner_worker()?);
        }

        let worker = guard.as_mut().expect("warm worker initialized");
        let worker_job = Arc::clone(&worker.job_object);

        // Register the active aligner Job Object so `/cancel` kills it immediately mid-inference.
        {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.active_aligner_job = Some(Arc::clone(&worker_job));
        }

        let req = WorkerRequest::AlignShm {
            id: random_hex(8).ok(),
            shm_name: shm_name.to_owned(),
            model_path: model_path.to_path_buf(),
            lyrics: lyrics.to_owned(),
            lang_hint: lang_hint.map(ToOwned::to_owned),
            dicts_dir: Some(self.paths.dicts_dir()),
            star_log_prob: None,
            ignore_instrumental,
        };

        let req_line = serde_json::to_string(&req)
            .map_err(|e| format!("failed to serialize WorkerRequest: {e}"))?;

        // Temporarily move the warm worker into a blocking IPC round-trip so the async runtime
        // never stalls while ONNX inference runs.
        let mut taken = guard.take().expect("warm worker exists");
        let io_res = tokio::task::spawn_blocking(move || {
            let write_res = writeln!(taken.stdin, "{req_line}").and_then(|()| taken.stdin.flush());
            if let Err(err) = write_res {
                return (taken, Err(format!("worker stdin write failed: {err}")));
            }
            let mut resp_line = String::new();
            match taken.stdout.read_line(&mut resp_line) {
                Ok(0) => (
                    taken,
                    Err("lyricsync-worker exited unexpectedly before replying".to_owned()),
                ),
                Ok(_) => match serde_json::from_str::<WorkerResponse>(resp_line.trim()) {
                    Ok(resp) => (taken, Ok(resp)),
                    Err(err) => (
                        taken,
                        Err(format!("invalid JSON from lyricsync-worker: {err}")),
                    ),
                },
                Err(err) => (taken, Err(format!("worker stdout read failed: {err}"))),
            }
        })
        .await;

        // Unregister active aligner Job Object.
        {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.active_aligner_job = None;
        }

        let (mut returned_worker, resp_res) =
            io_res.map_err(|e| format!("worker IPC task failed: {e}"))?;

        if cancel.load(Ordering::Relaxed) {
            returned_worker.shutdown();
            return Err("cancelled".to_owned());
        }

        match resp_res {
            Ok(WorkerResponse::Aligned { output, .. }) => {
                // Keep the aligner worker warm for the 3-minute TTL!
                returned_worker.last_used = Instant::now();
                *guard = Some(returned_worker);
                Ok(output)
            }
            Ok(WorkerResponse::Error { message, .. }) => {
                if returned_worker.is_alive() {
                    returned_worker.last_used = Instant::now();
                    *guard = Some(returned_worker);
                } else {
                    returned_worker.shutdown();
                }
                Err(message)
            }
            Ok(other) => {
                returned_worker.shutdown();
                Err(format!("unexpected WorkerResponse: {other:?}"))
            }
            Err(err) => {
                returned_worker.shutdown();
                Err(err)
            }
        }
    }

    fn spawn_warm_aligner_worker(&self) -> Result<WarmAlignerWorker, String> {
        let exe = self.resolve_worker_exe()?;
        let job_object = Arc::new(
            WorkerJobObject::new_kill_on_close()
                .map_err(|e| format!("failed to create aligner Job Object: {e}"))?,
        );

        let mut cmd = Command::new(&exe);
        cmd.arg("ipc")
            .arg("--idle-ttl-secs")
            .arg(self.config.worker_idle_ttl.as_secs().max(1).to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        configure_windows_worker_std_cmd(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn {}: {e}", exe.display()))?;
        let _ = job_object.assign_std_child(&child);

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "failed to open worker stdin".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "failed to open worker stdout".to_owned())?;

        self.diag.info(
            "worker",
            format!(
                "Spawned warm Pass 1 aligner worker (pid={}, ttl={}s)",
                child.id(),
                self.config.worker_idle_ttl.as_secs()
            ),
        );

        Ok(WarmAlignerWorker {
            child,
            stdin,
            stdout: BufReader::new(stdout),
            job_object,
            last_used: Instant::now(),
        })
    }

    fn resolve_worker_exe(&self) -> Result<PathBuf, String> {
        if let Some(ref explicit) = self.config.worker_exe {
            if explicit.is_file() {
                return Ok(explicit.clone());
            }
            return Err(format!(
                "configured lyricsync-worker not found at {}",
                explicit.display()
            ));
        }

        if let Ok(curr) = std::env::current_exe()
            && let Some(dir) = curr.parent()
        {
            let sibling = dir.join(worker_binary_name());
            if sibling.is_file() {
                return Ok(sibling);
            }
        }

        let managed = self.paths.bin_dir().join(worker_binary_name());
        if managed.is_file() {
            return Ok(managed);
        }

        Err(format!(
            "lyricsync-worker executable not found in bin directory ({})",
            managed.display()
        ))
    }

    fn resolve_document_for_publish(
        &self,
        spotify_uri: &str,
        job_id: Option<&str>,
    ) -> Result<LyricsDocument, OrchestratorError> {
        // 1. Check active/recent completed job in RAM first.
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = &guard.current_job
                && job.request.track.spotify_uri == spotify_uri
                && (job_id.is_none() || job_id == Some(job.job_id.as_str()))
                && let Some(doc) = &job.document
            {
                return Ok(doc.clone());
            }
        }

        // 2. Fall back to `cache.sqlite` (`lyrics_cache` + `track_offsets`).
        let storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
        let Some(cached) = storage.get_lyrics(spotify_uri)? else {
            return Err(OrchestratorError::LyricsNotFoundForPublish(
                spotify_uri.to_owned(),
            ));
        };
        let offset_ms = storage
            .get_track_offset(spotify_uri)?
            .unwrap_or(0);
        reconstruct_document_from_cache(spotify_uri, &cached.lyricsfile_yaml, cached.sync_mode, offset_ms)
            .map_err(OrchestratorError::InvalidCachedLyrics)
    }

    fn update_job_status(&self, job_id: &str, status: PollJobStatus) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = guard.current_job.as_mut()
            && job.job_id == job_id
        {
            job.status = status;
        }
    }

    fn fail_job(
        &self,
        job_id: &str,
        uri: &str,
        message: String,
        neg_reason: Option<NegativeCacheReason>,
    ) {
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(job) = guard.current_job.as_mut()
                && job.job_id == job_id
            {
                job.status = PollJobStatus::Error {
                    message: message.clone(),
                };
            }
            if let Some(reason) = neg_reason {
                guard.negative_cache.insert(uri.to_owned(), reason);
            }
            guard.tray_status = TrayStatus::Idle;
        }
        self.notify_tray(TrayStatus::Idle);
        self.diag
            .error("orchestrator", format!("Job {job_id} failed: {message}"));
    }

    fn notify_tray(&self, status: TrayStatus) {
        let cb = self
            .tray_callback
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb(status);
        }
    }
}

/// Derives a concise display label for a document from its optional provider attribution
/// (defaulting to `"Local AI"` when locally aligned with no third-party attribution).
#[must_use]
pub fn derive_source_label(attribution: Option<&LyricsAttribution>) -> String {
    match attribution {
        Some(attr) => {
            let trimmed = attr.provider_name.trim();
            if trimmed.eq_ignore_ascii_case("Lyrics from Unison") {
                "Unison".to_owned()
            } else if trimmed.eq_ignore_ascii_case("NetEase Cloud Music") {
                "NetEase".to_owned()
            } else if trimmed.is_empty() {
                "Local AI".to_owned()
            } else {
                trimmed.to_owned()
            }
        }
        None => "Local AI".to_owned(),
    }
}

/// Reconstructs a [`LyricsDocument`] from cached Lyricsfile Draft 1.0 YAML + persisted `offset_ms`.
pub fn reconstruct_document_from_cache(
    spotify_uri: &str,
    lyricsfile_yaml: &str,
    sync_mode: SyncMode,
    offset_ms: i64,
) -> Result<LyricsDocument, String> {
    let parsed = parse_lyricsfile_yaml(lyricsfile_yaml).map_err(|e| e.to_string())?;
    let lines: Vec<SyncedLine> = parsed
        .lines
        .into_iter()
        .map(|line| {
            let end_ms = line.end_ms.unwrap_or_else(|| {
                line.words
                    .last()
                    .and_then(|w| w.end_ms)
                    .unwrap_or(line.start_ms)
            });
            let words = line
                .words
                .into_iter()
                .map(|w| SyncedWord {
                    text: w.text,
                    start_ms: w.start_ms,
                    end_ms: w.end_ms.unwrap_or(w.start_ms),
                    confidence: 1.0,
                })
                .collect();
            SyncedLine {
                start_ms: line.start_ms,
                end_ms,
                words,
                text: line.text,
            }
        })
        .collect();

    let effective_sync_mode = if lines.is_empty() {
        SyncMode::Unsynced
    } else {
        sync_mode
    };
    let instrumental = if !lines.is_empty() {
        false
    } else {
        parsed.metadata.instrumental.unwrap_or(false)
    };
    let source_label = Some(derive_source_label(parsed.metadata.attribution.as_ref()));

    Ok(LyricsDocument {
        track: TrackMetadata {
            spotify_uri: spotify_uri.to_owned(),
            track_name: parsed.metadata.title,
            artist_name: parsed.metadata.artist,
            album_name: parsed.metadata.album.unwrap_or_default(),
            duration_ms: parsed.metadata.duration_ms.unwrap_or(0),
            is_local: spotify_uri.starts_with(lyricsync_core::SPOTIFY_LOCAL_URI_PREFIX),
        },
        sync_mode: effective_sync_mode,
        source: LyricsSource::External,
        language: parsed.metadata.language,
        instrumental,
        offset_ms,
        lines,
        plain: parsed.plain.unwrap_or_default(),
        attribution: parsed.metadata.attribution,
        source_label,
        lrclib_publish_status: LrclibPublishStatus::NotApplicable,
    })
}

fn terminate_active_locked(guard: &mut OrchestratorInner) {
    if let Some(flag) = guard.active_cancel.take() {
        flag.store(true, Ordering::Relaxed);
    }
    if let Some(job) = guard.active_pass2_job.take() {
        let _ = job.terminate(1);
    }
    if let Some(job) = guard.active_aligner_job.take() {
        let _ = job.terminate(1);
    }
    if let Some(task) = guard.active_task.take() {
        task.abort();
    }
}

fn skipped_response(track_uri: String, reason: &str) -> StartSyncResponse {
    StartSyncResponse {
        accepted: false,
        skipped: true,
        skip_reason: Some(reason.to_owned()),
        job_id: None,
        track_uri,
        status: PollJobStatus::Skipped {
            reason: reason.to_owned(),
        },
    }
}

fn worker_binary_name() -> &'static str {
    #[cfg(windows)]
    {
        "lyricsync-worker.exe"
    }
    #[cfg(not(windows))]
    {
        "lyricsync-worker"
    }
}

fn configure_windows_worker_std_cmd(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

fn configure_windows_worker_tokio_cmd(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

#[cfg(test)]
mod tests {
    use lyricsync_text::LyricsFetcherConfig;

    use super::*;
    use crate::assets::AssetCatalog;

    fn sample_track(uri: &str, duration_ms: u64, is_local: bool) -> TrackMetadata {
        TrackMetadata {
            spotify_uri: uri.to_owned(),
            track_name: "Test Song".to_owned(),
            artist_name: "Test Artist".to_owned(),
            album_name: "Test Album".to_owned(),
            duration_ms,
            is_local,
        }
    }

    fn build_offline_orchestrator(tmp: &Path) -> Arc<SyncOrchestrator> {
        let paths = RuntimePaths::from_local_app_data(tmp).unwrap();
        paths.ensure_dirs().unwrap();
        let storage = Arc::new(Mutex::new(AgentStorage::open_from_paths(&paths).unwrap()));
        let diag = Arc::new(DiagnosticBuffer::new());
        let assets = Arc::new(AssetManager::new(paths.clone(), AssetCatalog::default(), Arc::clone(&diag)).unwrap());
        let fetcher = Arc::new(
            LyricsFetcher::with_clients(
                None,
                LyricsFetcherConfig {
                    netease_base_url: None,
                    qq_base_url: None,
                    ..LyricsFetcherConfig::default()
                },
            )
            .unwrap(),
        );
        let lrclib = Arc::new(LrclibClient::new().unwrap());
        let audio = Arc::new(
            AudioDownloader::new(AudioDownloaderConfig::from_runtime_paths(&paths)).unwrap(),
        );
        SyncOrchestrator::with_dependencies(
            paths,
            storage,
            assets,
            fetcher,
            lrclib,
            audio,
            diag,
            OrchestratorConfig::default(),
        )
    }

    #[test]
    fn negative_cache_caps_strictly_at_500_entries_with_fifo_eviction() {
        let mut nc = NegativeCache::default();
        for i in 0..600 {
            nc.insert(format!("spotify:track:{i:04}"), NegativeCacheReason::Instrumental);
            assert!(nc.len() <= MAX_NEGATIVE_CACHE_ENTRIES);
        }
        assert_eq!(nc.len(), 500);
        assert!(nc.get("spotify:track:0000").is_none());
        assert!(nc.get("spotify:track:0099").is_none());
        assert_eq!(
            nc.get("spotify:track:0100"),
            Some(NegativeCacheReason::Instrumental)
        );
        assert_eq!(
            nc.get("spotify:track:0599"),
            Some(NegativeCacheReason::Instrumental)
        );
    }

    #[tokio::test]
    async fn auto_sync_guards_skip_disabled_local_long_and_negative_cached_tracks() {
        let tmp = tempfile::tempdir().unwrap();
        let orch = build_offline_orchestrator(tmp.path());

        // 1. Local track -> skipped in auto mode
        let res_local = orch
            .start_sync(SyncRequest {
                trigger: SyncTrigger::Auto,
                track: sample_track("spotify:local:A:B:C:180", 180_000, true),
                spotify_unsynced_lyrics: None,
                resolved_static_lyrics: None,
                resolved_static_source: None,
                user_lyrics: None,
                force_pass2: false,
                ignore_instrumental: false,
                local_audio_path: None,
                lang_hint: None,
            })
            .unwrap();
        assert!(res_local.skipped);
        assert_eq!(
            res_local.skip_reason.as_deref(),
            Some("local_track_requires_audio_path")
        );

        // 2. Duration > 12m -> skipped in auto mode
        let res_long = orch
            .start_sync(SyncRequest {
                trigger: SyncTrigger::Auto,
                track: sample_track("spotify:track:long1", 13 * 60 * 1000, false),
                spotify_unsynced_lyrics: None,
                resolved_static_lyrics: None,
                resolved_static_source: None,
                user_lyrics: None,
                force_pass2: false,
                ignore_instrumental: false,
                local_audio_path: None,
                lang_hint: None,
            })
            .unwrap();
        assert!(res_long.skipped);
        assert_eq!(res_long.skip_reason.as_deref(), Some("duration_exceeds_12m"));

        // 3. Negative cache hit -> skipped in auto mode, bypassed in manual mode
        orch.record_negative_cache("spotify:track:inst1", NegativeCacheReason::Instrumental);
        let res_neg = orch
            .start_sync(SyncRequest {
                trigger: SyncTrigger::Auto,
                track: sample_track("spotify:track:inst1", 180_000, false),
                spotify_unsynced_lyrics: None,
                resolved_static_lyrics: None,
                resolved_static_source: None,
                user_lyrics: None,
                force_pass2: false,
                ignore_instrumental: false,
                local_audio_path: None,
                lang_hint: None,
            })
            .unwrap();
        assert!(res_neg.skipped);
        assert_eq!(res_neg.skip_reason.as_deref(), Some("instrumental"));

        // 4. auto_sync_enabled == false -> skipped in auto mode
        {
            let storage = orch.storage.lock().unwrap();
            storage
                .apply_settings_patch(&crate::settings::SettingsPatch {
                    auto_sync_enabled: Some(false),
                    ..Default::default()
                })
                .unwrap();
        }
        let res_disabled = orch
            .start_sync(SyncRequest {
                trigger: SyncTrigger::Auto,
                track: sample_track("spotify:track:normal1", 180_000, false),
                spotify_unsynced_lyrics: None,
                resolved_static_lyrics: None,
                resolved_static_source: None,
                user_lyrics: None,
                force_pass2: false,
                ignore_instrumental: false,
                local_audio_path: None,
                lang_hint: None,
            })
            .unwrap();
        assert!(res_disabled.skipped);
        assert_eq!(res_disabled.skip_reason.as_deref(), Some("auto_sync_disabled"));

        // 5. Manual trigger bypasses both auto_sync_enabled=false and negative cache!
        let res_manual = orch
            .start_sync(SyncRequest {
                trigger: SyncTrigger::Manual,
                track: sample_track("spotify:track:inst1", 180_000, false),
                spotify_unsynced_lyrics: None,
                resolved_static_lyrics: None,
                resolved_static_source: None,
                user_lyrics: None,
                force_pass2: false,
                ignore_instrumental: false,
                local_audio_path: None,
                lang_hint: None,
            })
            .unwrap();
        assert!(res_manual.accepted);
        assert!(!res_manual.skipped);
        assert!(orch.negative_cache_reason("spotify:track:inst1").is_none());
    }

    #[tokio::test]
    async fn auto_sync_transitions_to_needs_lyrics_input_without_downloading_audio_and_user_cancel_caches() {
        let tmp = tempfile::tempdir().unwrap();
        let orch = build_offline_orchestrator(tmp.path());

        let resp = orch
            .start_sync(SyncRequest {
                trigger: SyncTrigger::Auto,
                track: sample_track("spotify:track:nolyr1", 200_000, false),
                spotify_unsynced_lyrics: None,
                resolved_static_lyrics: None,
                resolved_static_source: None,
                user_lyrics: None,
                force_pass2: false,
                ignore_instrumental: false,
                local_audio_path: None,
                lang_hint: None,
            })
            .unwrap();
        assert!(resp.accepted);
        let job_id = resp.job_id.unwrap();

        // Wait briefly for offline fetcher to complete.
        for _ in 0..40 {
            let st = orch.get_status(Some(&job_id));
            if st.status == PollJobStatus::NeedsLyricsInput {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let st = orch.get_status(Some(&job_id));
        assert_eq!(st.status, PollJobStatus::NeedsLyricsInput);
        assert_eq!(
            orch.negative_cache_reason("spotify:track:nolyr1"),
            Some(NegativeCacheReason::LyricsNotFound)
        );

        // User-initiated cancel records `UserCancelled` in session negative cache.
        let cancel_resp = orch.cancel_sync(CancelRequest {
            job_id: Some(job_id),
            track_uri: Some("spotify:track:cancelme".to_owned()),
            user_initiated: true,
        });
        assert!(cancel_resp.ok);
        assert!(cancel_resp.added_to_negative_cache);
        assert_eq!(
            orch.negative_cache_reason("spotify:track:cancelme"),
            Some(NegativeCacheReason::UserCancelled)
        );
    }
}
