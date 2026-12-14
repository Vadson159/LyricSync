//! LRCLIB HTTP client, native pure-Rust SHA-256 Proof-of-Work solver, publish safety checks,
//! and 5-factor auto-publish confidence gate.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use reqwest::header::{RETRY_AFTER, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::lyricsfile::{to_lrc, to_lyricsfile_yaml};
use crate::models::{LyricsDocument, TrackMetadata};

/// Default LRCLIB API base URL.
pub const DEFAULT_LRCLIB_BASE_URL: &str = "https://lrclib.net";

/// Default named `User-Agent` sent on every LRCLIB HTTP request.
pub const DEFAULT_USER_AGENT: &str = concat!(
    "LyricSync/",
    env!("CARGO_PKG_VERSION"),
    " (https://github.com/lyricsync/lyricsync)"
);

/// Default HTTP timeout for standard LRCLIB GET/publish calls.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Required HTTP timeout for `POST /api/request-challenge` (90 seconds).
pub const REQUEST_CHALLENGE_TIMEOUT: Duration = Duration::from_secs(90);

/// Maximum lifetime (5 minutes) of an LRCLIB PoW challenge token.
pub const POW_CHALLENGE_TTL: Duration = Duration::from_secs(5 * 60);

/// Default number of retries on HTTP `503 Service Unavailable` for `/api/request-challenge`.
pub const DEFAULT_MAX_CHALLENGE_RETRIES: usize = 3;

/// Fallback retry delay when a `503` response omits or has an unparseable `Retry-After` header.
pub const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(5);

/// Upper cap applied to a server-supplied `Retry-After` header so requests never stall unboundedly.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(90);

/// LRCLIB Publish Token HTTP header.
pub const PUBLISH_TOKEN_HEADER: &str = "X-Publish-Token";

/// Errors returned by [`LrclibClient`] and native PoW helpers.
#[derive(Debug, Error)]
pub enum LrclibError {
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("LRCLIB returned unexpected HTTP status {status}: {body}")]
    HttpStatus { status: StatusCode, body: String },

    #[error("LRCLIB /api/request-challenge unavailable (503) after {retries} retries")]
    ServiceUnavailable { retries: usize },

    #[error("invalid PoW target hex: {0:?}")]
    InvalidTargetHex(String),

    #[error("PoW target is all zeros and cannot be solved")]
    UnsolvableTarget,

    #[error("PoW challenge expired after {ttl:?}")]
    ChallengeExpired { ttl: Duration },

    #[error("background PoW task failed: {0}")]
    PowTaskJoin(String),

    #[error("publishing blocked: {0}")]
    PublishBlocked(#[from] PublishBlockReason),
}

/// Reasons publishing to LRCLIB is blocked before requesting a challenge or uploading.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PublishBlockReason {
    #[error("local Spotify tracks (spotify:local:) must never be published")]
    LocalTrack,

    #[error("LRCLIB /api/get already has synced lyrics or word sync (record id {record_id})")]
    AlreadySyncedOnGet { record_id: i64 },

    #[error("LRCLIB /api/search already has synced lyrics or word sync (record id {record_id})")]
    AlreadySyncedOnSearch { record_id: i64 },

    #[error("pre-synced third-party lyrics ({provider}) must never be re-published to LRCLIB")]
    ThirdPartyPreSyncedLyrics { provider: String },
}

/// Outcome of [`LrclibClient::check_safe_to_publish`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishSafetyStatus {
    Allowed,
    Blocked(PublishBlockReason),
}

/// Formatted track metadata matching `ProviderLRCLIB.js` query conventions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattedLrclibQuery {
    pub track_name: String,
    pub artist_name: String,
    pub album_name: Option<String>,
    pub duration_secs: Option<u64>,
}

/// Formats [`TrackMetadata`] to match `ProviderLRCLIB.js` (`track_name`, `artist_name`,
/// optional `album_name`, and duration rounded to whole seconds).
#[must_use]
pub fn format_provider_lrclib_metadata(track: &TrackMetadata) -> FormattedLrclibQuery {
    let track_name = collapse_whitespace(&track.track_name);
    let artist_name = collapse_whitespace(&track.artist_name);
    let album_clean = collapse_whitespace(&track.album_name);
    let album_name = if album_clean.is_empty() {
        None
    } else {
        Some(album_clean)
    };
    let duration_secs = if track.duration_ms > 0 {
        Some(track.duration_secs_rounded())
    } else {
        None
    };

    FormattedLrclibQuery {
        track_name,
        artist_name,
        album_name,
        duration_secs,
    }
}

/// Lyrics record returned by LRCLIB `/api/get` and `/api/search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LrclibRecord {
    pub id: i64,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub track_name: Option<String>,
    #[serde(default)]
    pub artist_name: Option<String>,
    #[serde(default)]
    pub album_name: Option<String>,
    #[serde(default)]
    pub duration: Option<f64>,
    #[serde(default)]
    pub instrumental: bool,
    #[serde(default)]
    pub plain_lyrics: Option<String>,
    #[serde(default)]
    pub synced_lyrics: Option<String>,
    #[serde(default)]
    pub lyricsfile: Option<String>,
    #[serde(default)]
    pub has_word_sync: bool,
}

impl LrclibRecord {
    /// Returns the track title field (`trackName` if present, otherwise `name`).
    #[must_use]
    pub fn effective_track_name(&self) -> Option<&str> {
        self.track_name.as_deref().or(self.name.as_deref())
    }

    /// Returns `true` if `syncedLyrics` contains non-whitespace synced lyrics.
    #[must_use]
    pub fn has_synced_lyrics(&self) -> bool {
        self.synced_lyrics
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }

    /// Returns `true` if this LRCLIB record already provides synced lyrics or word-level sync.
    #[must_use]
    pub fn has_existing_sync(&self) -> bool {
        self.has_word_sync || self.has_synced_lyrics()
    }
}

/// Response returned by `POST /api/request-challenge`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeResponse {
    pub prefix: String,
    pub target: String,
}

/// Solved native SHA-256 Proof-of-Work token ready for `X-Publish-Token`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PowSolution {
    pub prefix: String,
    pub nonce: u64,
    pub hash_hex: String,
    pub elapsed: Duration,
}

impl PowSolution {
    /// Formats the `X-Publish-Token` header value (`"{prefix}:{nonce}"`).
    #[must_use]
    pub fn publish_token(&self) -> String {
        format!("{}:{}", self.prefix, self.nonce)
    }
}

/// Request JSON sent to `POST /api/publish`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PublishPayload {
    pub track_name: String,
    pub artist_name: String,
    pub album_name: String,
    pub duration: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plain_lyrics: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synced_lyrics: Option<String>,
    pub lyricsfile: String,
}

/// Receipt returned after a successful `POST /api/publish`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishReceipt {
    pub publish_token: String,
    pub pow_elapsed: Duration,
}

// ============================================================================
// Native Pure-Rust SHA-256 PoW Solver
// ============================================================================

/// Decodes a 64-character hex string (case-insensitive) into a 32-byte big-endian SHA-256 target.
pub fn decode_target_hex(target_hex: &str) -> Result<[u8; 32], LrclibError> {
    let trimmed = target_hex.trim();
    if trimmed.len() != 64 {
        return Err(LrclibError::InvalidTargetHex(target_hex.to_owned()));
    }
    let bytes = trimmed.as_bytes();
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[i * 2])
            .ok_or_else(|| LrclibError::InvalidTargetHex(target_hex.to_owned()))?;
        let lo = hex_nibble(bytes[i * 2 + 1])
            .ok_or_else(|| LrclibError::InvalidTargetHex(target_hex.to_owned()))?;
        *slot = (hi << 4) | lo;
    }
    Ok(out)
}

