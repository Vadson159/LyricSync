//! Zero-clutter audio acquisition cascade, in-RAM HLS `.m3u8` assembler, and local file loader.
//!
//! Core guarantees:
//! - Invokes unpacked `--onedir` `yt-dlp` strictly from
//!   `%LOCALAPPDATA%\LyricSync\bin\yt-dlp\yt-dlp.exe` with `PYTHONDONTWRITEBYTECODE=1` and
//!   `--no-cache-dir --no-part --ignore-config --quiet --no-warnings` (never `--onefile`).
//! - Detects and passes `QuickJS-NG` from `%LOCALAPPDATA%\LyricSync\bin\qjs.exe` via
//!   `--js-runtimes quickjs:<path>` without hardcoding deprecated `player_client` flags.
//! - Enforces a strict `±1.5s` duration match against Spotify metadata across SoundCloud,
//!   Bandcamp, and YouTube Music (Art Track / Songs), preferring non-fragmented audio streams
//!   (WebM Opus or M4A AAC-LC) when available.
//! - Enforces a hard 25 MiB in-RAM download cap via [`std::io::Read::take`] (`25 MiB + 1`) into
//!   `Cursor<Vec<u8>>` with zero temporary audio files written to SSD.
//! - Assembles SoundCloud HLS `.m3u8` audio segments (ADTS/MP3/fMP4) purely in RAM under the same
//!   25 MiB cap and 12-minute duration ceiling.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use lyricsync_core::{DEFAULT_USER_AGENT, RuntimePaths, TrackMetadata};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, USER_AGENT};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Hard maximum encoded audio payload size permitted in RAM: 25 MiB (`26,214,400` bytes).
pub const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;

/// Hard maximum audio track duration permitted: 12 minutes (`720.0` seconds).
pub const MAX_AUDIO_DURATION_SECS: f64 = 12.0 * 60.0;

/// Strict maximum duration delta (`±1.5s`) between Spotify metadata and an online audio candidate.
pub const MAX_DURATION_DELTA_SECS: f64 = 1.5;

/// Maximum HLS `.m3u8` manifest size in bytes (2 MiB safety cap).
pub const MAX_HLS_MANIFEST_BYTES: usize = 2 * 1024 * 1024;

/// Maximum Bandcamp HTML search page size in bytes (2 MiB safety cap).
const MAX_SEARCH_HTML_BYTES: usize = 2 * 1024 * 1024;

/// Default HTTP request timeout for audio streaming and HLS segment fetches.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Default `yt-dlp` subprocess timeout for metadata search or stream pipe.
pub const DEFAULT_YT_DLP_TIMEOUT: Duration = Duration::from_secs(45);

/// Mandatory zero-clutter CLI flags passed to unpacked `--onedir` `yt-dlp`.
pub const YT_DLP_BASE_FLAGS: [&str; 5] = [
    "--no-cache-dir",
    "--no-part",
    "--ignore-config",
    "--quiet",
    "--no-warnings",
];

/// Environment variable disabling `.pyc` writes next to the unpacked `--onedir` `yt-dlp` binary.
pub const PYTHON_NO_BYTECODE_ENV: &str = "PYTHONDONTWRITEBYTECODE";

/// Default Bandcamp track search base URL.
pub const DEFAULT_BANDCAMP_SEARCH_URL: &str = "https://bandcamp.com/search";

/// Keywords indicating an alternate audio version that should be rejected unless present in the
/// Spotify track title or album name.
const VARIANT_GUARD_TOKENS: [&str; 15] = [
    "live",
    "remix",
    "instrumental",
    "karaoke",
    "cover",
    "sped up",
    "speed up",
    "slowed",
    "reverb",
    "nightcore",
    "8d",
    "acapella",
    "a cappella",
    "reaction",
    "tutorial",
];

/// Errors produced during audio discovery, downloading, HLS assembly, or local file loading.
#[derive(Debug, Error)]
pub enum DownloadError {
    #[error("unpacked --onedir yt-dlp executable not found at {0}")]
    MissingYtDlp(PathBuf),

    #[error("invalid yt-dlp path (must be unpacked --onedir binary under bin\\yt-dlp\\): {0}")]
    InvalidYtDlpPath(PathBuf),

    #[error("audio payload exceeded hard {max_bytes}-byte RAM limit")]
    SizeLimitExceeded { max_bytes: usize },

    #[error(
        "audio duration {duration_secs:.2}s exceeds {max_secs:.0}s (12-minute) safety limit"
    )]
    DurationExceeded { duration_secs: f64, max_secs: f64 },

    #[error("no audio source matched within ±{max_delta_secs:.1}s of {target_secs:.2}s")]
    NoMatchingCandidate {
        target_secs: f64,
        max_delta_secs: f64,
    },

    #[error("candidate had no playable non-video audio format")]
    NoPlayableFormat,

    #[error("yt-dlp process failed (exit={code:?}): {stderr}")]
    YtDlpFailed { code: Option<i32>, stderr: String },

    #[error("yt-dlp timed out after {0:?}")]
    YtDlpTimeout(Duration),

    #[error("failed to parse yt-dlp JSON output: {0}")]
    JsonParse(#[from] serde_json::Error),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("HTTP status {status} while fetching {url}")]
    HttpStatus { status: u16, url: String },

    #[error("invalid URL {url:?}: {reason}")]
    InvalidUrl { url: String, reason: String },

    #[error("invalid HLS manifest: {0}")]
    InvalidHlsManifest(String),

    #[error("encrypted HLS playlist ({method}) is not supported")]
    EncryptedHls { method: String },

    #[error("local audio file not found or not a regular file: {0}")]
    LocalFileNotFound(PathBuf),

    #[error("audio stream was empty")]
    EmptyPayload,

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Origin platform of an acquired audio payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioSource {
    SoundCloud,
    Bandcamp,
    YouTubeMusic,
    LocalFile,
}

/// Classified transport + container/codec tier for a `yt-dlp` format entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioStreamKind {
    /// Non-fragmented progressive WebM Opus (highest preference: native 16 kHz decode for Pass 1).
    DirectWebmOpus,
    /// Non-fragmented progressive M4A/MP4 AAC-LC / HE-AAC.
    DirectM4aAac,
    /// Other non-fragmented progressive audio (Ogg Opus/Vorbis, MP3, FLAC, WAV, ADTS AAC).
    DirectOtherAudio,
    /// HLS `.m3u8` audio playlist (e.g. SoundCloud HLS AAC/MP3) assembled purely in RAM.
    HlsAudio,
}

impl AudioStreamKind {
    /// Returns `true` if this format is a non-fragmented direct HTTP stream.
    #[must_use]
    pub const fn is_non_fragmented(self) -> bool {
        !matches!(self, Self::HlsAudio)
    }

    /// Returns `true` if this format is one of the top preferred non-fragmented formats
    /// (WebM Opus or M4A AAC-LC).
    #[must_use]
    pub const fn is_preferred_non_fragmented(self) -> bool {
        matches!(self, Self::DirectWebmOpus | Self::DirectM4aAac)
    }
}

/// Resolved executable paths under `%LOCALAPPDATA%\LyricSync\bin\`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalToolPaths {
    /// Unpacked `--onedir` `yt-dlp.exe` (`%LOCALAPPDATA%\LyricSync\bin\yt-dlp\yt-dlp.exe`).
    pub yt_dlp_exe: PathBuf,
    /// Optional `QuickJS-NG` binary (`%LOCALAPPDATA%\LyricSync\bin\qjs.exe`).
    pub quickjs_exe: PathBuf,
}

impl ExternalToolPaths {
    /// Derives tool locations strictly from [`RuntimePaths`] (`%LOCALAPPDATA%\LyricSync\`).
    #[must_use]
    pub fn from_runtime_paths(paths: &RuntimePaths) -> Self {
        let bin = paths.bin_dir();
        Self {
            yt_dlp_exe: bin.join("yt-dlp").join("yt-dlp.exe"),
            quickjs_exe: bin.join("qjs.exe"),
        }
    }

    /// Returns `Some(&Path)` when `qjs.exe` is present on disk.
    #[must_use]
    pub fn detected_quickjs(&self) -> Option<&Path> {
        if self.quickjs_exe.is_file() {
            Some(self.quickjs_exe.as_path())
        } else {
            None
        }
    }

    /// Verifies that `yt-dlp.exe` exists and resides inside an unpacked `yt-dlp` `--onedir`
    /// directory rather than a temp `--onefile` location.
    pub fn validate_yt_dlp(&self) -> Result<&Path, DownloadError> {
        let exe = self.yt_dlp_exe.as_path();
        let parent_name = exe
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !parent_name.eq_ignore_ascii_case("yt-dlp") {
            return Err(DownloadError::InvalidYtDlpPath(exe.to_path_buf()));
        }
        if !exe.is_file() {
            return Err(DownloadError::MissingYtDlp(exe.to_path_buf()));
        }
        Ok(exe)
    }
}

/// Builds the zero-clutter base argument vector for unpacked `--onedir` `yt-dlp`.
///
/// Includes:
/// - `--no-cache-dir --no-part --ignore-config --quiet --no-warnings`
/// - `--js-runtimes quickjs:<path>` whenever `quickjs_exe` is provided
///
/// Explicitly never emits deprecated `player_client` overrides such as `android_vr`.
#[must_use]
pub fn build_yt_dlp_base_args(quickjs_exe: Option<&Path>) -> Vec<String> {
    let mut args: Vec<String> = YT_DLP_BASE_FLAGS.iter().map(|s| (*s).to_owned()).collect();
    if let Some(qjs) = quickjs_exe {
        args.push("--js-runtimes".to_owned());
        args.push(format!("quickjs:{}", qjs.display()));
    }
    args
}

