//! Shared domain types, HTTP polling statuses, and `%LOCALAPPDATA%\LyricSync\` path contracts.

use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Directory name strictly under `%LOCALAPPDATA%` holding all LyricSync runtime state.
pub const APP_DIR_NAME: &str = "LyricSync";

/// Spotify URI prefix for catalog tracks.
pub const SPOTIFY_TRACK_URI_PREFIX: &str = "spotify:track:";

/// Spotify URI prefix for local files.
pub const SPOTIFY_LOCAL_URI_PREFIX: &str = "spotify:local:";

/// Track metadata reported by the Spotify desktop client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackMetadata {
    /// Spotify URI (`spotify:track:...` or `spotify:local:...`).
    pub spotify_uri: String,
    /// Track title.
    pub track_name: String,
    /// Primary artist (or comma-separated artists).
    pub artist_name: String,
    /// Album title (may be empty for local files or singles).
    pub album_name: String,
    /// Track duration in milliseconds.
    pub duration_ms: u64,
    /// Whether Spotify reports this item as a local file.
    pub is_local: bool,
}

impl TrackMetadata {
    /// Returns `true` if this track is local (either `is_local` is set or URI starts with
    /// `spotify:local:`). Local tracks must never be published to LRCLIB.
    #[must_use]
    pub fn is_local_track(&self) -> bool {
        self.is_local || self.spotify_uri.starts_with(SPOTIFY_LOCAL_URI_PREFIX)
    }

    /// Returns `true` if `spotify_uri` matches a known Spotify track or local URI prefix with a
    /// non-empty identifier suffix.
    #[must_use]
    pub fn has_valid_spotify_uri(&self) -> bool {
        if let Some(rest) = self.spotify_uri.strip_prefix(SPOTIFY_TRACK_URI_PREFIX) {
            !rest.is_empty()
        } else if let Some(rest) = self.spotify_uri.strip_prefix(SPOTIFY_LOCAL_URI_PREFIX) {
            !rest.is_empty()
        } else {
            false
        }
    }

    /// Track duration rounded to the nearest whole second (matching `ProviderLRCLIB.js`).
    #[must_use]
    pub fn duration_secs_rounded(&self) -> u64 {
        (self.duration_ms.saturating_add(500)) / 1000
    }

    /// Track duration in seconds as `f64`.
    #[must_use]
    pub fn duration_secs_f64(&self) -> f64 {
        self.duration_ms as f64 / 1000.0
    }

    /// Returns `true` if the track title or album name explicitly contains an instrumental tag
    /// (`Instrumental`, `Minus`, `Karaoke`, `Type Beat`, or Cyrillic equivalents) on word boundaries.
    #[must_use]
    pub fn has_explicit_instrumental_metadata(&self) -> bool {
        has_explicit_instrumental_tag(&self.track_name)
            || has_explicit_instrumental_tag(&self.album_name)
    }
}

/// Checks whether `text` contains an explicit instrumental/karaoke/minus/type-beat tag on whole-word
/// boundaries (case-insensitive), avoiding false positives such as `"Heartbeat"` or `"Beat It"`.
#[must_use]
pub fn has_explicit_instrumental_tag(text: &str) -> bool {
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();

    for pair in words.windows(2) {
        if pair[0] == "type" && pair[1] == "beat" {
            return true;
        }
    }

    words.iter().any(|word| {
        matches!(
            word.as_str(),
            "instrumental"
                | "minus"
                | "karaoke"
                | "инструментал"
                | "минус"
                | "минусовка"
                | "караоке"
        )
    })
}

/// A single word- or token-level timed unit produced by forced alignment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncedWord {
    /// Word text. For spaced languages, trailing spaces are preserved verbatim (e.g. `"This "`).
    pub text: String,
    /// Word start timestamp in milliseconds.
    pub start_ms: u64,
    /// Word end timestamp in milliseconds.
    pub end_ms: u64,
    /// Mean CTC alignment confidence in `[0.0, 1.0]`.
    pub confidence: f32,
}