/// Verifies whether `SHA256("{prefix}{nonce}") <= target`.
pub fn verify_pow(prefix: &str, nonce: u64, target_hex: &str) -> Result<bool, LrclibError> {
    let target = decode_target_hex(target_hex)?;
    let mut hasher = Sha256::new();
    hasher.update(prefix.as_bytes());
    let mut digits = [0u8; 20];
    hasher.update(format_u64_ascii(nonce, &mut digits));
    let digest = hasher.finalize();
    Ok(digest.as_slice() <= target.as_slice())
}

/// Solves an LRCLIB SHA-256 PoW challenge in pure Rust respecting the default 5-minute TTL.
pub fn solve_pow(prefix: &str, target_hex: &str) -> Result<PowSolution, LrclibError> {
    solve_pow_with_ttl(prefix, target_hex, POW_CHALLENGE_TTL)
}

/// Solves an LRCLIB SHA-256 PoW challenge in pure Rust with a custom TTL deadline.
///
/// Uses a pre-hashed prefix state and stack-allocated decimal nonce formatting (zero heap
/// allocations per iteration, zero Python/multiprocessing).
pub fn solve_pow_with_ttl(
    prefix: &str,
    target_hex: &str,
    ttl: Duration,
) -> Result<PowSolution, LrclibError> {
    let target = decode_target_hex(target_hex)?;
    if target == [0u8; 32] {
        return Err(LrclibError::UnsolvableTarget);
    }

    let started = Instant::now();
    if ttl.is_zero() {
        return Err(LrclibError::ChallengeExpired { ttl });
    }

    let mut base_hasher = Sha256::new();
    base_hasher.update(prefix.as_bytes());

    let mut digits_buf = [0u8; 20];
    let mut nonce: u64 = 0;

    loop {
        if (nonce & 0x0FFF) == 0 && started.elapsed() >= ttl {
            return Err(LrclibError::ChallengeExpired { ttl });
        }

        let mut hasher = base_hasher.clone();
        hasher.update(format_u64_ascii(nonce, &mut digits_buf));
        let digest = hasher.finalize();

        if digest.as_slice() < target.as_slice() {
            return Ok(PowSolution {
                prefix: prefix.to_owned(),
                nonce,
                hash_hex: encode_hex_lower(&digest),
                elapsed: started.elapsed(),
            });
        }

        nonce = nonce
            .checked_add(1)
            .ok_or(LrclibError::ChallengeExpired { ttl })?;
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn format_u64_ascii(mut value: u64, buf: &mut [u8; 20]) -> &[u8] {
    if value == 0 {
        buf[19] = b'0';
        return &buf[19..];
    }
    let mut pos = buf.len();
    while value > 0 {
        pos -= 1;
        buf[pos] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    &buf[pos..]
}

// ============================================================================
// 5-Factor Confidence Gate
// ============================================================================

/// CTC acoustic vocal-activity metrics used by Factor 5 (instrumental check).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CtcVocalMetrics {
    /// Fraction of CTC frames with non-blank vocal emission mass in `[0.0, 1.0]`.
    pub non_blank_ratio: f32,
    /// Mean frame Shannon entropy (in nats, `>= 0.0`). High entropy indicates diffuse noise or
    /// instrumental audio rather than confident vocal phonemes.
    pub mean_frame_entropy: f32,
}

/// Threshold configuration for the 5-factor auto-publish confidence gate.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfidenceGateConfig {
    /// Factor 1: maximum allowed difference between aligned audio and Spotify duration (1500 ms).
    pub max_duration_delta_ms: u64,
    /// Factor 3: minimum mean CTC confidence across aligned words (`0.75`).
    pub min_mean_ctc_confidence: f32,
    /// Factor 3: maximum duration of any single word (`4000 ms`).
    pub max_word_duration_ms: u64,
    /// Factor 3: minimum duration for a line not to be classified as collapsed (`100 ms`).
    pub min_line_duration_ms: u64,
    /// Factor 3: maximum plausible syllable rate per line (`10.0 syl/s`).
    pub max_syllables_per_sec: f64,
    /// Factor 5: minimum fraction of non-blank CTC frames confirming vocals (`0.08`).
    pub min_ctc_non_blank_ratio: f32,
    /// Factor 5: maximum mean CTC frame entropy confirming sharp vocal emissions (`2.5` nats).
    pub max_ctc_entropy: f32,
}

impl Default for ConfidenceGateConfig {
    fn default() -> Self {
        Self {
            max_duration_delta_ms: 1_500,
            min_mean_ctc_confidence: 0.75,
            max_word_duration_ms: 4_000,
            min_line_duration_ms: 100,
            max_syllables_per_sec: 10.0,
            min_ctc_non_blank_ratio: 0.08,
            max_ctc_entropy: 2.5,
        }
    }
}

/// All inputs required to evaluate the 5-factor auto-publish confidence gate.
#[derive(Debug, Clone)]
pub struct ConfidenceGateInput<'a> {
    /// Candidate synchronized lyrics document.
    pub document: &'a LyricsDocument,
    /// Actual duration (in ms) of the audio stream used for alignment.
    pub audio_duration_ms: u64,
    /// `true` if lyrics were generated by ASR rather than a text source (Factor 2).
    pub is_asr_derived: bool,
    /// CTC vocal-activity and entropy diagnostics (Factor 5).
    pub ctc_vocal_metrics: CtcVocalMetrics,
}

/// Structural anomaly detected during Factor 3 validation.
#[derive(Debug, Clone, PartialEq)]
pub enum StructuralAnomaly {
    EmptyAlignment,
    WordTooLong {
        line_index: usize,
        word_index: usize,
        duration_ms: u64,
    },
    CollapsedWord {
        line_index: usize,
        word_index: usize,
    },
    NonMonotonicWord {
        line_index: usize,
        word_index: usize,
    },
    CollapsedLine {
        line_index: usize,
        start_ms: u64,
        end_ms: u64,
    },
    ImpossibleSyllableRate {
        line_index: usize,
        syllables: usize,
        duration_ms: u64,
        syllables_per_sec: f64,
    },
}

/// Specific reason(s) why the 5-factor confidence gate declined auto-publishing.
#[derive(Debug, Clone, PartialEq)]
pub enum GateRejectionReason {
    LocalTrack,
    DurationMismatch {
        spotify_duration_ms: u64,
        audio_duration_ms: u64,
        delta_ms: u64,
    },
    AsrLyricsNotAllowed,
    LowMeanConfidence {
        mean_confidence: f32,
        threshold: f32,
    },
    Structural(StructuralAnomaly),
    UnexpandedRepetitionMarker {
        marker: String,
    },
    InstrumentalFlagged,
    InstrumentalMetadataKeyword {
        keyword: String,
    },
    InsufficientVocalActivity {
        non_blank_ratio: f32,
        mean_frame_entropy: f32,
    },
}

/// Detailed result returned by [`should_auto_publish`] and [`should_auto_publish_with_config`].
#[derive(Debug, Clone, PartialEq)]
pub struct ConfidenceGateDecision {
    pub allowed: bool,
    pub mean_ctc_confidence: f32,
    pub reasons: Vec<GateRejectionReason>,
}

/// Evaluates the 5-factor auto-publish confidence gate with default thresholds:
///
/// 1. Duration matches Spotify within `±1.5s`.
/// 2. Lyrics came from a text source (not ASR).
/// 3. High mean CTC confidence and 0 structural anomalies (no word > 4000ms, no collapsed lines,
///    no impossible syllable rate > 10 syl/s).
/// 4. No unexpanded repetition markers (`x2`, `x4`, etc.).
/// 5. Instrumental check passed (no `Instrumental`/`Beat`/`Type Beat`/`Karaoke`/`Minus` in
///    title/album AND CTC non-blank/entropy check confirms vocals).
#[must_use]
pub fn should_auto_publish(input: &ConfidenceGateInput<'_>) -> ConfidenceGateDecision {
    should_auto_publish_with_config(input, &ConfidenceGateConfig::default())
}