/// Configures a [`std::process::Command`] to run unpacked `--onedir` `yt-dlp` with zero clutter.
pub fn configure_yt_dlp_command(
    yt_dlp_exe: &Path,
    quickjs_exe: Option<&Path>,
    extra_args: &[String],
) -> Command {
    let mut cmd = Command::new(yt_dlp_exe);
    cmd.env(PYTHON_NO_BYTECODE_ENV, "1");
    cmd.args(build_yt_dlp_base_args(quickjs_exe));
    cmd.args(extra_args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Reads at most `max_bytes` from `reader` into an in-memory [`Cursor<Vec<u8>>`] by enforcing
/// `Read::take(max_bytes + 1)` directly on the stream.
///
/// Never trusts external content-length headers or `filesize: null` metadata and never writes
/// temporary files to disk. Immediately returns [`DownloadError::SizeLimitExceeded`] if byte
/// `max_bytes + 1` is encountered.
pub fn read_bounded_to_cursor<R: Read>(
    reader: R,
    max_bytes: usize,
) -> Result<Cursor<Vec<u8>>, DownloadError> {
    let limit = (max_bytes as u64).saturating_add(1);
    let mut limited = reader.take(limit);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 64 * 1024];

    loop {
        let n = limited.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > max_bytes {
            return Err(DownloadError::SizeLimitExceeded { max_bytes });
        }
        buf.extend_from_slice(&chunk[..n]);
    }

    if buf.is_empty() {
        return Err(DownloadError::EmptyPayload);
    }
    Ok(Cursor::new(buf))
}

/// Raw `yt-dlp -j` format entry subset used for stream selection.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct YtDlpFormat {
    #[serde(default)]
    pub format_id: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub manifest_url: Option<String>,
    #[serde(default)]
    pub ext: Option<String>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub acodec: Option<String>,
    #[serde(default)]
    pub vcodec: Option<String>,
    #[serde(default)]
    pub abr: Option<f64>,
    #[serde(default)]
    pub tbr: Option<f64>,
    #[serde(default)]
    pub asr: Option<u32>,
    #[serde(default)]
    pub filesize: Option<u64>,
    #[serde(default)]
    pub filesize_approx: Option<u64>,
    #[serde(default)]
    pub http_headers: HashMap<String, String>,
}

/// Raw `yt-dlp -j` track metadata entry subset.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct YtDlpEntry {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub track: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub uploader: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub webpage_url: Option<String>,
    #[serde(default)]
    pub original_url: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub ext: Option<String>,
    #[serde(default)]
    pub protocol: Option<String>,
    #[serde(default)]
    pub acodec: Option<String>,
    #[serde(default)]
    pub vcodec: Option<String>,
    #[serde(default)]
    pub extractor_key: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub formats: Vec<YtDlpFormat>,
    #[serde(default)]
    pub http_headers: HashMap<String, String>,
}

/// Selected playable format chosen from a [`YtDlpEntry`].
#[derive(Debug, Clone)]
pub struct SelectedFormat {
    pub format_id: String,
    pub stream_url: String,
    pub kind: AudioStreamKind,
    pub ext: Option<String>,
    pub acodec: Option<String>,
    pub bitrate_kbps: f64,
    pub http_headers: HashMap<String, String>,
}

/// A duration-verified, scored candidate ready for download.
#[derive(Debug, Clone)]
pub struct SelectedCandidate {
    pub source: AudioSource,
    pub title: String,
    pub webpage_url: Option<String>,
    pub duration_secs: f64,
    pub duration_delta_secs: f64,
    pub score: i32,
    pub format: SelectedFormat,
}

/// In-RAM audio payload ready for pure-Rust decoding (`crate::decode`).
#[derive(Debug, Clone)]
pub struct DownloadedAudio {
    /// Encoded audio bytes held strictly in RAM (`<= MAX_AUDIO_BYTES`).
    pub data: Cursor<Vec<u8>>,
    /// Container extension hint (`"webm"`, `"m4a"`, `"ogg"`, `"mp3"`, `"aac"`, `"flac"`, `"wav"`).
    pub container_hint: Option<String>,
    /// Optional codec hint (`"opus"`, `"aac"`, `"mp3"`, etc.).
    pub codec_hint: Option<String>,
    /// Known track duration in seconds (when reported by container, playlist, or metadata).
    pub duration_secs: Option<f64>,
    /// Platform or local origin of this audio payload.
    pub source: AudioSource,
    /// Human-readable title or file name.
    pub title: Option<String>,
}

impl DownloadedAudio {
    /// Byte length of the in-RAM encoded audio buffer.
    #[must_use]
    pub fn byte_len(&self) -> usize {
        self.data.get_ref().len()
    }
}

/// Classifies a single `yt-dlp` format into our supported pure-Rust audio tiers.
///
/// Explicitly rejects video-only streams, DRM/unsupported protocols, and Opus-in-MP4
/// (avoiding the Symphonia MP4 `dOps` bug).
#[must_use]
pub fn classify_format(fmt: &YtDlpFormat) -> Option<AudioStreamKind> {
    let url = fmt.url.as_deref().or(fmt.manifest_url.as_deref())?;
    if url.is_empty() {
        return None;
    }

    let acodec = fmt.acodec.as_deref().unwrap_or("").to_ascii_lowercase();
    if acodec == "none" {
        return None;
    }

    let ext = fmt.ext.as_deref().unwrap_or("").to_ascii_lowercase();
    let protocol = fmt.protocol.as_deref().unwrap_or("https").to_ascii_lowercase();

    // Avoid Opus-in-MP4 container (dOps endianness/version bug in MP4 demuxers).
    if matches!(ext.as_str(), "mp4" | "m4a" | "m4v") && acodec.starts_with("opus") {
        return None;
    }

    // Reject DRM / unusable protocols.
    if protocol.contains("drm") || protocol == "mhtml" || protocol == "f4m" {
        return None;
    }

    let is_hls = protocol.contains("m3u8")
        || url.to_ascii_lowercase().contains(".m3u8")
        || fmt
            .manifest_url
            .as_deref()
            .is_some_and(|m| m.to_ascii_lowercase().contains(".m3u8"));
    let is_dash_fragmented = protocol.contains("dash");
    if is_dash_fragmented {
        // Prefer non-fragmented progressive streams or HLS; skip DASH mpd manifests.
        return None;
    }

    if is_hls {
        // SoundCloud / HLS audio playlists: accept AAC/ADTS or MP3 audio streams.
        let vcodec = fmt.vcodec.as_deref().unwrap_or("none").to_ascii_lowercase();
        if vcodec != "none" && !vcodec.is_empty() {
            return None;
        }
        return Some(AudioStreamKind::HlsAudio);
    }

    if !matches!(protocol.as_str(), "http" | "https" | "") {
        return None;
    }

    // Prefer audio-only streams; reject muxed video containers when audio-only exists.
    let vcodec = fmt.vcodec.as_deref().unwrap_or("none").to_ascii_lowercase();
    if vcodec != "none" && !vcodec.is_empty() {
        return None;
    }

    if ext == "webm" && (acodec.starts_with("opus") || acodec.is_empty()) {
        return Some(AudioStreamKind::DirectWebmOpus);
    }

    if matches!(ext.as_str(), "m4a" | "mp4")
        && (acodec.starts_with("mp4a") || acodec == "aac" || acodec.is_empty())
    {
        return Some(AudioStreamKind::DirectM4aAac);
    }

    if matches!(
        ext.as_str(),
        "opus" | "ogg" | "oga" | "mp3" | "aac" | "flac" | "wav" | "webm"
    ) || acodec.starts_with("opus")
        || acodec.starts_with("mp4a")
        || acodec.contains("mp3")
        || acodec == "vorbis"
        || acodec == "flac"
        || acodec.starts_with("pcm")
    {
        return Some(AudioStreamKind::DirectOtherAudio);
    }

    None
}

/// Selects the best playable audio format from a [`YtDlpEntry`].
///
/// Priority:
/// 1. Non-fragmented WebM Opus (`DirectWebmOpus`)
/// 2. Non-fragmented M4A AAC-LC / HE-AAC (`DirectM4aAac`)
/// 3. Other non-fragmented progressive audio (`DirectOtherAudio`)
/// 4. HLS `.m3u8` audio playlist (`HlsAudio`)
///
/// Within the same tier, prefers streams near ~128–192 kbps and skips streams whose reported
/// filesize already exceeds `max_bytes` (while still enforcing the hard `Read::take` cap during
/// actual download).
#[must_use]
pub fn select_best_format(entry: &YtDlpEntry, max_bytes: usize) -> Option<SelectedFormat> {
    let mut candidates: Vec<&YtDlpFormat> = entry.formats.iter().collect();

    // Synthesize a single-format view for simple extractors (e.g. Bandcamp direct track JSON)
    // that populate top-level `url` without a `formats` array.
    let fallback_fmt = if candidates.is_empty() && entry.url.is_some() {
        Some(YtDlpFormat {
            format_id: "default".to_owned(),
            url: entry.url.clone(),
            manifest_url: None,
            ext: entry.ext.clone(),
            protocol: entry.protocol.clone(),
            acodec: entry.acodec.clone(),
            vcodec: entry.vcodec.clone(),
            abr: None,
            tbr: None,
            asr: None,
            filesize: None,
            filesize_approx: None,
            http_headers: entry.http_headers.clone(),
        })
    } else {
        None
    };
    if let Some(ref f) = fallback_fmt {
        candidates.push(f);
    }

    let mut best: Option<(i32, SelectedFormat)> = None;

    for fmt in candidates {
        let Some(kind) = classify_format(fmt) else {
            continue;
        };

        // Fast-path skip when upstream explicitly reports a size over the 25 MiB cap.
        // Note: `filesize: null` is NEVER trusted and is always enforced by `Read::take`.
        if let Some(known_size) = fmt.filesize {
            if known_size > max_bytes as u64 {
                continue;
            }
        }

        let stream_url = match kind {
            AudioStreamKind::HlsAudio => fmt
                .url
                .as_deref()
                .filter(|u| u.to_ascii_lowercase().contains(".m3u8"))
                .or(fmt.manifest_url.as_deref())
                .or(fmt.url.as_deref()),
            _ => fmt.url.as_deref(),
        };
        let Some(stream_url) = stream_url else {
            continue;
        };

        let tier_score = match kind {
            AudioStreamKind::DirectWebmOpus => 4_000,
            AudioStreamKind::DirectM4aAac => 3_000,
            AudioStreamKind::DirectOtherAudio => 2_000,
            AudioStreamKind::HlsAudio => 1_000,
        };

        // Prefer clear 96–192 kbps streams (great quality for alignment & Demucs, well under 25 MiB).
        let bitrate = fmt.abr.or(fmt.tbr).unwrap_or(128.0);
        let bitrate_score = if (96.0..=256.0).contains(&bitrate) {
            200 + (bitrate.min(192.0) as i32)
        } else if bitrate > 256.0 {
            // Still usable, slightly penalized if huge (e.g. uncompressed FLAC approaching 25 MiB).
            180 - ((bitrate - 256.0) / 16.0).min(150.0) as i32
        } else {
            bitrate as i32
        };

        // Mild bonus for AAC-LC (`mp4a.40.2`) over low-bitrate HE-AAC when both exist in M4A.
        let codec_bonus = fmt
            .acodec
            .as_deref()
            .map(|c| {
                let lc = c.to_ascii_lowercase();
                if lc == "mp4a.40.2" || lc == "opus" {
                    50
                } else {
                    0
                }
            })
            .unwrap_or(0);

        let total_score = tier_score + bitrate_score + codec_bonus;

        let mut headers = entry.http_headers.clone();
        headers.extend(fmt.http_headers.clone());

        let selected = SelectedFormat {
            format_id: fmt.format_id.clone(),
            stream_url: stream_url.to_owned(),
            kind,
            ext: fmt.ext.clone().or_else(|| entry.ext.clone()),
            acodec: fmt.acodec.clone().or_else(|| entry.acodec.clone()),
            bitrate_kbps: bitrate,
            http_headers: headers,
        };

        if best
            .as_ref()
            .is_none_or(|(best_score, _)| total_score > *best_score)
        {
            best = Some((total_score, selected));
        }
    }

    best.map(|(_, fmt)| fmt)
}