impl SyncedWord {
    /// Duration of this word in milliseconds (`end_ms - start_ms`, saturating at 0).
    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        self.end_ms.saturating_sub(self.start_ms)
    }
}

/// A single synchronized lyric line with optional word-level karaoke timings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncedLine {
    /// Line start timestamp in milliseconds.
    pub start_ms: u64,
    /// Line end timestamp in milliseconds.
    pub end_ms: u64,
    /// Optional word-level timings belonging to this line.
    #[serde(default)]
    pub words: Vec<SyncedWord>,
    /// Full display text of the line.
    pub text: String,
}

impl SyncedLine {
    /// Duration of this line in milliseconds (`end_ms - start_ms`, saturating at 0).
    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        self.end_ms.saturating_sub(self.start_ms)
    }
}

/// Granularity of synchronized lyrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    WordSynced,
    LineSynced,
    Unsynced,
}

impl SyncMode {
    /// Stable lowercase snake_case representation used in SQLite and JSON.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WordSynced => "word_synced",
            Self::LineSynced => "line_synced",
            Self::Unsynced => "unsynced",
        }
    }

    /// Returns `true` only for synchronized modes (`WordSynced` or `LineSynced`).
    #[must_use]
    pub const fn is_synced(self) -> bool {
        matches!(self, Self::WordSynced | Self::LineSynced)
    }
}

impl fmt::Display for SyncMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Error returned when parsing a [`SyncMode`] from an unknown string.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid sync mode: {0:?}")]
pub struct ParseSyncModeError(pub String);

impl FromStr for SyncMode {
    type Err = ParseSyncModeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "word_synced" | "WordSynced" | "word" => Ok(Self::WordSynced),
            "line_synced" | "LineSynced" | "line" => Ok(Self::LineSynced),
            "unsynced" | "Unsynced" | "static" | "plain" => Ok(Self::Unsynced),
            other => Err(ParseSyncModeError(other.to_owned())),
        }
    }
}

/// Provenance of the unsynchronized text lyrics used as alignment input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LyricsSource {
    SpotifyUnsynced,
    LrclibPlain,
    External,
    UserPasted,
}

impl LyricsSource {
    /// Stable lowercase snake_case name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SpotifyUnsynced => "spotify_unsynced",
            Self::LrclibPlain => "lrclib_plain",
            Self::External => "external",
            Self::UserPasted => "user_pasted",
        }
    }

    /// All [`LyricsSource`] variants represent human-authored text sources (not ASR).
    #[must_use]
    pub const fn is_text_source(self) -> bool {
        true
    }
}

impl fmt::Display for LyricsSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Optional attribution / credit metadata required by external lyrics providers
/// (e.g. `lrc.red`, `Unison`, `Better Lyrics`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsAttribution {
    /// Human-readable provider name (e.g. `"lrc.red"`, `"Lyrics from Unison"`, `"Better Lyrics"`).
    pub provider_name: String,
    /// Optional clickable provider or song page URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_url: Option<String>,
    /// Optional community submitter / curator display name (e.g. from Unison).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitter_name: Option<String>,
    /// Optional clickable submitter / curator profile URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submitter_url: Option<String>,
}

/// Publishing lifecycle status of locally aligned lyrics to LRCLIB.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum LrclibPublishStatus {
    /// Third-party pre-synced lyrics or `spotify:local:` tracks (never uploaded to LRCLIB).
    #[default]
    NotApplicable,
    /// Proof-of-Work / `POST /api/publish` is currently in progress in the background.
    Publishing,
    /// Successfully published to LRCLIB and shared for everyone.
    Published,
    /// Local alignment is saved locally and held for user review before publishing.
    HeldForReview {
        #[serde(default)]
        reasons: Vec<String>,
    },
    /// Background or manual publish attempt failed (user may retry manually).
    Failed,
}