/// Evaluates the 5-factor auto-publish confidence gate with a custom [`ConfidenceGateConfig`].
#[must_use]
pub fn should_auto_publish_with_config(
    input: &ConfidenceGateInput<'_>,
    config: &ConfidenceGateConfig,
) -> ConfidenceGateDecision {
    let doc = input.document;
    let mut reasons = Vec::new();

    if doc.track.is_local_track() {
        reasons.push(GateRejectionReason::LocalTrack);
    }

    // Factor 1: Duration matches Spotify within ±1.5s.
    let spotify_ms = doc.track.duration_ms;
    let audio_ms = input.audio_duration_ms;
    let delta_ms = spotify_ms.abs_diff(audio_ms);
    if spotify_ms == 0 || audio_ms == 0 || delta_ms > config.max_duration_delta_ms {
        reasons.push(GateRejectionReason::DurationMismatch {
            spotify_duration_ms: spotify_ms,
            audio_duration_ms: audio_ms,
            delta_ms,
        });
    }

    // Factor 2: Lyrics came from a text source (not ASR).
    if input.is_asr_derived || !doc.source.is_text_source() {
        reasons.push(GateRejectionReason::AsrLyricsNotAllowed);
    }

    // Factor 3: High mean CTC confidence and 0 structural anomalies.
    let mut conf_sum = 0.0f64;
    let mut word_count = 0usize;
    let mut has_invalid_conf = false;

    if doc.lines.is_empty() {
        reasons.push(GateRejectionReason::Structural(
            StructuralAnomaly::EmptyAlignment,
        ));
    } else {
        for (line_idx, line) in doc.lines.iter().enumerate() {
            let line_dur = line.duration_ms();
            let collapsed_time = line.end_ms <= line.start_ms
                || line_dur < config.min_line_duration_ms
                || (line_idx > 0 && line.start_ms <= doc.lines[line_idx - 1].start_ms);

            if collapsed_time {
                reasons.push(GateRejectionReason::Structural(
                    StructuralAnomaly::CollapsedLine {
                        line_index: line_idx,
                        start_ms: line.start_ms,
                        end_ms: line.end_ms,
                    },
                ));
            } else {
                let syllables = estimate_syllables(&line.text);
                if syllables > 0 {
                    let rate = syllables as f64 / (line_dur as f64 / 1000.0);
                    if rate > config.max_syllables_per_sec {
                        reasons.push(GateRejectionReason::Structural(
                            StructuralAnomaly::ImpossibleSyllableRate {
                                line_index: line_idx,
                                syllables,
                                duration_ms: line_dur,
                                syllables_per_sec: rate,
                            },
                        ));
                    }
                }
            }

            if line.words.is_empty() {
                reasons.push(GateRejectionReason::Structural(
                    StructuralAnomaly::CollapsedLine {
                        line_index: line_idx,
                        start_ms: line.start_ms,
                        end_ms: line.end_ms,
                    },
                ));
                continue;
            }

            for (word_idx, word) in line.words.iter().enumerate() {
                if !word.confidence.is_finite() || word.confidence < 0.0 {
                    has_invalid_conf = true;
                } else {
                    conf_sum += f64::from(word.confidence);
                }
                word_count += 1;

                if word.end_ms <= word.start_ms {
                    reasons.push(GateRejectionReason::Structural(
                        StructuralAnomaly::CollapsedWord {
                            line_index: line_idx,
                            word_index: word_idx,
                        },
                    ));
                } else if word.duration_ms() > config.max_word_duration_ms {
                    reasons.push(GateRejectionReason::Structural(
                        StructuralAnomaly::WordTooLong {
                            line_index: line_idx,
                            word_index: word_idx,
                            duration_ms: word.duration_ms(),
                        },
                    ));
                }

                if word_idx > 0 && word.start_ms < line.words[word_idx - 1].start_ms {
                    reasons.push(GateRejectionReason::Structural(
                        StructuralAnomaly::NonMonotonicWord {
                            line_index: line_idx,
                            word_index: word_idx,
                        },
                    ));
                }
            }
        }
    }

    let mean_ctc_confidence = if word_count == 0 || has_invalid_conf {
        0.0
    } else {
        (conf_sum / word_count as f64) as f32
    };

    if word_count == 0 {
        if !doc.lines.is_empty() {
            reasons.push(GateRejectionReason::Structural(
                StructuralAnomaly::EmptyAlignment,
            ));
        }
    } else if mean_ctc_confidence < config.min_mean_ctc_confidence {
        reasons.push(GateRejectionReason::LowMeanConfidence {
            mean_confidence: mean_ctc_confidence,
            threshold: config.min_mean_ctc_confidence,
        });
    }

    // Factor 4: No unexpanded repetition markers (`x2`, `x4`, etc.).
    let repetition_hit = find_unexpanded_repetition_marker(&doc.plain).or_else(|| {
        doc.lines
            .iter()
            .find_map(|line| find_unexpanded_repetition_marker(&line.text))
    });
    if let Some(marker) = repetition_hit {
        reasons.push(GateRejectionReason::UnexpandedRepetitionMarker { marker });
    }

    // Factor 5: Instrumental check (metadata title/album keywords AND CTC non-blank/entropy check).
    if doc.instrumental {
        reasons.push(GateRejectionReason::InstrumentalFlagged);
    }
    if let Some(keyword) = find_instrumental_keyword(&doc.track.track_name)
        .or_else(|| find_instrumental_keyword(&doc.track.album_name))
    {
        reasons.push(GateRejectionReason::InstrumentalMetadataKeyword { keyword });
    }
    let metrics = input.ctc_vocal_metrics;
    let vocals_confirmed = metrics.non_blank_ratio.is_finite()
        && metrics.mean_frame_entropy.is_finite()
        && metrics.non_blank_ratio >= config.min_ctc_non_blank_ratio
        && metrics.mean_frame_entropy >= 0.0
        && metrics.mean_frame_entropy <= config.max_ctc_entropy;
    if !vocals_confirmed {
        reasons.push(GateRejectionReason::InsufficientVocalActivity {
            non_blank_ratio: metrics.non_blank_ratio,
            mean_frame_entropy: metrics.mean_frame_entropy,
        });
    }

    ConfidenceGateDecision {
        allowed: reasons.is_empty(),
        mean_ctc_confidence,
        reasons,
    }
}

/// Detects unexpanded lyric repetition markers such as `x2`, `x4`, `(x2)`, `[x4]`, `×3`, `(2x)`.
#[must_use]
pub fn find_unexpanded_repetition_marker(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }

    // 1. Inspect bracketed/parenthesized segments (catches `(x 2)`, `[x 4]`, `(repeat x2)`).
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut i = 0;
    while i < chars.len() {
        let open = chars[i].1;
        let close = match open {
            '(' => Some(')'),
            '[' => Some(']'),
            '{' => Some('}'),
            _ => None,
        };
        if let Some(close_ch) = close {
            if let Some(end_idx) = chars[i + 1..].iter().position(|&(_, c)| c == close_ch) {
                let start_byte = chars[i].0 + open.len_utf8();
                let end_byte = chars[i + 1 + end_idx].0;
                let inner = &text[start_byte..end_byte];
                if let Some(marker) = match_bracketed_repetition(inner) {
                    return Some(marker);
                }
                i += end_idx + 2;
                continue;
            }
        }
        i += 1;
    }

    // 2. Inspect whitespace/punctuation-delimited standalone tokens.
    for raw_token in text.split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '/' | '|')
    }) {
        let token = raw_token.trim_matches(|c: char| matches!(c, '.' | '!' | '?' | ':' | '"' | '\''));
        if is_repetition_marker_token(token) {
            return Some(token.to_owned());
        }
    }

    None
}