/// Evaluates whether a [`YtDlpEntry`] satisfies the strict `±1.5s` duration match and variant
/// guards against Spotify `track`, and selects its best audio format.
#[must_use]
pub fn evaluate_candidate(
    entry: &YtDlpEntry,
    source: AudioSource,
    track: &TrackMetadata,
    max_delta_secs: f64,
    max_bytes: usize,
) -> Option<SelectedCandidate> {
    let duration_secs = entry.duration?;
    if !duration_secs.is_finite()
        || duration_secs <= 0.0
        || duration_secs > MAX_AUDIO_DURATION_SECS
    {
        return None;
    }

    let target_secs = track.duration_secs_f64();
    let delta = (duration_secs - target_secs).abs();
    if delta > max_delta_secs {
        return None;
    }

    let title = entry
        .track
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(entry.title.as_deref())
        .unwrap_or("")
        .trim()
        .to_owned();

    if has_disallowed_variant_mismatch(&title, entry.title.as_deref().unwrap_or(""), track) {
        return None;
    }

    let format = select_best_format(entry, max_bytes)?;

    let mut score = 0i32;

    // Closer duration match gets higher score (up to +300).
    let closeness = ((max_delta_secs - delta).max(0.0) / max_delta_secs.max(0.001) * 300.0) as i32;
    score += closeness;

    // Strong format preference: non-fragmented WebM Opus > M4A AAC-LC > other direct > HLS.
    score += match format.kind {
        AudioStreamKind::DirectWebmOpus => 1_000,
        AudioStreamKind::DirectM4aAac => 900,
        AudioStreamKind::DirectOtherAudio => 700,
        AudioStreamKind::HlsAudio => 350,
    };

    // Title & artist lexical overlap bonus.
    let norm_track = normalize_match_text(&track.track_name);
    let norm_artist = normalize_match_text(&track.artist_name);
    let norm_cand_title = normalize_match_text(entry.title.as_deref().unwrap_or(&title));
    let norm_cand_meta = normalize_match_text(&format!(
        "{} {} {}",
        entry.artist.as_deref().unwrap_or(""),
        entry.uploader.as_deref().unwrap_or(""),
        entry.channel.as_deref().unwrap_or("")
    ));

    if !norm_track.is_empty() && norm_cand_title.contains(&norm_track) {
        score += 250;
    }
    if !norm_artist.is_empty()
        && (norm_cand_meta.contains(&norm_artist) || norm_cand_title.contains(&norm_artist))
    {
        score += 200;
    }

    // YouTube Music Art Track / official song boost.
    if source == AudioSource::YouTubeMusic {
        if is_youtube_music_art_track(entry) {
            score += 350;
        }
        let lower_title = entry.title.as_deref().unwrap_or("").to_ascii_lowercase();
        if lower_title.contains("official music video") || lower_title.contains("(official video)") {
            // Music videos often include intros/outros; penalize relative to Art Tracks.
            score -= 250;
        }
    }

    Some(SelectedCandidate {
        source,
        title: if title.is_empty() {
            track.track_name.clone()
        } else {
            title
        },
        webpage_url: entry.webpage_url.clone().or_else(|| entry.original_url.clone()),
        duration_secs,
        duration_delta_secs: delta,
        score,
        format,
    })
}

/// Picks the highest-scoring valid candidate across one or more [`YtDlpEntry`] records.
#[must_use]
pub fn select_best_candidate(
    entries: &[(AudioSource, YtDlpEntry)],
    track: &TrackMetadata,
) -> Option<SelectedCandidate> {
    entries
        .iter()
        .filter_map(|(source, entry)| {
            evaluate_candidate(entry, *source, track, MAX_DURATION_DELTA_SECS, MAX_AUDIO_BYTES)
        })
        .max_by_key(|cand| cand.score)
}

/// Returns `true` if a YouTube entry exhibits official YouTube Music Art Track / Song metadata.
#[must_use]
pub fn is_youtube_music_art_track(entry: &YtDlpEntry) -> bool {
    let channel = entry
        .channel
        .as_deref()
        .or(entry.uploader.as_deref())
        .unwrap_or("");
    let desc = entry.description.as_deref().unwrap_or("");
    let webpage = entry.webpage_url.as_deref().unwrap_or("");

    channel.ends_with(" - Topic")
        || desc.starts_with("Provided to YouTube by")
        || desc.contains("\nAuto-generated by YouTube.")
        || webpage.contains("music.youtube.com")
        || (entry.track.is_some() && entry.artist.is_some())
}

fn normalize_match_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_owned()
}

fn has_disallowed_variant_mismatch(
    candidate_track: &str,
    candidate_title: &str,
    spotify: &TrackMetadata,
) -> bool {
    let cand = format!(
        " {} {} ",
        normalize_match_text(candidate_track),
        normalize_match_text(candidate_title)
    );
    let expected = format!(
        " {} {} ",
        normalize_match_text(&spotify.track_name),
        normalize_match_text(&spotify.album_name)
    );

    for token in VARIANT_GUARD_TOKENS {
        let needle = format!(" {token} ");
        if cand.contains(&needle) && !expected.contains(&needle) {
            return true;
        }
    }
    false
}

/// Parses newline-delimited JSON lines emitted by `yt-dlp -j`.
pub fn parse_yt_dlp_json_lines(stdout: &str) -> Vec<YtDlpEntry> {
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with('{'))
        .filter_map(|line| serde_json::from_str::<YtDlpEntry>(line).ok())
        .collect()
}

/// Extracts candidate Bandcamp track URLs from Bandcamp's public HTML search page.
#[must_use]
pub fn extract_bandcamp_track_urls(html: &str, limit: usize) -> Vec<String> {
    let mut urls = Vec::new();
    let mut rest = html;

    while urls.len() < limit {
        let Some(pos) = rest.find("https://") else {
            break;
        };
        let slice = &rest[pos..];
        let end = slice
            .find(['"', '\'', '<', '>', ' ', '\n', '\r', '\t'])
            .unwrap_or(slice.len());
        let raw_url = &slice[..end];
        rest = &slice[end..];

        // Strip query parameters (`?from=search...`) for clean canonical track URLs.
        let clean_url = raw_url.split('?').next().unwrap_or(raw_url);
        let is_bc_track = clean_url.contains(".bandcamp.com/track/")
            && !clean_url.contains("daily.bandcamp.com");
        if is_bc_track && !urls.iter().any(|existing| existing == clean_url) {
            urls.push(clean_url.to_owned());
        }
    }

    urls
}

// ---------------------------------------------------------------------------
// In-RAM HLS `.m3u8` Parser & Frame Assembler (SoundCloud HLS ADTS / MP3)
// ---------------------------------------------------------------------------

/// A single media segment entry parsed from an HLS media playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct HlsSegment {
    pub url: Url,
    pub duration_secs: f64,
    pub byte_range: Option<(u64, Option<u64>)>,
}

/// A variant stream parsed from an HLS master playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct HlsVariant {
    pub url: Url,
    pub bandwidth: u64,
    pub codecs: Option<String>,
}

/// Parsed representation of an HLS `.m3u8` playlist.
#[derive(Debug, Clone, PartialEq)]
pub enum HlsPlaylist {
    Master {
        variants: Vec<HlsVariant>,
    },
    Media {
        init_segment: Option<Url>,
        segments: Vec<HlsSegment>,
        total_duration_secs: f64,
    },
}