impl LrclibPublishStatus {
    /// Returns `true` when the document has been published to LRCLIB.
    #[must_use]
    pub const fn is_published(&self) -> bool {
        matches!(self, Self::Published)
    }

    /// Returns `true` when publishing is currently in flight.
    #[must_use]
    pub const fn is_publishing(&self) -> bool {
        matches!(self, Self::Publishing)
    }

    /// Returns `true` when held for manual review before publishing.
    #[must_use]
    pub const fn is_held_for_review(&self) -> bool {
        matches!(self, Self::HeldForReview { .. })
    }

    /// Returns review hold reasons when in [`Self::HeldForReview`].
    #[must_use]
    pub fn held_reasons(&self) -> &[String] {
        match self {
            Self::HeldForReview { reasons } => reasons.as_slice(),
            _ => &[],
        }
    }
}

/// Complete synchronized lyrics document shared across alignment, caching, serialization, and UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LyricsDocument {
    /// Track metadata associated with this document.
    pub track: TrackMetadata,
    /// Synchronization granularity (`WordSynced`, `LineSynced`, or `Unsynced` when `lines` is empty).
    pub sync_mode: SyncMode,
    /// Origin of the source lyric text.
    pub source: LyricsSource,
    /// Optional BCP-47 / ISO-639 language tag (e.g. `"en"`, `"ja"`, `"ar"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Whether this track is explicitly marked instrumental.
    #[serde(default)]
    pub instrumental: bool,
    /// Manual user playback timing offset in milliseconds.
    #[serde(default)]
    pub offset_ms: i64,
    /// Ordered synchronized lyric lines.
    #[serde(default)]
    pub lines: Vec<SyncedLine>,
    /// Unsynchronized plain lyrics text.
    #[serde(default)]
    pub plain: String,
    /// Optional provider attribution credits rendered at the bottom of the lyrics view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<LyricsAttribution>,
    /// Human-readable source label (e.g. `"Spotify"`, `"Apple Music"`, `"lrc.red"`, `"Unison"`,
    /// `"LRCLIB"`, `"Local AI"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    /// Current LRCLIB publishing status for this document.
    #[serde(default)]
    pub lrclib_publish_status: LrclibPublishStatus,
}

impl LyricsDocument {
    /// Returns the plain text lyrics, falling back to joining `lines` with `\n` if `plain` is empty.
    #[must_use]
    pub fn effective_plain(&self) -> String {
        if !self.plain.is_empty() {
            return self.plain.clone();
        }
        self.lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Returns `true` only when `lines` is non-empty and `sync_mode` is synchronized.
    #[must_use]
    pub fn has_synced_lines(&self) -> bool {
        !self.lines.is_empty() && self.sync_mode.is_synced()
    }

    /// Returns `true` when this document carries any non-empty lyric content (synced or plain).
    #[must_use]
    pub fn has_non_empty_lyrics(&self) -> bool {
        !self.lines.is_empty() || !self.plain.trim().is_empty()
    }

    /// Effective sync mode guaranteeing empty documents are NEVER labeled `LineSynced` or `WordSynced`.
    #[must_use]
    pub fn effective_sync_mode(&self) -> SyncMode {
        if self.lines.is_empty() {
            SyncMode::Unsynced
        } else {
            self.sync_mode
        }
    }
}

/// State machine reported over loopback HTTP for polling by the Spicetify Custom App UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SyncJobStatus {
    Idle,
    DownloadingModel { progress: f32 },
    FetchingLyrics,
    FetchingAudio,
    AligningPass1,
    SeparatingVocals,
    AligningPass2,
    Ready,
    NeedsLyricsInput,
    Error { message: String },
}