fn match_bracketed_repetition(inner: &str) -> Option<String> {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return None;
    }
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if is_repetition_marker_token(&compact) {
        return Some(trimmed.to_owned());
    }
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 2 && parts[0].eq_ignore_ascii_case("repeat") {
        let second = parts[1].trim_matches(|c: char| !c.is_alphanumeric() && c != '×');
        if is_repetition_marker_token(second)
            || second.parse::<u32>().is_ok_and(|n| (2..=99).contains(&n))
        {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn is_repetition_marker_token(token: &str) -> bool {
    if token.len() < 2 {
        return false;
    }

    // Pattern A: `x2`, `X4`, `×3`
    let mut chars = token.chars();
    if let Some(first) = chars.next()
        && matches!(first, 'x' | 'X' | '×')
    {
        let rest = chars.as_str();
        if !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
            && rest.parse::<u32>().is_ok_and(|n| (2..=99).contains(&n))
        {
            return true;
        }
    }

    // Pattern B: `2x`, `4X`, `3×`
    let mut rev_chars = token.chars();
    if let Some(last) = rev_chars.next_back()
        && matches!(last, 'x' | 'X' | '×')
    {
        let prefix = rev_chars.as_str();
        if !prefix.is_empty()
            && prefix.chars().all(|c| c.is_ascii_digit())
            && prefix.parse::<u32>().is_ok_and(|n| (2..=99).contains(&n))
        {
            return true;
        }
    }

    false
}

/// Checks track title or album name for instrumental/karaoke/beat/minus indicators on whole-word
/// boundaries (case-insensitive), avoiding false positives such as `"Heartbeat"` or `"Beatles"`.
#[must_use]
pub fn find_instrumental_keyword(text: &str) -> Option<String> {
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect();

    for pair in words.windows(2) {
        if pair[0] == "type" && pair[1] == "beat" {
            return Some("type beat".to_owned());
        }
    }

    for word in &words {
        if matches!(word.as_str(), "instrumental" | "beat" | "karaoke" | "minus") {
            return Some(word.clone());
        }
    }

    None
}

/// Estimates syllable count for a lyric line across Latin/Cyrillic/Greek, CJK/Kana/Hangul, and
/// other scripts for Factor 3 syllable-rate anomaly detection.
#[must_use]
pub fn estimate_syllables(text: &str) -> usize {
    let mut total = 0usize;

    for raw_word in text.split_whitespace() {
        let mut word_syllables = 0usize;
        let mut phonetic_chars = Vec::new();
        let mut other_alpha_count = 0usize;

        for ch in raw_word.chars() {
            if is_cjk_or_hangul_syllable(ch) || is_kana_mora(ch) {
                word_syllables += 1;
            } else if is_latin_cyrillic_greek(ch) {
                phonetic_chars.push(ch);
            } else if ch.is_alphabetic() {
                other_alpha_count += 1;
            }
        }

        if !phonetic_chars.is_empty() {
            word_syllables += count_phonetic_word_syllables(&phonetic_chars);
        }
        if other_alpha_count > 0 {
            word_syllables += other_alpha_count.div_ceil(2);
        }

        total += word_syllables;
    }

    total
}

fn is_cjk_or_hangul_syllable(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{20000}'..='\u{323AF}'
        | '\u{AC00}'..='\u{D7AF}'
    )
}

fn is_kana_mora(ch: char) -> bool {
    let is_kana = matches!(ch, '\u{3041}'..='\u{3096}' | '\u{30A1}'..='\u{30FA}');
    if !is_kana {
        return false;
    }
    // Exclude small combining glide/geminate kana that merge into an adjacent mora.
    !matches!(
        ch,
        'ぁ' | 'ぃ'
            | 'ぅ'
            | 'ぇ'
            | 'ぉ'
            | 'っ'
            | 'ゃ'
            | 'ゅ'
            | 'ょ'
            | 'ゎ'
            | 'ァ'
            | 'ィ'
            | 'ゥ'
            | 'ェ'
            | 'ォ'
            | 'ッ'
            | 'ャ'
            | 'ュ'
            | 'ョ'
            | 'ヮ'
    )
}

fn is_latin_cyrillic_greek(ch: char) -> bool {
    matches!(
        ch,
        'A'..='Z'
        | 'a'..='z'
        | '\u{00C0}'..='\u{024F}'
        | '\u{0370}'..='\u{03FF}'
        | '\u{0400}'..='\u{04FF}'
        | '\u{1E00}'..='\u{1EFF}'
    )
}

fn is_phonetic_vowel(ch: char) -> bool {
    matches!(
        ch,
        'a' | 'e'
            | 'i'
            | 'o'
            | 'u'
            | 'y'
            | 'à'
            | 'á'
            | 'â'
            | 'ã'
            | 'ä'
            | 'å'
            | 'æ'
            | 'è'
            | 'é'
            | 'ê'
            | 'ë'
            | 'ì'
            | 'í'
            | 'î'
            | 'ï'
            | 'ò'
            | 'ó'
            | 'ô'
            | 'õ'
            | 'ö'
            | 'ø'
            | 'œ'
            | 'ù'
            | 'ú'
            | 'û'
            | 'ü'
            | 'ý'
            | 'ÿ'
            | 'а'
            | 'е'
            | 'ё'
            | 'и'
            | 'о'
            | 'у'
            | 'ы'
            | 'э'
            | 'ю'
            | 'я'
            | 'α'
            | 'ε'
            | 'η'
            | 'ι'
            | 'ο'
            | 'υ'
            | 'ω'
            | 'ά'
            | 'έ'
            | 'ή'
            | 'ί'
            | 'ό'
            | 'ύ'
            | 'ώ'
    )
}

fn count_phonetic_word_syllables(chars: &[char]) -> usize {
    let lower: Vec<char> = chars.iter().flat_map(|c| c.to_lowercase()).collect();
    let mut groups = 0usize;
    let mut prev_vowel = false;

    for &ch in &lower {
        let v = is_phonetic_vowel(ch);
        if v && !prev_vowel {
            groups += 1;
        }
        prev_vowel = v;
    }

    // Adjust common English silent trailing 'e' (e.g. "make", "time"), keeping "-le" ("table").
    if groups > 1 && lower.len() > 2 && lower.last() == Some(&'e') {
        let penult = lower[lower.len() - 2];
        if penult != 'l' && !is_phonetic_vowel(penult) {
            groups -= 1;
        }
    }

    groups.max(1)
}

// ============================================================================
// LRCLIB Async HTTP Client
// ============================================================================

/// Async HTTP client for the LRCLIB API (`https://lrclib.net`).
#[derive(Debug, Clone)]
pub struct LrclibClient {
    http: Client,
    base_url: String,
    user_agent: String,
    challenge_timeout: Duration,
    max_challenge_retries: usize,
    default_retry_after: Duration,
    pow_ttl: Duration,
}

impl LrclibClient {
    /// Creates a client targeting `https://lrclib.net` with the default LyricSync `User-Agent`.
    pub fn new() -> Result<Self, LrclibError> {
        Self::with_base_url(DEFAULT_LRCLIB_BASE_URL, DEFAULT_USER_AGENT)
    }

    /// Creates a client targeting a custom base URL and explicit `User-Agent` string.
    pub fn with_base_url(
        base_url: impl Into<String>,
        user_agent: impl Into<String>,
    ) -> Result<Self, LrclibError> {
        let user_agent = user_agent.into();
        let http = Client::builder()
            .user_agent(&user_agent)
            .timeout(DEFAULT_HTTP_TIMEOUT)
            .build()?;

        let base_url = base_url.into().trim_end_matches('/').to_owned();
        Ok(Self {
            http,
            base_url,
            user_agent,
            challenge_timeout: REQUEST_CHALLENGE_TIMEOUT,
            max_challenge_retries: DEFAULT_MAX_CHALLENGE_RETRIES,
            default_retry_after: DEFAULT_RETRY_AFTER,
            pow_ttl: POW_CHALLENGE_TTL,
        })
    }

    /// Returns the configured `User-Agent` header value.
    #[must_use]
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// Overrides challenge retry settings (useful for testing `503` + `Retry-After` without long sleeps).
    #[must_use]
    pub fn with_challenge_policy(
        mut self,
        challenge_timeout: Duration,
        max_challenge_retries: usize,
        default_retry_after: Duration,
        pow_ttl: Duration,
    ) -> Self {
        self.challenge_timeout = challenge_timeout;
        self.max_challenge_retries = max_challenge_retries;
        self.default_retry_after = default_retry_after;
        self.pow_ttl = pow_ttl;
        self
    }

    /// Queries `GET /api/get` using `ProviderLRCLIB.js`-formatted metadata.
    ///
    /// Returns `Ok(None)` when LRCLIB responds `404 Not Found`.
    pub async fn get_lyrics(
        &self,
        track: &TrackMetadata,
    ) -> Result<Option<LrclibRecord>, LrclibError> {
        let formatted = format_provider_lrclib_metadata(track);
        let mut params: Vec<(&str, String)> = vec![
            ("track_name", formatted.track_name),
            ("artist_name", formatted.artist_name),
        ];
        if let Some(album) = formatted.album_name {
            params.push(("album_name", album));
        }
        if let Some(dur) = formatted.duration_secs {
            params.push(("duration", dur.to_string()));
        }

        let url = format!("{}/api/get", self.base_url);
        let resp = self
            .http
            .get(url)
            .header(USER_AGENT, &self.user_agent)
            .query(&params)
            .send()
            .await?;

        if resp.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(LrclibError::HttpStatus { status, body });
        }

        Ok(Some(resp.json::<LrclibRecord>().await?))
    }

    /// Queries `GET /api/search` using `ProviderLRCLIB.js`-formatted `track_name` & `artist_name`.
    pub async fn search_lyrics(
        &self,
        track: &TrackMetadata,
    ) -> Result<Vec<LrclibRecord>, LrclibError> {
        let formatted = format_provider_lrclib_metadata(track);
        let params = vec![
            ("track_name", formatted.track_name),
            ("artist_name", formatted.artist_name),
        ];

        let url = format!("{}/api/search", self.base_url);
        let resp = self
            .http
            .get(url)
            .header(USER_AGENT, &self.user_agent)
            .query(&params)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(LrclibError::HttpStatus { status, body });
        }

        Ok(resp.json::<Vec<LrclibRecord>>().await?)
    }

    /// Queries `GET /api/search?q=<query>` for general free-text fallback searches.
    pub async fn search_lyrics_query(&self, query: &str) -> Result<Vec<LrclibRecord>, LrclibError> {
        let url = format!("{}/api/search", self.base_url);
        let resp = self
            .http
            .get(url)
            .header(USER_AGENT, &self.user_agent)
            .query(&[("q", query.trim())])
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(LrclibError::HttpStatus { status, body });
        }

        Ok(resp.json::<Vec<LrclibRecord>>().await?)
    }

    /// Performs the pre-publish safety check:
    /// - Rejects any `spotify:local:` / `is_local` track immediately.
    /// - Queries `/api/get` and rejects if `syncedLyrics` is present or `hasWordSync == true`.
    /// - Queries `/api/search` and rejects if any matching track already has `syncedLyrics` or
    ///   `hasWordSync == true`.
    pub async fn check_safe_to_publish(
        &self,
        track: &TrackMetadata,
    ) -> Result<PublishSafetyStatus, LrclibError> {
        if track.is_local_track() {
            return Ok(PublishSafetyStatus::Blocked(PublishBlockReason::LocalTrack));
        }

        if let Some(record) = self.get_lyrics(track).await?
            && record.has_existing_sync()
        {
            return Ok(PublishSafetyStatus::Blocked(
                PublishBlockReason::AlreadySyncedOnGet {
                    record_id: record.id,
                },
            ));
        }

        let results = self.search_lyrics(track).await?;
        for record in results {
            if record_matches_track(&record, track) && record.has_existing_sync() {
                return Ok(PublishSafetyStatus::Blocked(
                    PublishBlockReason::AlreadySyncedOnSearch {
                        record_id: record.id,
                    },
                ));
            }
        }

        Ok(PublishSafetyStatus::Allowed)
    }

    /// Calls `POST /api/request-challenge` with a 90s per-attempt timeout, retrying on HTTP `503`
    /// while honoring the `Retry-After` response header.
    pub async fn request_challenge(&self) -> Result<ChallengeResponse, LrclibError> {
        let url = format!("{}/api/request-challenge", self.base_url);

        for attempt in 0..=self.max_challenge_retries {
            let resp = self
                .http
                .post(&url)
                .header(USER_AGENT, &self.user_agent)
                .timeout(self.challenge_timeout)
                .send()
                .await?;

            if resp.status() == StatusCode::SERVICE_UNAVAILABLE {
                if attempt == self.max_challenge_retries {
                    return Err(LrclibError::ServiceUnavailable {
                        retries: self.max_challenge_retries,
                    });
                }
                let delay = resp
                    .headers()
                    .get(RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_retry_after)
                    .unwrap_or(self.default_retry_after)
                    .min(MAX_RETRY_AFTER);
                tokio::time::sleep(delay).await;
                continue;
            }

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                return Err(LrclibError::HttpStatus { status, body });
            }

            return Ok(resp.json::<ChallengeResponse>().await?);
        }

        Err(LrclibError::ServiceUnavailable {
            retries: self.max_challenge_retries,
        })
    }

    /// Publishes `doc` to LRCLIB (`POST /api/publish`) carrying Lyricsfile Draft 1.0 YAML in
    /// `lyricsfile` after:
    /// 1. Passing [`Self::check_safe_to_publish`] (blocking `spotify:local:` and existing syncs).
    /// 2. Fetching a PoW challenge via [`Self::request_challenge`] (90s timeout, `503` retries).
    /// 3. Solving the SHA-256 PoW natively in pure Rust within the 5-minute TTL.
    pub async fn publish_lyrics(&self, doc: &LyricsDocument) -> Result<PublishReceipt, LrclibError> {
        if let Some(attr) = &doc.attribution {
            return Err(LrclibError::PublishBlocked(
                PublishBlockReason::ThirdPartyPreSyncedLyrics {
                    provider: attr.provider_name.clone(),
                },
            ));
        }

        if let PublishSafetyStatus::Blocked(reason) = self.check_safe_to_publish(&doc.track).await?
        {
            return Err(LrclibError::PublishBlocked(reason));
        }

        let challenge = self.request_challenge().await?;
        let challenge_issued_at = Instant::now();
        let pow_ttl = self.pow_ttl;
        let prefix = challenge.prefix.clone();
        let target = challenge.target.clone();

        let solution =
            tokio::task::spawn_blocking(move || solve_pow_with_ttl(&prefix, &target, pow_ttl))
                .await
                .map_err(|e| LrclibError::PowTaskJoin(e.to_string()))??;

        if challenge_issued_at.elapsed() >= self.pow_ttl {
            return Err(LrclibError::ChallengeExpired { ttl: self.pow_ttl });
        }

        let formatted = format_provider_lrclib_metadata(&doc.track);
        let plain = doc.effective_plain();
        let synced = to_lrc(doc);
        let payload = PublishPayload {
            track_name: formatted.track_name,
            artist_name: formatted.artist_name,
            album_name: formatted.album_name.unwrap_or_default(),
            duration: formatted.duration_secs.unwrap_or(0),
            plain_lyrics: (!plain.is_empty()).then_some(plain),
            synced_lyrics: (!synced.is_empty()).then_some(synced),
            lyricsfile: to_lyricsfile_yaml(doc),
        };

        let publish_token = solution.publish_token();
        let url = format!("{}/api/publish", self.base_url);
        let resp = self
            .http
            .post(url)
            .header(USER_AGENT, &self.user_agent)
            .header(PUBLISH_TOKEN_HEADER, &publish_token)
            .json(&payload)
            .send()
            .await?;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            return Err(LrclibError::HttpStatus { status, body });
        }

        Ok(PublishReceipt {
            publish_token,
            pow_elapsed: solution.elapsed,
        })
    }
}