/// Parses an HLS `.m3u8` master or media playlist relative to `base_url`.
pub fn parse_hls_playlist(manifest: &str, base_url: &Url) -> Result<HlsPlaylist, DownloadError> {
    let lines: Vec<&str> = manifest
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();

    if !lines.first().is_some_and(|l| l.starts_with("#EXTM3U")) {
        return Err(DownloadError::InvalidHlsManifest(
            "missing #EXTM3U header".to_owned(),
        ));
    }

    let is_master = lines.iter().any(|l| l.starts_with("#EXT-X-STREAM-INF:"));
    if is_master {
        let mut variants = Vec::new();
        let mut pending_bw: Option<u64> = None;
        let mut pending_codecs: Option<String> = None;

        for line in &lines {
            if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
                pending_bw = extract_m3u8_attr(attrs, "BANDWIDTH").and_then(|v| v.parse().ok());
                pending_codecs = extract_m3u8_attr(attrs, "CODECS").map(str::to_owned);
            } else if !line.starts_with('#') && pending_bw.is_some() {
                let resolved = base_url.join(line).map_err(|e| DownloadError::InvalidUrl {
                    url: (*line).to_owned(),
                    reason: e.to_string(),
                })?;
                variants.push(HlsVariant {
                    url: resolved,
                    bandwidth: pending_bw.take().unwrap_or(0),
                    codecs: pending_codecs.take(),
                });
            }
        }

        if variants.is_empty() {
            return Err(DownloadError::InvalidHlsManifest(
                "master playlist contained no variants".to_owned(),
            ));
        }
        return Ok(HlsPlaylist::Master { variants });
    }

    let mut init_segment: Option<Url> = None;
    let mut segments = Vec::new();
    let mut pending_duration = 0.0f64;
    let mut pending_byterange: Option<(u64, Option<u64>)> = None;
    let mut total_duration_secs = 0.0f64;

    for line in &lines {
        if let Some(attrs) = line.strip_prefix("#EXT-X-KEY:") {
            let method = extract_m3u8_attr(attrs, "METHOD").unwrap_or("NONE");
            if !method.eq_ignore_ascii_case("NONE") {
                return Err(DownloadError::EncryptedHls {
                    method: method.to_owned(),
                });
            }
        } else if let Some(attrs) = line.strip_prefix("#EXT-X-MAP:") {
            if let Some(uri) = extract_m3u8_attr(attrs, "URI") {
                let resolved = base_url.join(uri).map_err(|e| DownloadError::InvalidUrl {
                    url: uri.to_owned(),
                    reason: e.to_string(),
                })?;
                init_segment = Some(resolved);
            }
        } else if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let num = rest.split(',').next().unwrap_or("0").trim();
            pending_duration = num.parse::<f64>().unwrap_or(0.0).max(0.0);
        } else if let Some(rest) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            let mut parts = rest.trim().split('@');
            let len = parts.next().and_then(|s| s.parse::<u64>().ok());
            let offset = parts.next().and_then(|s| s.parse::<u64>().ok());
            pending_byterange = len.map(|l| (l, offset));
        } else if !line.starts_with('#') {
            let resolved = base_url.join(line).map_err(|e| DownloadError::InvalidUrl {
                url: (*line).to_owned(),
                reason: e.to_string(),
            })?;
            total_duration_secs += pending_duration;
            segments.push(HlsSegment {
                url: resolved,
                duration_secs: pending_duration,
                byte_range: pending_byterange.take(),
            });
            pending_duration = 0.0;
        }
    }

    if segments.is_empty() {
        return Err(DownloadError::InvalidHlsManifest(
            "media playlist contained no segments".to_owned(),
        ));
    }

    Ok(HlsPlaylist::Media {
        init_segment,
        segments,
        total_duration_secs,
    })
}

fn extract_m3u8_attr<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    let prefix = format!("{key}=");
    let mut rest = attrs;
    while let Some(idx) = rest.find(&prefix) {
        // Ensure match is at start or immediately after a comma/space.
        let boundary_ok = idx == 0
            || matches!(
                rest.as_bytes()[idx - 1],
                b',' | b' ' | b'\t'
            );
        let after = &rest[idx + prefix.len()..];
        if !boundary_ok {
            rest = after;
            continue;
        }
        if let Some(quoted) = after.strip_prefix('"') {
            return quoted.split('"').next();
        }
        return after.split(',').next().map(str::trim);
    }
    None
}

/// Strips a leading ID3v2 tag (commonly injected into HLS ADTS/MP3 segments for
/// `com.apple.streaming.transportStreamTimestamp`) if present.
#[must_use]
pub fn strip_leading_id3v2(data: &[u8]) -> &[u8] {
    let mut slice = data;
    while slice.len() >= 10 && &slice[..3] == b"ID3" {
        let b0 = slice[6];
        let b1 = slice[7];
        let b2 = slice[8];
        let b3 = slice[9];
        // Synchsafe 7-bit size bytes.
        if (b0 | b1 | b2 | b3) & 0x80 != 0 {
            break;
        }
        let tag_size = ((b0 as usize) << 21)
            | ((b1 as usize) << 14)
            | ((b2 as usize) << 7)
            | (b3 as usize);
        let footer = if (slice[5] & 0x10) != 0 { 10 } else { 0 };
        let total = 10usize.saturating_add(tag_size).saturating_add(footer);
        if total > slice.len() {
            break;
        }
        slice = &slice[total..];
    }
    slice
}

/// Detects whether `data` is an MPEG-TS transport stream (188-byte packets starting with `0x47`).
#[must_use]
fn looks_like_mpeg_ts(data: &[u8]) -> bool {
    if data.len() < 188 {
        return false;
    }
    if data[0] != 0x47 {
        return false;
    }
    if data.len() >= 376 && data[188] != 0x47 {
        return false;
    }
    if data.len() >= 564 && data[376] != 0x47 {
        return false;
    }
    true
}

/// Extracts elementary audio stream bytes (ADTS/MP3) from an MPEG-TS HLS segment in RAM.
fn extract_mpeg_ts_audio_es(ts: &[u8], out: &mut Vec<u8>, max_bytes: usize) -> Result<(), DownloadError> {
    let mut audio_pid: Option<u16> = None;

    for pkt in ts.chunks_exact(188) {
        if pkt[0] != 0x47 {
            continue;
        }
        let pusi = (pkt[1] & 0x40) != 0;
        let pid = u16::from_be_bytes([pkt[1] & 0x1F, pkt[2]]);
        let afc = (pkt[3] >> 4) & 0x03;
        if afc == 0 || afc == 2 {
            continue; // no payload
        }
        let mut offset = 4usize;
        if afc == 3 {
            let af_len = pkt[4] as usize;
            offset = 5 + af_len;
            if offset >= 188 {
                continue;
            }
        }
        let payload = &pkt[offset..];

        // Skip PAT (0x0000), CAT (0x0001), null packets (0x1FFF).
        if pid == 0x0000 || pid == 0x0001 || pid == 0x1FFF {
            continue;
        }

        if pusi && payload.len() >= 9 && payload[0] == 0x00 && payload[1] == 0x00 && payload[2] == 0x01 {
            let stream_id = payload[3];
            // MPEG audio PES stream IDs are 0xC0..=0xDF.
            if (0xC0..=0xDF).contains(&stream_id) {
                if audio_pid.is_none() {
                    audio_pid = Some(pid);
                }
                if audio_pid == Some(pid) {
                    let pes_header_data_len = payload[8] as usize;
                    let es_start = 9 + pes_header_data_len;
                    if es_start < payload.len() {
                        let es = &payload[es_start..];
                        if out.len().saturating_add(es.len()) > max_bytes {
                            return Err(DownloadError::SizeLimitExceeded { max_bytes });
                        }
                        out.extend_from_slice(es);
                    }
                }
            }
        } else if audio_pid == Some(pid) {
            if out.len().saturating_add(payload.len()) > max_bytes {
                return Err(DownloadError::SizeLimitExceeded { max_bytes });
            }
            out.extend_from_slice(payload);
        }
    }

    Ok(())
}

/// Appends one downloaded HLS segment into `assembled`, stripping per-segment ID3v2 headers (or
/// demuxing MPEG-TS audio PES payloads if wrapped in `.ts`) while enforcing `max_bytes`.
pub fn append_hls_segment_in_ram(
    assembled: &mut Vec<u8>,
    segment: &[u8],
    is_fmp4: bool,
    max_bytes: usize,
) -> Result<(), DownloadError> {
    if is_fmp4 {
        if assembled.len().saturating_add(segment.len()) > max_bytes {
            return Err(DownloadError::SizeLimitExceeded { max_bytes });
        }
        assembled.extend_from_slice(segment);
        return Ok(());
    }

    if looks_like_mpeg_ts(segment) {
        return extract_mpeg_ts_audio_es(segment, assembled, max_bytes);
    }

    let stripped = strip_leading_id3v2(segment);
    if assembled.len().saturating_add(stripped.len()) > max_bytes {
        return Err(DownloadError::SizeLimitExceeded { max_bytes });
    }
    assembled.extend_from_slice(stripped);
    Ok(())
}

/// Sniffs a container extension hint from raw magic bytes in RAM.
#[must_use]
pub fn sniff_container_hint(bytes: &[u8]) -> Option<&'static str> {
    let trimmed = strip_leading_id3v2(bytes);
    if bytes.len() >= 4 && &bytes[..4] == b"\x1A\x45\xDF\xA3" {
        return Some("webm");
    }
    if bytes.len() >= 4 && &bytes[..4] == b"OggS" {
        return Some("ogg");
    }
    if bytes.len() >= 4 && &bytes[..4] == b"fLaC" {
        return Some("flac");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        return Some("wav");
    }
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return Some("m4a");
    }
    if trimmed.len() >= 2 && trimmed[0] == 0xFF && (trimmed[1] & 0xF6) == 0xF0 {
        return Some("aac");
    }
    if trimmed.len() >= 2 && trimmed[0] == 0xFF && (trimmed[1] & 0xE0) == 0xE0 {
        return Some("mp3");
    }
    None
}

// ---------------------------------------------------------------------------
// Local Audio Loader (`spotify:local:` or Drag-and-Drop)
// ---------------------------------------------------------------------------