impl SyncJobStatus {
    /// Convenience constructor for [`SyncJobStatus::Error`].
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self::Error {
            message: message.into(),
        }
    }

    /// Convenience constructor for [`SyncJobStatus::DownloadingModel`], clamping `progress` to `[0.0, 1.0]`.
    #[must_use]
    pub fn downloading_model(progress: f32) -> Self {
        let clamped = if progress.is_finite() {
            progress.clamp(0.0, 1.0)
        } else {
            0.0
        };
        Self::DownloadingModel { progress: clamped }
    }
}

/// Errors encountered when resolving or validating [`RuntimePaths`].
#[derive(Debug, Error)]
pub enum RuntimePathError {
    #[error("LOCALAPPDATA environment variable is missing or empty")]
    MissingLocalAppData,

    #[error("LOCALAPPDATA must be an absolute path without parent traversal: {0:?}")]
    InvalidBasePath(PathBuf),

    #[error("relative path escapes %LOCALAPPDATA%\\LyricSync\\ root: {0:?}")]
    PathEscape(PathBuf),

    #[error("failed to create runtime directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Strict filesystem layout resolver rooted at `%LOCALAPPDATA%\LyricSync\`.
///
/// Layout:
/// - `<root>\bin\`
/// - `<root>\cache\models\`
/// - `<root>\cache\dicts\`
/// - `<root>\cache\cache.sqlite`
/// - `<root>\install_manifest.json`
/// - `<root>\auth.key`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimePaths {
    root: PathBuf,
}

impl RuntimePaths {
    /// Resolves runtime paths strictly under `%LOCALAPPDATA%\LyricSync\`.
    pub fn resolve() -> Result<Self, RuntimePathError> {
        let raw = std::env::var_os("LOCALAPPDATA").ok_or(RuntimePathError::MissingLocalAppData)?;
        if raw.is_empty() {
            return Err(RuntimePathError::MissingLocalAppData);
        }
        Self::from_local_app_data(PathBuf::from(raw))
    }