/// Parses an HTTP `Retry-After` delay-seconds header value into a [`Duration`].
#[must_use]
pub fn parse_retry_after(header_value: &str) -> Option<Duration> {
    let trimmed = header_value.trim();
    let secs: u64 = trimmed.parse().ok()?;
    Some(Duration::from_secs(secs))
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_cmp(s: &str) -> String {
    collapse_whitespace(s).to_lowercase()
}

fn record_matches_track(record: &LrclibRecord, track: &TrackMetadata) -> bool {
    let title_ok = record
        .effective_track_name()
        .is_some_and(|t| normalize_cmp(t) == normalize_cmp(&track.track_name));
    let artist_ok = record
        .artist_name
        .as_deref()
        .is_some_and(|a| normalize_cmp(a) == normalize_cmp(&track.artist_name));

    if !title_ok || !artist_ok {
        return false;
    }

    if let Some(rec_dur_secs) = record.duration
        && track.duration_ms > 0
    {
        let diff = (rec_dur_secs - track.duration_secs_f64()).abs();
        return diff <= 2.0;
    }

    true
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;
    use crate::models::{LyricsSource, SyncMode, SyncedLine, SyncedWord};

    fn good_document() -> LyricsDocument {
        LyricsDocument {
            track: TrackMetadata {
                spotify_uri: "spotify:track:6rqhFgbbKwnb9MLmUQDhG6".to_owned(),
                track_name: "Still Alive".to_owned(),
                artist_name: "Jonathan Coulton".to_owned(),
                album_name: "Portal Soundtrack".to_owned(),
                duration_ms: 176_000,
                is_local: false,
            },
            sync_mode: SyncMode::WordSynced,
            source: LyricsSource::SpotifyUnsynced,
            language: Some("en".to_owned()),
            instrumental: false,
            offset_ms: 0,
            lines: vec![
                SyncedLine {
                    start_ms: 1_000,
                    end_ms: 3_500,
                    text: "This was a triumph.".to_owned(),
                    words: vec![
                        SyncedWord {
                            text: "This ".to_owned(),
                            start_ms: 1_000,
                            end_ms: 1_500,
                            confidence: 0.92,
                        },
                        SyncedWord {
                            text: "was ".to_owned(),
                            start_ms: 1_500,
                            end_ms: 2_000,
                            confidence: 0.90,
                        },
                        SyncedWord {
                            text: "a ".to_owned(),
                            start_ms: 2_000,
                            end_ms: 2_400,
                            confidence: 0.88,
                        },
                        SyncedWord {
                            text: "triumph.".to_owned(),
                            start_ms: 2_400,
                            end_ms: 3_500,
                            confidence: 0.95,
                        },
                    ],
                },
                SyncedLine {
                    start_ms: 4_000,
                    end_ms: 7_500,
                    text: "I'm making a note here.".to_owned(),
                    words: vec![
                        SyncedWord {
                            text: "I'm ".to_owned(),
                            start_ms: 4_000,
                            end_ms: 4_600,
                            confidence: 0.91,
                        },
                        SyncedWord {
                            text: "making ".to_owned(),
                            start_ms: 4_600,
                            end_ms: 5_400,
                            confidence: 0.93,
                        },
                        SyncedWord {
                            text: "a ".to_owned(),
                            start_ms: 5_400,
                            end_ms: 5_800,
                            confidence: 0.89,
                        },
                        SyncedWord {
                            text: "note ".to_owned(),
                            start_ms: 5_800,
                            end_ms: 6_500,
                            confidence: 0.94,
                        },
                        SyncedWord {
                            text: "here.".to_owned(),
                            start_ms: 6_500,
                            end_ms: 7_500,
                            confidence: 0.96,
                        },
                    ],
                },
            ],
            plain: "This was a triumph.\nI'm making a note here.".to_owned(),
            attribution: None,
            source_label: Some("Local AI".to_owned()),
            lrclib_publish_status: crate::models::LrclibPublishStatus::NotApplicable,
        }
    }

    fn good_vocals() -> CtcVocalMetrics {
        CtcVocalMetrics {
            non_blank_ratio: 0.35,
            mean_frame_entropy: 0.95,
        }
    }

    // ---- PoW Tests ----

    #[test]
    fn native_sha256_pow_solves_and_verifies_token() {
        // Difficulty ~1/4096 (leading 12 zero bits -> solves in < 1 ms in pure Rust).
        let prefix = "LyricSyncTestPrefix2026";
        let target = "000FFF0000000000000000000000000000000000000000000000000000000000";

        let solution = solve_pow(prefix, target).unwrap();
        assert!(verify_pow(prefix, solution.nonce, target).unwrap());

        // Cross-check independently via raw Sha256 digest and hex output.
        let recomputed = Sha256::digest(format!("{}{}", prefix, solution.nonce).as_bytes());
        let target_bytes = decode_target_hex(target).unwrap();
        assert!(recomputed.as_slice() < target_bytes.as_slice());
        assert_eq!(solution.hash_hex, encode_hex_lower(&recomputed));
        assert_eq!(
            solution.publish_token(),
            format!("{}:{}", prefix, solution.nonce)
        );
    }

    #[test]
    fn pow_respects_ttl_and_rejects_invalid_targets() {
        let target = "0000000000000000000000000000000000000000000000000000000000000001";
        let err = solve_pow_with_ttl("prefix", target, Duration::ZERO).unwrap_err();
        assert!(matches!(err, LrclibError::ChallengeExpired { .. }));

        let zero_target = "0000000000000000000000000000000000000000000000000000000000000000";
        let err = solve_pow("prefix", zero_target).unwrap_err();
        assert!(matches!(err, LrclibError::UnsolvableTarget));

        let err = decode_target_hex("not-valid-hex").unwrap_err();
        assert!(matches!(err, LrclibError::InvalidTargetHex(_)));
    }

    // ---- 5-Factor Confidence Gate Tests ----

    #[test]
    fn gate_accepts_clean_alignment_passing_all_five_factors() {
        let doc = good_document();
        let decision = should_auto_publish(&ConfidenceGateInput {
            document: &doc,
            audio_duration_ms: 177_500, // exactly +1.5s boundary -> allowed!
            is_asr_derived: false,
            ctc_vocal_metrics: good_vocals(),
        });
        assert!(decision.allowed, "unexpected rejections: {:?}", decision.reasons);
        assert!(decision.mean_ctc_confidence > 0.90);
    }

    #[test]
    fn gate_factor_1_rejects_duration_mismatch_beyond_1_5s() {
        let doc = good_document();
        let decision = should_auto_publish(&ConfidenceGateInput {
            document: &doc,
            audio_duration_ms: 177_501, // 1501 ms > 1500 ms -> rejected!
            is_asr_derived: false,
            ctc_vocal_metrics: good_vocals(),
        });
        assert!(!decision.allowed);
        assert!(decision.reasons.iter().any(|r| matches!(
            r,
            GateRejectionReason::DurationMismatch { delta_ms: 1501, .. }
        )));
    }

    #[test]
    fn gate_factor_2_rejects_asr_source() {
        let doc = good_document();
        let decision = should_auto_publish(&ConfidenceGateInput {
            document: &doc,
            audio_duration_ms: 176_000,
            is_asr_derived: true,
            ctc_vocal_metrics: good_vocals(),
        });
        assert!(!decision.allowed);
        assert!(
            decision
                .reasons
                .contains(&GateRejectionReason::AsrLyricsNotAllowed)
        );
    }

    #[test]
    fn gate_factor_3_rejects_low_confidence_and_structural_anomalies() {
        // 3a. Low mean CTC confidence
        let mut low_conf = good_document();
        for line in &mut low_conf.lines {
            for w in &mut line.words {
                w.confidence = 0.50;
            }
        }
        let d = should_auto_publish(&ConfidenceGateInput {
            document: &low_conf,
            audio_duration_ms: 176_000,
            is_asr_derived: false,
            ctc_vocal_metrics: good_vocals(),
        });
        assert!(!d.allowed);
        assert!(
            d.reasons
                .iter()
                .any(|r| matches!(r, GateRejectionReason::LowMeanConfidence { .. }))
        );

        // 3b. Word > 4000ms
        let mut long_word = good_document();
        long_word.lines[0].words[3].end_ms = 6_401; // 6401 - 2400 = 4001ms > 4000ms
        long_word.lines[0].end_ms = 6_401;
        long_word.lines[1].start_ms = 7_000;
        long_word.lines[1].end_ms = 10_000;
        let d = should_auto_publish(&ConfidenceGateInput {
            document: &long_word,
            audio_duration_ms: 176_000,
            is_asr_derived: false,
            ctc_vocal_metrics: good_vocals(),
        });
        assert!(!d.allowed);
        assert!(d.reasons.iter().any(|r| matches!(
            r,
            GateRejectionReason::Structural(StructuralAnomaly::WordTooLong {
                duration_ms: 4001,
                ..
            })
        )));

        // 3c. Collapsed line (start_ms == end_ms / overlapping start)
        let mut collapsed = good_document();
        collapsed.lines[1].start_ms = 1_000;
        collapsed.lines[1].end_ms = 1_020;
        let d = should_auto_publish(&ConfidenceGateInput {
            document: &collapsed,
            audio_duration_ms: 176_000,
            is_asr_derived: false,
            ctc_vocal_metrics: good_vocals(),
        });
        assert!(!d.allowed);
        assert!(d.reasons.iter().any(|r| matches!(
            r,
            GateRejectionReason::Structural(StructuralAnomaly::CollapsedLine { line_index: 1, .. })
        )));

        // 3d. Impossible syllable rate > 10 syl/s (e.g. 12 syllables packed into 800ms = 15 syl/s)
        let mut fast = good_document();
        fast.lines[0].text = "unbelievable supercalifragilistic melody".to_owned();
        fast.lines[0].start_ms = 1_000;
        fast.lines[0].end_ms = 1_800; // 800ms
        let d = should_auto_publish(&ConfidenceGateInput {
            document: &fast,
            audio_duration_ms: 176_000,
            is_asr_derived: false,
            ctc_vocal_metrics: good_vocals(),
        });
        assert!(!d.allowed);
        assert!(d.reasons.iter().any(|r| matches!(
            r,
            GateRejectionReason::Structural(StructuralAnomaly::ImpossibleSyllableRate { .. })
        )));
    }

    #[test]
    fn gate_factor_4_rejects_unexpanded_repetition_markers_without_false_positives() {
        for bad_line in [
            "Yeah yeah (x2)",
            "La la la x4",
            "Chorus [x 2]",
            "Jump around ×3",
            "Hands up (2x)",
            "Echo (repeat x4)",
        ] {
            let mut doc = good_document();
            doc.plain = bad_line.to_owned();
            let d = should_auto_publish(&ConfidenceGateInput {
                document: &doc,
                audio_duration_ms: 176_000,
                is_asr_derived: false,
                ctc_vocal_metrics: good_vocals(),
            });
            assert!(
                d.reasons
                    .iter()
                    .any(|r| matches!(r, GateRejectionReason::UnexpandedRepetitionMarker { .. })),
                "expected repetition rejection for {bad_line:?}"
            );
        }

        // Valid lyrics that should NOT be flagged as repetition markers:
        assert_eq!(find_unexpanded_repetition_marker("Driving a 4x4 truck"), None);
        assert_eq!(find_unexpanded_repetition_marker("Exit through the x-ray"), None);
    }

    #[test]
    fn gate_factor_5_checks_instrumental_keywords_and_ctc_vocal_metrics() {
        for bad_title in [
            "Still Alive (Instrumental)",
            "Midnight Lo-Fi Beat",
            "Drake Type Beat",
            "Bohemian Rhapsody (Karaoke Version)",
            "Track Name (Minus One)",
        ] {
            let mut doc = good_document();
            doc.track.track_name = bad_title.to_owned();
            let d = should_auto_publish(&ConfidenceGateInput {
                document: &doc,
                audio_duration_ms: 176_000,
                is_asr_derived: false,
                ctc_vocal_metrics: good_vocals(),
            });
            assert!(
                d.reasons
                    .iter()
                    .any(|r| matches!(r, GateRejectionReason::InstrumentalMetadataKeyword { .. })),
                "expected instrumental keyword block for {bad_title:?}"
            );
        }

        // Album-level keyword check
        let mut album_inst = good_document();
        album_inst.track.album_name = "Best Karaoke Hits".to_owned();
        let d = should_auto_publish(&ConfidenceGateInput {
            document: &album_inst,
            audio_duration_ms: 176_000,
            is_asr_derived: false,
            ctc_vocal_metrics: good_vocals(),
        });
        assert!(
            d.reasons
                .iter()
                .any(|r| matches!(r, GateRejectionReason::InstrumentalMetadataKeyword { .. }))
        );

        // Word-boundary check: "Heartbeat" and "The Beatles" must NOT be false-positived!
        assert_eq!(find_instrumental_keyword("Heartbeat"), None);
        assert_eq!(find_instrumental_keyword("The Beatles Anthology"), None);
        assert_eq!(find_instrumental_keyword("Terminus"), None);

        // CTC vocal check fails on low non-blank ratio (silent/instrumental track)
        let doc = good_document();
        let d_blank = should_auto_publish(&ConfidenceGateInput {
            document: &doc,
            audio_duration_ms: 176_000,
            is_asr_derived: false,
            ctc_vocal_metrics: CtcVocalMetrics {
                non_blank_ratio: 0.02,
                mean_frame_entropy: 0.4,
            },
        });
        assert!(
            d_blank
                .reasons
                .iter()
                .any(|r| matches!(r, GateRejectionReason::InsufficientVocalActivity { .. }))
        );

        // CTC vocal check fails on high entropy (noisy/non-vocal audio)
        let d_entropy = should_auto_publish(&ConfidenceGateInput {
            document: &doc,
            audio_duration_ms: 176_000,
            is_asr_derived: false,
            ctc_vocal_metrics: CtcVocalMetrics {
                non_blank_ratio: 0.40,
                mean_frame_entropy: 3.4,
            },
        });
        assert!(
            d_entropy
                .reasons
                .iter()
                .any(|r| matches!(r, GateRejectionReason::InsufficientVocalActivity { .. }))
        );
    }

    // ---- Mock HTTP Integration Tests for Client, Safety Checks, 503 Retry, and Publish ----

    async fn spawn_mock_server<F>(handler: F) -> String
    where
        F: Fn(String) -> String + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);

        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
                    let mut chunk = [0u8; 4096];
                    // Read headers + optional body based on Content-Length.
                    loop {
                        let n = match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(hdr_end) =
                            buf.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let headers = String::from_utf8_lossy(&buf[..hdr_end]);
                            let content_len: usize = headers
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if buf.len() >= hdr_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    let req = String::from_utf8_lossy(&buf).into_owned();
                    let resp = handler(req);
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        format!("http://{addr}")
    }

    fn http_json(status: &str, extra_headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn client_blocks_local_and_existing_synced_tracks_and_publishes_after_503_retry() {
        let challenge_calls = Arc::new(AtomicUsize::new(0));
        let publish_calls = Arc::new(AtomicUsize::new(0));
        let challenge_calls_srv = Arc::clone(&challenge_calls);
        let publish_calls_srv = Arc::clone(&publish_calls);

        let base_url = spawn_mock_server(move |req| {
            let first_line = req.lines().next().unwrap_or("");
            assert!(
                req.to_ascii_lowercase().contains("user-agent: lyricsync/"),
                "expected named User-Agent header in request: {req}"
            );

            if first_line.starts_with("GET /api/get?") {
                if first_line.contains("AlreadySynced") {
                    return http_json(
                        "200 OK",
                        "",
                        r#"{"id":42,"trackName":"AlreadySynced","artistName":"Artist","syncedLyrics":"[00:01.00]hi","hasWordSync":false}"#,
                    );
                }
                if first_line.contains("PlainOnlyTrack") {
                    return http_json(
                        "200 OK",
                        "",
                        r#"{"id":55,"trackName":"PlainOnlyTrack","artistName":"Artist","plainLyrics":"Only plain text","syncedLyrics":null,"hasWordSync":false}"#,
                    );
                }
                return http_json("404 Not Found", "", r#"{"message":"not found"}"#);
            }

            if first_line.starts_with("GET /api/search?") {
                if first_line.contains("HasWordSyncInSearch") {
                    return http_json(
                        "200 OK",
                        "",
                        r#"[{"id":77,"trackName":"HasWordSyncInSearch","artistName":"Artist","duration":176.0,"hasWordSync":true}]"#,
                    );
                }
                return http_json("200 OK", "", "[]");
            }

            if first_line.starts_with("POST /api/request-challenge") {
                let n = challenge_calls_srv.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    return http_json(
                        "503 Service Unavailable",
                        "Retry-After: 0\r\n",
                        r#"{"message":"busy"}"#,
                    );
                }
                return http_json(
                    "200 OK",
                    "",
                    r#"{"prefix":"MockPrefix","target":"0FFF000000000000000000000000000000000000000000000000000000000000"}"#,
                );
            }

            if first_line.starts_with("POST /api/publish") {
                publish_calls_srv.fetch_add(1, Ordering::SeqCst);
                let token_line = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("x-publish-token:"))
                    .expect("missing X-Publish-Token header");
                let token = token_line.split_once(':').unwrap().1.trim();
                let (prefix, nonce_str) = token.split_once(':').unwrap();
                let nonce: u64 = nonce_str.parse().unwrap();
                assert!(
                    verify_pow(
                        prefix,
                        nonce,
                        "0FFF000000000000000000000000000000000000000000000000000000000000"
                    )
                    .unwrap()
                );

                let (_, body) = req.split_once("\r\n\r\n").unwrap();
                let payload: serde_json::Value = serde_json::from_str(body).unwrap();
                assert!(
                    payload["lyricsfile"]
                        .as_str()
                        .unwrap()
                        .starts_with("version: \"1.0\"\n")
                );
                return http_json("201 Created", "", "{}");
            }

            http_json("404 Not Found", "", "{}")
        })
        .await;

        let client = LrclibClient::with_base_url(base_url, DEFAULT_USER_AGENT)
            .unwrap()
            .with_challenge_policy(
                Duration::from_secs(5),
                3,
                Duration::from_millis(10),
                POW_CHALLENGE_TTL,
            );

        // 1. Local track MUST be blocked without publishing.
        let mut local_doc = good_document();
        local_doc.track.spotify_uri = "spotify:local:Artist:Album:Song:176".to_owned();
        let err = client.publish_lyrics(&local_doc).await.unwrap_err();
        assert!(matches!(
            err,
            LrclibError::PublishBlocked(PublishBlockReason::LocalTrack)
        ));

        // 2. Existing syncedLyrics on /api/get MUST block publish.
        let mut synced_get_doc = good_document();
        synced_get_doc.track.track_name = "AlreadySynced".to_owned();
        synced_get_doc.track.artist_name = "Artist".to_owned();
        let err = client.publish_lyrics(&synced_get_doc).await.unwrap_err();
        assert!(matches!(
            err,
            LrclibError::PublishBlocked(PublishBlockReason::AlreadySyncedOnGet { record_id: 42 })
        ));

        // 3. Existing hasWordSync: true on /api/search MUST block publish.
        let mut synced_search_doc = good_document();
        synced_search_doc.track.track_name = "HasWordSyncInSearch".to_owned();
        synced_search_doc.track.artist_name = "Artist".to_owned();
        let err = client.publish_lyrics(&synced_search_doc).await.unwrap_err();
        assert!(matches!(
            err,
            LrclibError::PublishBlocked(PublishBlockReason::AlreadySyncedOnSearch { record_id: 77 })
        ));

        // 3b. Plain-only record on /api/get (syncedLyrics: null, hasWordSync: false) IS allowed!
        let mut plain_only_doc = good_document();
        plain_only_doc.track.track_name = "PlainOnlyTrack".to_owned();
        plain_only_doc.track.artist_name = "Artist".to_owned();
        assert_eq!(
            client.check_safe_to_publish(&plain_only_doc.track).await.unwrap(),
            PublishSafetyStatus::Allowed
        );

        // 4. Clean track retries 503 honoring Retry-After, solves PoW, and publishes lyricsfile!
        let clean_doc = good_document();
        let receipt = client.publish_lyrics(&clean_doc).await.unwrap();
        assert!(receipt.publish_token.starts_with("MockPrefix:"));
        assert_eq!(challenge_calls.load(Ordering::SeqCst), 2);
        assert_eq!(publish_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn provider_lrclib_metadata_formatting_rounds_duration_and_normalizes_whitespace() {
        let track = TrackMetadata {
            spotify_uri: "spotify:track:abc".to_owned(),
            track_name: "  Blinding   Lights  ".to_owned(),
            artist_name: " The   Weeknd ".to_owned(),
            album_name: "   ".to_owned(),
            duration_ms: 200_499,
            is_local: false,
        };
        let q = format_provider_lrclib_metadata(&track);
        assert_eq!(q.track_name, "Blinding Lights");
        assert_eq!(q.artist_name, "The Weeknd");
        assert_eq!(q.album_name, None);
        assert_eq!(q.duration_secs, Some(200));

        let track_up = TrackMetadata {
            duration_ms: 200_500,
            album_name: " After  Hours ".to_owned(),
            ..track
        };
        let q2 = format_provider_lrclib_metadata(&track_up);
        assert_eq!(q2.album_name.as_deref(), Some("After Hours"));
        assert_eq!(q2.duration_secs, Some(201));
    }
}