/// Loads a local audio file directly into RAM with the exact same 25 MiB `Read::take` cap and
/// 12-minute duration safety check used for remote streams.
pub fn load_local_audio(path: &Path) -> Result<DownloadedAudio, DownloadError> {
    load_local_audio_with_limits(path, MAX_AUDIO_BYTES, MAX_AUDIO_DURATION_SECS)
}

/// Loads a local audio file into RAM with explicit byte and duration ceilings (useful for tests).
pub fn load_local_audio_with_limits(
    path: &Path,
    max_bytes: usize,
    max_duration_secs: f64,
) -> Result<DownloadedAudio, DownloadError> {
    let meta = std::fs::metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            DownloadError::LocalFileNotFound(path.to_path_buf())
        } else {
            DownloadError::Io(e)
        }
    })?;

    if !meta.is_file() {
        return Err(DownloadError::LocalFileNotFound(path.to_path_buf()));
    }

    if meta.len() > max_bytes as u64 {
        return Err(DownloadError::SizeLimitExceeded { max_bytes });
    }

    let file = File::open(path)?;
    let data = read_bounded_to_cursor(file, max_bytes)?;

    let ext_hint = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .or_else(|| sniff_container_hint(data.get_ref()).map(str::to_owned));

    let duration_secs = crate::decode::probe_duration_secs(data.get_ref(), ext_hint.as_deref());
    if let Some(dur) = duration_secs {
        if dur > max_duration_secs {
            return Err(DownloadError::DurationExceeded {
                duration_secs: dur,
                max_secs: max_duration_secs,
            });
        }
    }

    let title = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_owned);

    Ok(DownloadedAudio {
        data,
        container_hint: ext_hint,
        codec_hint: None,
        duration_secs,
        source: AudioSource::LocalFile,
        title,
    })
}

// ---------------------------------------------------------------------------
// Async Downloader & Source Cascade
// ---------------------------------------------------------------------------

/// Configuration for [`AudioDownloader`].
#[derive(Debug, Clone)]
pub struct AudioDownloaderConfig {
    /// Paths to unpacked `--onedir` `yt-dlp.exe` and optional `QuickJS-NG` `qjs.exe`.
    pub tools: ExternalToolPaths,
    /// Hard byte ceiling in RAM (default: [`MAX_AUDIO_BYTES`] = 25 MiB).
    pub max_bytes: usize,
    /// Hard duration ceiling in seconds (default: [`MAX_AUDIO_DURATION_SECS`] = 720s).
    pub max_duration_secs: f64,
    /// Strict duration tolerance in seconds (default: [`MAX_DURATION_DELTA_SECS`] = 1.5s).
    pub max_duration_delta_secs: f64,
    /// HTTP timeout for direct downloads, Bandcamp search, and HLS segments.
    pub http_timeout: Duration,
    /// Timeout for each `yt-dlp` subprocess invocation.
    pub yt_dlp_timeout: Duration,
    /// Bandcamp search base URL (overridable for tests).
    pub bandcamp_search_url: String,
    /// User-Agent header sent on direct HTTP requests.
    pub user_agent: String,
}

impl AudioDownloaderConfig {
    /// Builds default configuration anchored strictly to `%LOCALAPPDATA%\LyricSync\`.
    #[must_use]
    pub fn from_runtime_paths(paths: &RuntimePaths) -> Self {
        Self {
            tools: ExternalToolPaths::from_runtime_paths(paths),
            max_bytes: MAX_AUDIO_BYTES,
            max_duration_secs: MAX_AUDIO_DURATION_SECS,
            max_duration_delta_secs: MAX_DURATION_DELTA_SECS,
            http_timeout: DEFAULT_HTTP_TIMEOUT,
            yt_dlp_timeout: DEFAULT_YT_DLP_TIMEOUT,
            bandcamp_search_url: DEFAULT_BANDCAMP_SEARCH_URL.to_owned(),
            user_agent: DEFAULT_USER_AGENT.to_owned(),
        }
    }
}

/// Zero-clutter audio fetcher implementing the SoundCloud / Bandcamp + YouTube Music cascade,
/// in-RAM HLS `.m3u8` assembly, and hard 25 MiB RAM enforcement.
#[derive(Debug, Clone)]
pub struct AudioDownloader {
    config: AudioDownloaderConfig,
    http: Client,
}

impl AudioDownloader {
    /// Constructs a new [`AudioDownloader`] with the given configuration.
    pub fn new(config: AudioDownloaderConfig) -> Result<Self, DownloadError> {
        let http = Client::builder()
            .timeout(config.http_timeout)
            .user_agent(&config.user_agent)
            .build()?;
        Ok(Self { config, http })
    }

    /// Returns the active downloader configuration.
    #[must_use]
    pub fn config(&self) -> &AudioDownloaderConfig {
        &self.config
    }

    /// Acquires audio in RAM for `track` via the source cascade:
    /// 1. SoundCloud (`scsearch5`) & Bandcamp
    /// 2. YouTube Music (Art Track / Songs) — preferring non-fragmented WebM Opus or M4A AAC-LC
    ///    when available, and falling back seamlessly to SoundCloud HLS `.m3u8` assembled in RAM.
    pub async fn fetch_track(&self, track: &TrackMetadata) -> Result<DownloadedAudio, DownloadError> {
        let target_secs = track.duration_secs_f64();
        if !target_secs.is_finite() || target_secs <= 0.0 {
            return Err(DownloadError::NoMatchingCandidate {
                target_secs,
                max_delta_secs: self.config.max_duration_delta_secs,
            });
        }
        if target_secs > self.config.max_duration_secs {
            return Err(DownloadError::DurationExceeded {
                duration_secs: target_secs,
                max_secs: self.config.max_duration_secs,
            });
        }

        // Validate unpacked --onedir yt-dlp path before invoking any subprocess.
        let _ = self.config.tools.validate_yt_dlp()?;

        let mut all_candidates: Vec<SelectedCandidate> = Vec::new();

        // Stage 1: SoundCloud search (`scsearch5`).
        if let Ok(entries) = self.search_soundcloud(track).await {
            for entry in entries {
                if let Some(cand) = evaluate_candidate(
                    &entry,
                    AudioSource::SoundCloud,
                    track,
                    self.config.max_duration_delta_secs,
                    self.config.max_bytes,
                ) {
                    all_candidates.push(cand);
                }
            }
        }

        // Stage 2: Bandcamp search (HTML track URL discovery -> `yt-dlp -j`).
        if let Ok(entries) = self.search_bandcamp(track).await {
            for entry in entries {
                if let Some(cand) = evaluate_candidate(
                    &entry,
                    AudioSource::Bandcamp,
                    track,
                    self.config.max_duration_delta_secs,
                    self.config.max_bytes,
                ) {
                    all_candidates.push(cand);
                }
            }
        }

        // Stage 3: YouTube Music (Art Track / Songs) — always checked unless we already have a
        // preferred non-fragmented WebM Opus or M4A AAC-LC match from Stage 1/2.
        let already_have_preferred_direct = all_candidates
            .iter()
            .any(|c| c.format.kind.is_preferred_non_fragmented());
        if !already_have_preferred_direct {
            if let Ok(entries) = self.search_youtube_music(track).await {
                for entry in entries {
                    if let Some(cand) = evaluate_candidate(
                        &entry,
                        AudioSource::YouTubeMusic,
                        track,
                        self.config.max_duration_delta_secs,
                        self.config.max_bytes,
                    ) {
                        all_candidates.push(cand);
                    }
                }
            }
        }

        if all_candidates.is_empty() {
            return Err(DownloadError::NoMatchingCandidate {
                target_secs,
                max_delta_secs: self.config.max_duration_delta_secs,
            });
        }

        // Sort highest score first (non-fragmented WebM Opus / M4A AAC-LC naturally outrank HLS).
        all_candidates.sort_by_key(|a| std::cmp::Reverse(a.score));

        let mut last_err: Option<DownloadError> = None;
        for cand in all_candidates {
            match self.download_candidate(&cand).await {
                Ok(audio) => return Ok(audio),
                Err(err) => last_err = Some(err),
            }
        }

        Err(last_err.unwrap_or(DownloadError::NoPlayableFormat))
    }

    /// Downloads a single already-selected candidate purely into RAM under the 25 MiB cap.
    pub async fn download_candidate(
        &self,
        candidate: &SelectedCandidate,
    ) -> Result<DownloadedAudio, DownloadError> {
        let headers = build_header_map(&candidate.format.http_headers);

        match candidate.format.kind {
            AudioStreamKind::HlsAudio => {
                let manifest_url = Url::parse(&candidate.format.stream_url).map_err(|e| {
                    DownloadError::InvalidUrl {
                        url: candidate.format.stream_url.clone(),
                        reason: e.to_string(),
                    }
                })?;
                self.download_and_assemble_hls(
                    &manifest_url,
                    headers,
                    candidate.source,
                    Some(candidate.title.clone()),
                )
                .await
            }
            AudioStreamKind::DirectWebmOpus
            | AudioStreamKind::DirectM4aAac
            | AudioStreamKind::DirectOtherAudio => {
                // Attempt direct in-RAM HTTP download first; if upstream rejects direct fetch
                // (e.g. expiring signature / 403), fall back to `yt-dlp -f <id> -o -` stdout pipe
                // strictly bounded by `Read::take(max_bytes + 1)`.
                let data = match self
                    .download_http_bounded(&candidate.format.stream_url, headers, self.config.max_bytes)
                    .await
                {
                    Ok(cursor) => cursor,
                    Err(DownloadError::SizeLimitExceeded { max_bytes }) => {
                        return Err(DownloadError::SizeLimitExceeded { max_bytes });
                    }
                    Err(http_err) => {
                        if let Some(webpage) = candidate.webpage_url.as_deref() {
                            self.stream_via_yt_dlp_stdout(webpage, &candidate.format.format_id)
                                .await?
                        } else {
                            return Err(http_err);
                        }
                    }
                };

                let container_hint = candidate
                    .format
                    .ext
                    .clone()
                    .or_else(|| sniff_container_hint(data.get_ref()).map(str::to_owned));

                Ok(DownloadedAudio {
                    data,
                    container_hint,
                    codec_hint: candidate.format.acodec.clone(),
                    duration_secs: Some(candidate.duration_secs),
                    source: candidate.source,
                    title: Some(candidate.title.clone()),
                })
            }
        }
    }