    /// Resolves runtime paths under `<local_app_data>\LyricSync\`.
    ///
    /// Rejects empty, whitespace-only, relative, or parent-traversing (`..`) base paths.
    pub fn from_local_app_data(local_app_data: impl AsRef<Path>) -> Result<Self, RuntimePathError> {
        let base = local_app_data.as_ref();
        if base.as_os_str().is_empty()
            || base.to_string_lossy().trim().is_empty()
            || !base.is_absolute()
            || base
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(RuntimePathError::InvalidBasePath(base.to_path_buf()));
        }
        Ok(Self {
            root: base.join(APP_DIR_NAME),
        })
    }

    /// Constructs a [`RuntimePaths`] rooted directly at `root` (primarily for isolated tests).
    pub fn from_root(root: impl AsRef<Path>) -> Result<Self, RuntimePathError> {
        let root = root.as_ref();
        if root.as_os_str().is_empty()
            || !root.is_absolute()
            || root
                .components()
                .any(|c| matches!(c, Component::ParentDir))
        {
            return Err(RuntimePathError::InvalidBasePath(root.to_path_buf()));
        }
        Ok(Self {
            root: root.to_path_buf(),
        })
    }

    /// `%LOCALAPPDATA%\LyricSync`
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `%LOCALAPPDATA%\LyricSync\bin`
    #[must_use]
    pub fn bin_dir(&self) -> PathBuf {
        self.root.join("bin")
    }

    /// `%LOCALAPPDATA%\LyricSync\cache`
    #[must_use]
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }

    /// `%LOCALAPPDATA%\LyricSync\cache\models`
    #[must_use]
    pub fn models_dir(&self) -> PathBuf {
        self.cache_dir().join("models")
    }

    /// `%LOCALAPPDATA%\LyricSync\cache\dicts`
    #[must_use]
    pub fn dicts_dir(&self) -> PathBuf {
        self.cache_dir().join("dicts")
    }

    /// `%LOCALAPPDATA%\LyricSync\cache\staging`
    #[must_use]
    pub fn staging_dir(&self) -> PathBuf {
        self.cache_dir().join("staging")
    }

    /// `%LOCALAPPDATA%\LyricSync\cache\cache.sqlite`
    #[must_use]
    pub fn cache_db_path(&self) -> PathBuf {
        self.cache_dir().join("cache.sqlite")
    }

    /// `%LOCALAPPDATA%\LyricSync\install_manifest.json`
    #[must_use]
    pub fn install_manifest_path(&self) -> PathBuf {
        self.root.join("install_manifest.json")
    }

    /// `%LOCALAPPDATA%\LyricSync\auth.key`
    #[must_use]
    pub fn auth_key_path(&self) -> PathBuf {
        self.root.join("auth.key")
    }

    /// Safely resolves a relative path inside the runtime root, rejecting absolute paths and `..`.
    pub fn resolve_child(&self, relative: impl AsRef<Path>) -> Result<PathBuf, RuntimePathError> {
        let rel = relative.as_ref();
        if rel.is_absolute()
            || rel.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err(RuntimePathError::PathEscape(rel.to_path_buf()));
        }
        Ok(self.root.join(rel))
    }

    /// Checks lexically whether `candidate` stays strictly within `self.root` without `..` traversal.
    #[must_use]
    pub fn is_within_root(&self, candidate: &Path) -> bool {
        if candidate
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        {
            return false;
        }
        candidate.starts_with(&self.root)
    }

    /// Creates the required directory hierarchy under `%LOCALAPPDATA%\LyricSync\`.
    pub fn ensure_dirs(&self) -> Result<(), RuntimePathError> {
        for dir in [
            self.root.clone(),
            self.bin_dir(),
            self.cache_dir(),
            self.models_dir(),
            self.dicts_dir(),
        ] {
            std::fs::create_dir_all(&dir).map_err(|source| RuntimePathError::CreateDir {
                path: dir,
                source,
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_metadata_local_and_uri_helpers() {
        let catalog = TrackMetadata {
            spotify_uri: "spotify:track:4uLU6hMCjMI75M1A2tKUQC".to_owned(),
            track_name: "Never Gonna Give You Up".to_owned(),
            artist_name: "Rick Astley".to_owned(),
            album_name: "Whenever You Need Somebody".to_owned(),
            duration_ms: 213_573,
            is_local: false,
        };
        assert!(!catalog.is_local_track());
        assert!(catalog.has_valid_spotify_uri());
        assert_eq!(catalog.duration_secs_rounded(), 214);

        let local_by_uri = TrackMetadata {
            spotify_uri: "spotify:local:Artist:Album:Track:200".to_owned(),
            is_local: false,
            ..catalog.clone()
        };
        assert!(local_by_uri.is_local_track());
        assert!(local_by_uri.has_valid_spotify_uri());

        let local_by_flag = TrackMetadata {
            is_local: true,
            ..catalog
        };
        assert!(local_by_flag.is_local_track());
    }

    #[test]
    fn sync_job_status_json_serialization() {
        let dl = SyncJobStatus::downloading_model(0.75);
        let json = serde_json::to_string(&dl).unwrap();
        assert!(json.contains("\"state\":\"downloading_model\""));
        assert!(json.contains("0.75"));
        let parsed: SyncJobStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, dl);

        let err = SyncJobStatus::error("alignment failed");
        let err_json = serde_json::to_string(&err).unwrap();
        assert!(err_json.contains("\"state\":\"error\""));
        assert_eq!(serde_json::from_str::<SyncJobStatus>(&err_json).unwrap(), err);

        for status in [
            SyncJobStatus::Idle,
            SyncJobStatus::FetchingLyrics,
            SyncJobStatus::FetchingAudio,
            SyncJobStatus::AligningPass1,
            SyncJobStatus::SeparatingVocals,
            SyncJobStatus::AligningPass2,
            SyncJobStatus::Ready,
            SyncJobStatus::NeedsLyricsInput,
        ] {
            let encoded = serde_json::to_string(&status).unwrap();
            let decoded: SyncJobStatus = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, status);
        }
    }

    #[test]
    fn runtime_paths_strict_layout_and_containment() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();

        assert_eq!(paths.root(), tmp.path().join("LyricSync"));
        assert_eq!(paths.bin_dir(), tmp.path().join("LyricSync").join("bin"));
        assert_eq!(
            paths.models_dir(),
            tmp.path().join("LyricSync").join("cache").join("models")
        );
        assert_eq!(
            paths.dicts_dir(),
            tmp.path().join("LyricSync").join("cache").join("dicts")
        );
        assert_eq!(
            paths.staging_dir(),
            tmp.path().join("LyricSync").join("cache").join("staging")
        );
        assert_eq!(
            paths.cache_db_path(),
            tmp.path()
                .join("LyricSync")
                .join("cache")
                .join("cache.sqlite")
        );
        assert_eq!(
            paths.install_manifest_path(),
            tmp.path().join("LyricSync").join("install_manifest.json")
        );
        assert_eq!(
            paths.auth_key_path(),
            tmp.path().join("LyricSync").join("auth.key")
        );

        assert!(paths.is_within_root(&paths.cache_db_path()));
        assert!(!paths.is_within_root(tmp.path()));
        assert!(!paths.is_within_root(&paths.root().join("..").join("escape")));

        assert!(paths.resolve_child(Path::new("../escape")).is_err());
        assert!(paths.resolve_child(tmp.path()).is_err());
        assert_eq!(
            paths.resolve_child("cache/models/aligner.onnx").unwrap(),
            paths.models_dir().join("aligner.onnx")
        );

        assert!(RuntimePaths::from_local_app_data("relative/path").is_err());
        assert!(RuntimePaths::from_local_app_data("").is_err());

        paths.ensure_dirs().unwrap();
        assert!(paths.bin_dir().is_dir());
        assert!(paths.models_dir().is_dir());
        assert!(paths.dicts_dir().is_dir());
    }

    #[test]
    fn lrclib_publish_status_and_explicit_instrumental_metadata_behave_cleanly() {
        assert_eq!(
            serde_json::to_string(&LrclibPublishStatus::NotApplicable).unwrap(),
            "\"NotApplicable\""
        );
        assert_eq!(
            serde_json::to_string(&LrclibPublishStatus::Publishing).unwrap(),
            "\"Publishing\""
        );
        assert_eq!(
            serde_json::to_string(&LrclibPublishStatus::Published).unwrap(),
            "\"Published\""
        );
        assert_eq!(
            serde_json::to_string(&LrclibPublishStatus::Failed).unwrap(),
            "\"Failed\""
        );
        let held = LrclibPublishStatus::HeldForReview {
            reasons: vec!["LowMeanConfidence".to_owned()],
        };
        let held_json = serde_json::to_string(&held).unwrap();
        assert!(held_json.contains("\"HeldForReview\""));
        assert!(held_json.contains("LowMeanConfidence"));
        assert_eq!(
            serde_json::from_str::<LrclibPublishStatus>(&held_json).unwrap(),
            held
        );

        assert!(has_explicit_instrumental_tag("Track (Instrumental)"));
        assert!(has_explicit_instrumental_tag("Song - Karaoke Version"));
        assert!(has_explicit_instrumental_tag("Track (Minus One)"));
        assert!(has_explicit_instrumental_tag("Drake Type Beat"));
        assert!(has_explicit_instrumental_tag("Песня (Минус)"));
        assert!(!has_explicit_instrumental_tag("Beat It"));
        assert!(!has_explicit_instrumental_tag("Не забывай"));
        assert!(!has_explicit_instrumental_tag("Heartbeat"));

        assert_eq!(SyncMode::from_str("unsynced").unwrap(), SyncMode::Unsynced);
        assert!(!SyncMode::Unsynced.is_synced());
        assert!(SyncMode::LineSynced.is_synced());
        assert!(SyncMode::WordSynced.is_synced());
    }
}