    /// Downloads an HLS `.m3u8` playlist (master or media) and assembles all audio segments in RAM,
    /// respecting both `self.config.max_bytes` (25 MiB) and `self.config.max_duration_secs` (12m).
    pub async fn download_and_assemble_hls(
        &self,
        manifest_url: &Url,
        headers: HeaderMap,
        source: AudioSource,
        title: Option<String>,
    ) -> Result<DownloadedAudio, DownloadError> {
        let manifest_bytes = self
            .download_http_bounded(manifest_url.as_str(), headers.clone(), MAX_HLS_MANIFEST_BYTES)
            .await?;
        let manifest_text = String::from_utf8_lossy(manifest_bytes.get_ref()).into_owned();
        let parsed = parse_hls_playlist(&manifest_text, manifest_url)?;

        let (init_segment, segments, total_duration_secs) = match parsed {
            HlsPlaylist::Master { mut variants } => {
                // Pick best audio variant (prefer mp4a / mp3, moderate-to-high bandwidth).
                variants.sort_by_key(|v| v.bandwidth);
                let chosen = variants
                    .iter()
                    .rev()
                    .find(|v| {
                        v.codecs.as_deref().is_none_or(|c| {
                            let lc = c.to_ascii_lowercase();
                            lc.contains("mp4a") || lc.contains("mp3") || lc.contains("opus")
                        })
                    })
                    .or_else(|| variants.last())
                    .ok_or_else(|| {
                        DownloadError::InvalidHlsManifest("no selectable master variant".to_owned())
                    })?;

                let sub_bytes = self
                    .download_http_bounded(
                        chosen.url.as_str(),
                        headers.clone(),
                        MAX_HLS_MANIFEST_BYTES,
                    )
                    .await?;
                let sub_text = String::from_utf8_lossy(sub_bytes.get_ref()).into_owned();
                match parse_hls_playlist(&sub_text, &chosen.url)? {
                    HlsPlaylist::Media {
                        init_segment,
                        segments,
                        total_duration_secs,
                    } => (init_segment, segments, total_duration_secs),
                    HlsPlaylist::Master { .. } => {
                        return Err(DownloadError::InvalidHlsManifest(
                            "nested master HLS playlists are not supported".to_owned(),
                        ));
                    }
                }
            }
            HlsPlaylist::Media {
                init_segment,
                segments,
                total_duration_secs,
            } => (init_segment, segments, total_duration_secs),
        };

        if total_duration_secs > self.config.max_duration_secs {
            return Err(DownloadError::DurationExceeded {
                duration_secs: total_duration_secs,
                max_secs: self.config.max_duration_secs,
            });
        }

        let is_fmp4 = init_segment.is_some();
        let mut assembled = Vec::new();
        let max_bytes = self.config.max_bytes;

        if let Some(init_url) = init_segment {
            let remaining = max_bytes.saturating_sub(assembled.len());
            let seg = self
                .download_http_bounded(init_url.as_str(), headers.clone(), remaining)
                .await?;
            append_hls_segment_in_ram(&mut assembled, seg.get_ref(), true, max_bytes)?;
        }

        for segment in segments {
            let remaining = max_bytes.saturating_sub(assembled.len());
            if remaining == 0 {
                return Err(DownloadError::SizeLimitExceeded { max_bytes });
            }
            let mut seg_headers = headers.clone();
            if let Some((len, Some(offset))) = segment.byte_range {
                let end = offset.saturating_add(len).saturating_sub(1);
                if let Ok(val) = HeaderValue::from_str(&format!("bytes={offset}-{end}")) {
                    seg_headers.insert(reqwest::header::RANGE, val);
                }
            }
            let seg = self
                .download_http_bounded(segment.url.as_str(), seg_headers, remaining)
                .await?;
            append_hls_segment_in_ram(&mut assembled, seg.get_ref(), is_fmp4, max_bytes)?;
        }

        if assembled.is_empty() {
            return Err(DownloadError::EmptyPayload);
        }

        let container_hint = if is_fmp4 {
            Some("m4a".to_owned())
        } else {
            sniff_container_hint(&assembled).map(str::to_owned)
        };
        let codec_hint = match container_hint.as_deref() {
            Some("aac") | Some("m4a") => Some("aac".to_owned()),
            Some("mp3") => Some("mp3".to_owned()),
            _ => None,
        };

        Ok(DownloadedAudio {
            data: Cursor::new(assembled),
            container_hint,
            codec_hint,
            duration_secs: (total_duration_secs > 0.0).then_some(total_duration_secs),
            source,
            title,
        })
    }

    /// Streams an HTTP URL into an in-memory [`Cursor<Vec<u8>>`] enforcing a hard `max_bytes`
    /// limit directly on incoming chunks without trusting `Content-Length`.
    pub async fn download_http_bounded(
        &self,
        url: &str,
        headers: HeaderMap,
        max_bytes: usize,
    ) -> Result<Cursor<Vec<u8>>, DownloadError> {
        let mut resp = self.http.get(url).headers(headers).send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(DownloadError::HttpStatus {
                status: status.as_u16(),
                url: url.to_owned(),
            });
        }

        // Fast reject if Content-Length is explicitly over the cap, while STILL enforcing the
        // exact streaming cap below because Content-Length may be missing or inaccurate.
        if let Some(cl) = resp.content_length() {
            if cl > max_bytes as u64 {
                return Err(DownloadError::SizeLimitExceeded { max_bytes });
            }
        }

        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                return Err(DownloadError::SizeLimitExceeded { max_bytes });
            }
            buf.extend_from_slice(&chunk);
        }

        if buf.is_empty() {
            return Err(DownloadError::EmptyPayload);
        }
        Ok(Cursor::new(buf))
    }

    async fn search_soundcloud(&self, track: &TrackMetadata) -> Result<Vec<YtDlpEntry>, DownloadError> {
        let query = format!("scsearch5:{} - {}", track.artist_name.trim(), track.track_name.trim());
        self.run_yt_dlp_json(&[query]).await
    }

    async fn search_bandcamp(&self, track: &TrackMetadata) -> Result<Vec<YtDlpEntry>, DownloadError> {
        let mut search_url =
            Url::parse(&self.config.bandcamp_search_url).map_err(|e| DownloadError::InvalidUrl {
                url: self.config.bandcamp_search_url.clone(),
                reason: e.to_string(),
            })?;
        let q = format!("{} {}", track.artist_name.trim(), track.track_name.trim());
        search_url
            .query_pairs_mut()
            .append_pair("q", &q)
            .append_pair("item_type", "t");

        let html_bytes = self
            .download_http_bounded(search_url.as_str(), HeaderMap::new(), MAX_SEARCH_HTML_BYTES)
            .await?;
        let html = String::from_utf8_lossy(html_bytes.get_ref());
        let track_urls = extract_bandcamp_track_urls(&html, 3);
        if track_urls.is_empty() {
            return Ok(Vec::new());
        }
        self.run_yt_dlp_json(&track_urls).await
    }

    async fn search_youtube_music(
        &self,
        track: &TrackMetadata,
    ) -> Result<Vec<YtDlpEntry>, DownloadError> {
        // Query YouTube for official Art Tracks ("Topic" / Songs) without hardcoding any
        // deprecated `player_client` extractor arguments.
        let query = format!(
            "ytsearch5:{} - {} topic",
            track.artist_name.trim(),
            track.track_name.trim()
        );
        self.run_yt_dlp_json(&[query]).await
    }

    async fn run_yt_dlp_json(&self, targets: &[String]) -> Result<Vec<YtDlpEntry>, DownloadError> {
        let yt_dlp_exe = self.config.tools.validate_yt_dlp()?.to_path_buf();
        let quickjs_exe = self.config.tools.detected_quickjs().map(Path::to_path_buf);
        let timeout = self.config.yt_dlp_timeout;

        let mut extra_args = vec![
            "--dump-json".to_owned(),
            "--no-playlist".to_owned(),
            "--skip-download".to_owned(),
        ];
        extra_args.extend(targets.iter().cloned());

        let handle = tokio::task::spawn_blocking(move || {
            let mut cmd =
                configure_yt_dlp_command(&yt_dlp_exe, quickjs_exe.as_deref(), &extra_args);
            let output = cmd.output()?;
            Ok::<std::process::Output, std::io::Error>(output)
        });

        let output = tokio::time::timeout(timeout, handle)
            .await
            .map_err(|_| DownloadError::YtDlpTimeout(timeout))?
            .map_err(|e| DownloadError::Io(std::io::Error::other(e)))??;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let entries = parse_yt_dlp_json_lines(&stdout);
        if entries.is_empty() && !output.status.success() {
            return Err(DownloadError::YtDlpFailed {
                code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        Ok(entries)
    }

    /// Streams a selected format directly from `yt-dlp -f <format_id> -o -` stdout into RAM,
    /// enforcing `Read::take(max_bytes + 1)` and killing `yt-dlp` immediately if exceeded.
    pub async fn stream_via_yt_dlp_stdout(
        &self,
        webpage_url: &str,
        format_id: &str,
    ) -> Result<Cursor<Vec<u8>>, DownloadError> {
        let yt_dlp_exe = self.config.tools.validate_yt_dlp()?.to_path_buf();
        let quickjs_exe = self.config.tools.detected_quickjs().map(Path::to_path_buf);
        let max_bytes = self.config.max_bytes;
        let timeout = self.config.yt_dlp_timeout;

        let extra_args = vec![
            "-f".to_owned(),
            format_id.to_owned(),
            "-o".to_owned(),
            "-".to_owned(),
            "--no-playlist".to_owned(),
            webpage_url.to_owned(),
        ];

        let handle = tokio::task::spawn_blocking(move || {
            let mut cmd =
                configure_yt_dlp_command(&yt_dlp_exe, quickjs_exe.as_deref(), &extra_args);
            let mut child = cmd.spawn()?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| std::io::Error::other("yt-dlp stdout pipe unavailable"))?;

            let read_res = read_bounded_to_cursor(stdout, max_bytes);
            match read_res {
                Ok(cursor) => {
                    let status = child.wait()?;
                    if !status.success() {
                        let mut stderr_buf = String::new();
                        if let Some(mut stderr) = child.stderr.take() {
                            let _ = stderr.read_to_string(&mut stderr_buf);
                        }
                        return Err(DownloadError::YtDlpFailed {
                            code: status.code(),
                            stderr: stderr_buf.trim().to_owned(),
                        });
                    }
                    Ok(cursor)
                }
                Err(err) => {
                    // Abort yt-dlp immediately on size limit overflow or I/O error.
                    let _ = child.kill();
                    let _ = child.wait();
                    Err(err)
                }
            }
        });

        tokio::time::timeout(timeout, handle)
            .await
            .map_err(|_| DownloadError::YtDlpTimeout(timeout))?
            .map_err(|e| DownloadError::Io(std::io::Error::other(e)))?
    }
}

fn build_header_map(raw: &HashMap<String, String>) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in raw {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            // Avoid leaking host header overrides that can confuse reqwest redirects.
            if name != reqwest::header::HOST {
                map.insert(name, val);
            }
        }
    }
    if !map.contains_key(USER_AGENT) {
        if let Ok(val) = HeaderValue::from_str(DEFAULT_USER_AGENT) {
            map.insert(USER_AGENT, val);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use std::io::{self, Read};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn sample_track(duration_ms: u64) -> TrackMetadata {
        TrackMetadata {
            spotify_uri: "spotify:track:4uLU6hMCjMI75M1A2tKUQC".to_owned(),
            track_name: "Midnight City".to_owned(),
            artist_name: "M83".to_owned(),
            album_name: "Hurry Up, We're Dreaming".to_owned(),
            duration_ms,
            is_local: false,
        }
    }

    /// Counting reader that tracks the exact number of bytes pulled from the underlying stream.
    struct CountingRepeat {
        byte: u8,
        bytes_read: Arc<AtomicUsize>,
    }

    impl Read for CountingRepeat {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            buf.fill(self.byte);
            self.bytes_read.fetch_add(buf.len(), Ordering::Relaxed);
            Ok(buf.len())
        }
    }

    #[test]
    fn read_bounded_to_cursor_enforces_exact_25mb_read_take_cutoff() {
        // Exact 25 MiB succeeds.
        let exact = vec![0x5Au8; MAX_AUDIO_BYTES];
        let cursor = read_bounded_to_cursor(Cursor::new(exact), MAX_AUDIO_BYTES)
            .expect("exact 25 MiB payload must succeed");
        assert_eq!(cursor.get_ref().len(), MAX_AUDIO_BYTES);

        // 25 MiB + 1 byte aborts immediately with SizeLimitExceeded.
        let over_by_one = vec![0x5Au8; MAX_AUDIO_BYTES + 1];
        let err = read_bounded_to_cursor(Cursor::new(over_by_one), MAX_AUDIO_BYTES)
            .expect_err("25 MiB + 1 byte must be rejected");
        assert!(matches!(
            err,
            DownloadError::SizeLimitExceeded {
                max_bytes: MAX_AUDIO_BYTES
            }
        ));

        // Infinite stream stops strictly at `MAX_AUDIO_BYTES + 1` bytes via `Read::take`.
        let bytes_read = Arc::new(AtomicUsize::new(0));
        let infinite = CountingRepeat {
            byte: 0xAA,
            bytes_read: Arc::clone(&bytes_read),
        };
        let err = read_bounded_to_cursor(infinite, MAX_AUDIO_BYTES)
            .expect_err("infinite stream must abort at 25 MiB");
        assert!(matches!(
            err,
            DownloadError::SizeLimitExceeded {
                max_bytes: MAX_AUDIO_BYTES
            }
        ));
        assert_eq!(
            bytes_read.load(Ordering::Relaxed),
            MAX_AUDIO_BYTES + 1,
            "Read::take(25 MiB + 1) must pull at most MAX_AUDIO_BYTES + 1 bytes"
        );
    }

    #[test]
    fn yt_dlp_paths_flags_and_env_are_zero_clutter_and_no_deprecated_player_client() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime_paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        let tools = ExternalToolPaths::from_runtime_paths(&runtime_paths);

        assert_eq!(
            tools.yt_dlp_exe,
            tmp.path()
                .join("LyricSync")
                .join("bin")
                .join("yt-dlp")
                .join("yt-dlp.exe")
        );
        assert_eq!(
            tools.quickjs_exe,
            tmp.path().join("LyricSync").join("bin").join("qjs.exe")
        );

        // Missing unpacked --onedir yt-dlp.exe fails cleanly.
        assert!(matches!(
            tools.validate_yt_dlp(),
            Err(DownloadError::MissingYtDlp(_))
        ));

        // Reject --onefile path sitting directly under bin\ (not bin\yt-dlp\).
        let bad_tools = ExternalToolPaths {
            yt_dlp_exe: runtime_paths.bin_dir().join("yt-dlp.exe"),
            quickjs_exe: tools.quickjs_exe.clone(),
        };
        assert!(matches!(
            bad_tools.validate_yt_dlp(),
            Err(DownloadError::InvalidYtDlpPath(_))
        ));

        // Create dummy unpacked files to verify detection and command configuration.
        std::fs::create_dir_all(tools.yt_dlp_exe.parent().unwrap()).unwrap();
        std::fs::write(&tools.yt_dlp_exe, b"").unwrap();
        std::fs::write(&tools.quickjs_exe, b"").unwrap();
        assert!(tools.validate_yt_dlp().is_ok());
        assert_eq!(tools.detected_quickjs(), Some(tools.quickjs_exe.as_path()));

        let args = build_yt_dlp_base_args(tools.detected_quickjs());
        for flag in YT_DLP_BASE_FLAGS {
            assert!(args.iter().any(|a| a == flag), "missing flag {flag}");
        }
        let js_pos = args
            .iter()
            .position(|a| a == "--js-runtimes")
            .expect("must pass --js-runtimes when qjs.exe is present");
        assert_eq!(
            args[js_pos + 1],
            format!("quickjs:{}", tools.quickjs_exe.display())
        );

        // Explicitly ensure NO deprecated player_client / android_vr flags exist.
        for arg in &args {
            let lower = arg.to_ascii_lowercase();
            assert!(!lower.contains("player_client"));
            assert!(!lower.contains("android_vr"));
        }

        // Verify PYTHONDONTWRITEBYTECODE=1 is set on the configured Command.
        let cmd = configure_yt_dlp_command(&tools.yt_dlp_exe, tools.detected_quickjs(), &[]);
        let has_no_bytecode = cmd.get_envs().any(|(k, v)| {
            k == PYTHON_NO_BYTECODE_ENV && v.and_then(|s| s.to_str()) == Some("1")
        });
        assert!(has_no_bytecode, "PYTHONDONTWRITEBYTECODE=1 must be set");
    }

    #[test]
    fn source_cascade_strict_duration_format_preference_and_dops_rejection() {
        let track = sample_track(243_000); // 243.0s

        // Helper to create a format entry.
        let mk_fmt = |id: &str, ext: &str, acodec: &str, proto: &str, url: &str| YtDlpFormat {
            format_id: id.to_owned(),
            url: Some(url.to_owned()),
            ext: Some(ext.to_owned()),
            acodec: Some(acodec.to_owned()),
            vcodec: Some("none".to_owned()),
            protocol: Some(proto.to_owned()),
            abr: Some(128.0),
            ..Default::default()
        };

        // 1. Opus-in-MP4 must be rejected (avoids dOps bug).
        let opus_mp4 = mk_fmt("338", "m4a", "opus", "https", "https://example.test/opus.m4a");
        assert_eq!(classify_format(&opus_mp4), None);

        // 2. Duration delta > 1.5s is strictly rejected.
        let too_long = YtDlpEntry {
            title: Some("M83 - Midnight City".to_owned()),
            duration: Some(244.51), // +1.51s > 1.5s
            formats: vec![mk_fmt(
                "251",
                "webm",
                "opus",
                "https",
                "https://example.test/251.webm",
            )],
            ..Default::default()
        };
        assert!(
            evaluate_candidate(
                &too_long,
                AudioSource::YouTubeMusic,
                &track,
                MAX_DURATION_DELTA_SECS,
                MAX_AUDIO_BYTES
            )
            .is_none()
        );

        // 3. Disallowed variant ("Live" / "Sped Up") is rejected.
        let live_ver = YtDlpEntry {
            title: Some("M83 - Midnight City (Live at Coachella)".to_owned()),
            duration: Some(243.0),
            formats: vec![mk_fmt(
                "251",
                "webm",
                "opus",
                "https",
                "https://example.test/live.webm",
            )],
            ..Default::default()
        };
        assert!(
            evaluate_candidate(
                &live_ver,
                AudioSource::YouTubeMusic,
                &track,
                MAX_DURATION_DELTA_SECS,
                MAX_AUDIO_BYTES
            )
            .is_none()
        );

        // 4. Non-fragmented WebM Opus on YouTube Music Art Track beats SoundCloud HLS `.m3u8`,
        // while SoundCloud HLS remains a valid match when alone.
        let sc_hls = YtDlpEntry {
            title: Some("M83 - Midnight City".to_owned()),
            uploader: Some("M83".to_owned()),
            duration: Some(243.4), // +0.4s within ±1.5s
            formats: vec![mk_fmt(
                "hls_aac_160",
                "m4a",
                "mp4a.40.2",
                "m3u8_native",
                "https://cf-hls-media.sndcdn.com/playlist.m3u8",
            )],
            ..Default::default()
        };
        let ytm_art_track = YtDlpEntry {
            title: Some("Midnight City".to_owned()),
            track: Some("Midnight City".to_owned()),
            artist: Some("M83".to_owned()),
            channel: Some("M83 - Topic".to_owned()),
            description: Some("Provided to YouTube by Mute\n\nMidnight City · M83".to_owned()),
            duration: Some(243.5), // +0.5s within ±1.5s
            formats: vec![
                mk_fmt("338", "m4a", "opus", "https", "https://example.test/opus.m4a"),
                mk_fmt("140", "m4a", "mp4a.40.2", "https", "https://example.test/140.m4a"),
                mk_fmt("251", "webm", "opus", "https", "https://example.test/251.webm"),
            ],
            ..Default::default()
        };

        assert!(is_youtube_music_art_track(&ytm_art_track));

        // SoundCloud HLS alone is accepted.
        let only_sc = select_best_candidate(&[(AudioSource::SoundCloud, sc_hls.clone())], &track)
            .expect("SoundCloud HLS within ±1.5s should match");
        assert_eq!(only_sc.format.kind, AudioStreamKind::HlsAudio);

        // Combined cascade prefers non-fragmented WebM Opus Art Track.
        let best = select_best_candidate(
            &[
                (AudioSource::SoundCloud, sc_hls),
                (AudioSource::YouTubeMusic, ytm_art_track),
            ],
            &track,
        )
        .expect("cascade should pick best match");
        assert_eq!(best.source, AudioSource::YouTubeMusic);
        assert_eq!(best.format.kind, AudioStreamKind::DirectWebmOpus);
        assert_eq!(best.format.format_id, "251");
    }

    #[test]
    fn hls_playlist_parsing_and_id3_stripping() {
        let base = Url::parse("https://cdn.example.test/hls/master.m3u8").unwrap();
        let master = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS=\"mp4a.40.5\"
low/audio.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=160000,CODECS=\"mp4a.40.2\"
high/audio.m3u8
";
        let parsed = parse_hls_playlist(master, &base).unwrap();
        match parsed {
            HlsPlaylist::Master { variants } => {
                assert_eq!(variants.len(), 2);
                assert_eq!(
                    variants[1].url.as_str(),
                    "https://cdn.example.test/hls/high/audio.m3u8"
                );
            }
            _ => panic!("expected master playlist"),
        }

        // Encrypted HLS must be explicitly rejected.
        let encrypted = "\
#EXTM3U
#EXT-X-KEY:METHOD=AES-128,URI=\"https://cdn.example.test/key\"
#EXTINF:5.0,
seg0.aac
";
        assert!(matches!(
            parse_hls_playlist(encrypted, &base),
            Err(DownloadError::EncryptedHls { .. })
        ));

        // ID3v2 header stripping before ADTS syncword.
        let mut seg = Vec::new();
        // ID3v2.4 header with 5-byte payload: "ID3", v4, rev0, flags0, synchsafe len 5
        seg.extend_from_slice(b"ID3\x04\x00\x00\x00\x00\x00\x05hello");
        seg.extend_from_slice(&[0xFF, 0xF1, 0x50, 0x80, 0x00, 0x1F, 0xFC]);
        let stripped = strip_leading_id3v2(&seg);
        assert_eq!(stripped, &[0xFF, 0xF1, 0x50, 0x80, 0x00, 0x1F, 0xFC]);
    }

    #[tokio::test]
    async fn hls_in_ram_assembler_concatenates_adts_and_enforces_ram_cap() {
        // Build two real ADTS frames using rusty_aac::AacEncoder, wrap each in an ID3v2 HLS tag.
        let sr = 44_100u32;
        let pcm: Vec<f32> = (0..4096)
            .map(|i| {
                let t = i as f64 / f64::from(sr);
                (2.0 * std::f64::consts::PI * 440.0 * t).sin() as f32 * 0.4
            })
            .collect();
        let mut enc = rusty_aac::AacEncoder::new(rusty_aac::AacEncoderConfig::default());
        enc.push_pcm(&pcm, 1, sr).unwrap();
        enc.finish();
        let mut adts_frames: Vec<Vec<u8>> = Vec::new();
        while let Ok(pkt) = enc.next_packet() {
            let hdr = rusty_aac::AdtsHeader {
                object_type: 2,
                sample_rate: sr,
                channels: 1,
                frame_length: 7 + pkt.data.len(),
                header_len: 7,
            };
            let mut frame = rusty_aac::write_adts_header(&hdr).to_vec();
            frame.extend_from_slice(&pkt.data);
            adts_frames.push(frame);
        }
        assert!(adts_frames.len() >= 2);
        let mid = adts_frames.len() / 2;

        // Prepend ID3v2 timestamp header to each HLS segment just like SoundCloud/Apple HLS.
        let mut seg1 = b"ID3\x04\x00\x00\x00\x00\x00\x04PRIV".to_vec();
        for f in &adts_frames[..mid] {
            seg1.extend_from_slice(f);
        }
        let mut seg2 = b"ID3\x04\x00\x00\x00\x00\x00\x04PRIV".to_vec();
        for f in &adts_frames[mid..] {
            seg2.extend_from_slice(f);
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let seg1_clone = seg1.clone();
        let seg2_clone = seg2.clone();
        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let s1 = seg1_clone.clone();
                let s2 = seg2_clone.clone();
                tokio::spawn(async move {
                    let mut req = [0u8; 2048];
                    let n = sock.read(&mut req).await.unwrap_or(0);
                    let req_str = String::from_utf8_lossy(&req[..n]);
                    let path = req_str
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");

                    let (ctype, body): (&str, Vec<u8>) = match path {
                        "/playlist.m3u8" => (
                            "application/vnd.apple.mpegurl",
                            b"#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:0.05,\nseg1.aac\n#EXTINF:0.05,\nseg2.aac\n#EXT-X-ENDLIST\n"
                                .to_vec(),
                        ),
                        "/seg1.aac" => ("audio/aac", s1),
                        "/seg2.aac" => ("audio/aac", s2),
                        _ => ("text/plain", b"not found".to_vec()),
                    };

                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(header.as_bytes()).await;
                    let _ = sock.write_all(&body).await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let rp = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        let cfg = AudioDownloaderConfig::from_runtime_paths(&rp);
        let dl = AudioDownloader::new(cfg.clone()).unwrap();

        let url = Url::parse(&format!("http://{addr}/playlist.m3u8")).unwrap();
        let assembled = dl
            .download_and_assemble_hls(&url, HeaderMap::new(), AudioSource::SoundCloud, None)
            .await
            .expect("HLS in-RAM assembly should succeed");

        assert_eq!(assembled.container_hint.as_deref(), Some("aac"));
        // Verify assembled ADTS stream decodes cleanly via pure-Rust rusty_aac!
        let decoded = crate::decode::decode_for_pass2(assembled.data, assembled.container_hint.as_deref())
            .expect("assembled HLS ADTS must decode cleanly");
        assert_eq!(decoded.sample_rate, 44_100);
        assert_eq!(decoded.channels, 2);
        assert!(!decoded.was_resampled);
        assert!(decoded.frames() >= 4096);

        // Now verify the cumulative RAM cap aborts when total HLS bytes exceed `max_bytes`.
        let mut tiny_cfg = cfg;
        tiny_cfg.max_bytes = seg1.len().saturating_sub(10).max(16);
        let tight_dl = AudioDownloader::new(tiny_cfg).unwrap();
        let err = tight_dl
            .download_and_assemble_hls(&url, HeaderMap::new(), AudioSource::SoundCloud, None)
            .await
            .expect_err("HLS exceeding RAM cap must abort");
        assert!(matches!(err, DownloadError::SizeLimitExceeded { .. }));

        server.abort();
    }

    #[test]
    fn local_audio_loader_enforces_size_and_duration_safety_checks() {
        let tmp = tempfile::tempdir().unwrap();

        // Build a valid 2-second 16 kHz mono WAV file.
        let wav_path = tmp.path().join("sample.wav");
        let wav_bytes = make_test_wav(16_000, 1, 32_000, 440.0);
        std::fs::write(&wav_path, &wav_bytes).unwrap();

        // Valid load succeeds and probes ~2.0s duration.
        let loaded = load_local_audio(&wav_path).unwrap();
        assert_eq!(loaded.source, AudioSource::LocalFile);
        assert_eq!(loaded.container_hint.as_deref(), Some("wav"));
        let dur = loaded.duration_secs.expect("WAV duration should be probed");
        assert!((dur - 2.0).abs() < 0.01);

        // Tight size limit rejects file cleanly.
        let size_err = load_local_audio_with_limits(&wav_path, 1024, MAX_AUDIO_DURATION_SECS)
            .expect_err("over-size local file must be rejected");
        assert!(matches!(
            size_err,
            DownloadError::SizeLimitExceeded { max_bytes: 1024 }
        ));

        // Tight duration limit rejects file cleanly.
        let dur_err = load_local_audio_with_limits(&wav_path, MAX_AUDIO_BYTES, 1.0)
            .expect_err("over-duration local file must be rejected");
        assert!(matches!(dur_err, DownloadError::DurationExceeded { .. }));
    }

    fn make_test_wav(sample_rate: u32, channels: u16, frames: usize, freq_hz: f64) -> Vec<u8> {
        let data_bytes = (frames * channels as usize * 2) as u32;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        let byte_rate = sample_rate * u32::from(channels) * 2;
        out.extend_from_slice(&byte_rate.to_le_bytes());
        let block_align = channels * 2;
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let t = i as f64 / f64::from(sample_rate);
            let s = ((2.0 * std::f64::consts::PI * freq_hz * t).sin() * 0.5 * 32767.0) as i16;
            for _ in 0..channels {
                out.extend_from_slice(&s.to_le_bytes());
            }
        }
        out
    }
}
