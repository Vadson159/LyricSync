//! Multi-provider lyrics fetcher cascade with anti-translation and script-mismatch guards.
//!
//! Priority order:
//! 1. Official Spotify `UNSYNCED` lyrics passed directly from the UI (highest trust, zero web
//!    requests, always [`FetchResult::Exact`]).
//! 2. LRCLIB `plainLyrics` via [`lyricsync_core::LrclibClient`].
//! 3. Non-Cloudflare open APIs (NetEase Cloud Music, QQ Music) + Bandcamp/SoundCloud track
//!    description parsing.

use std::time::Duration;

use lyricsync_core::{
    DEFAULT_USER_AGENT, LrclibClient, LrclibRecord, LyricsSource, TrackMetadata,
};
use reqwest::Client;
use reqwest::header::{REFERER, USER_AGENT};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::romanize::{TokenScript, classify_char_script, detect_primary_script, is_kana};

/// Default NetEase Cloud Music API base URL (non-Cloudflare open JSON API).
pub const DEFAULT_NETEASE_BASE_URL: &str = "https://music.163.com";

/// Default QQ Music API base URL (non-Cloudflare open JSON API).
pub const DEFAULT_QQ_BASE_URL: &str = "https://c.y.qq.com";

/// Default per-request HTTP timeout for fallback open lyrics APIs.
pub const DEFAULT_FETCH_TIMEOUT: Duration = Duration::from_secs(12);

/// Number of non-empty preview lines included in [`FetchResult::NeedsConfirmation`].
pub const CONFIRMATION_PREVIEW_LINE_COUNT: usize = 4;

/// Errors returned when constructing [`LyricsFetcher`].
#[derive(Debug, Error)]
pub enum FetchError {
    #[error("HTTP client build error: {0}")]
    HttpClient(#[from] reqwest::Error),

    #[error("LRCLIB client initialization error: {0}")]
    LrclibInit(#[from] lyricsync_core::LrclibError),
}

/// Outcome of the lyrics fetcher cascade.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FetchResult {
    /// High-confidence exact lyrics safe for automatic forced alignment.
    Exact(String),
    /// Candidate lyrics that require user confirmation before syncing (e.g. fuzzy metadata
    /// match, short/generic track title such as `"Intro"` or `"Alone"`, or heuristic extraction).
    NeedsConfirmation {
        preview_lines: Vec<String>,
        full_text: String,
    },
    /// No valid lyrics candidate passed all metadata, translation, and script guards.
    NotFound,
}

/// Which upstream provider supplied a candidate in [`DetailedFetchResult`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FetchProvider {
    SpotifyUnsynced,
    LrclibGet,
    LrclibSearch,
    NetEase,
    QqMusic,
    TrackDescription,
}

impl FetchProvider {
    /// Maps this provider onto the shared [`LyricsSource`] provenance enum in `crates/core`.
    #[must_use]
    pub const fn lyrics_source(self) -> LyricsSource {
        match self {
            Self::SpotifyUnsynced => LyricsSource::SpotifyUnsynced,
            Self::LrclibGet | Self::LrclibSearch => LyricsSource::LrclibPlain,
            Self::NetEase | Self::QqMusic | Self::TrackDescription => LyricsSource::External,
        }
    }
}

/// Detailed fetch outcome pairing [`FetchResult`] with provider provenance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetailedFetchResult {
    pub result: FetchResult,
    pub provider: Option<FetchProvider>,
}

/// Optional contextual data passed alongside [`TrackMetadata`] into [`LyricsFetcher::fetch`].
#[derive(Debug, Clone, Default)]
pub struct FetchRequest<'a> {
    /// Official Spotify `UNSYNCED` lyrics supplied directly by the Spicetify UI (priority 1).
    pub spotify_unsynced_lyrics: Option<&'a str>,
    /// Optional track description text from Bandcamp or SoundCloud metadata (priority 3 fallback).
    pub track_description: Option<&'a str>,
    /// Optional Bandcamp page HTML when already fetched alongside metadata.
    pub bandcamp_html: Option<&'a str>,
}

/// Specific reason a candidate lyrics entry was rejected by the anti-translation & script guard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateRejection {
    EmptyLyrics,
    TranslationOrRomanized { marker: String },
    ScriptMismatch {
        track_script: TokenScript,
        lyrics_script: TokenScript,
    },
}

/// Configuration for [`LyricsFetcher`].
#[derive(Debug, Clone)]
pub struct LyricsFetcherConfig {
    /// Optional base URL override for NetEase Cloud Music (`None` disables NetEase).
    pub netease_base_url: Option<String>,
    /// Optional base URL override for QQ Music (`None` disables QQ Music).
    pub qq_base_url: Option<String>,
    /// HTTP timeout for fallback open APIs.
    pub timeout: Duration,
    /// `User-Agent` header sent on external API calls.
    pub user_agent: String,
}

impl Default for LyricsFetcherConfig {
    fn default() -> Self {
        Self {
            netease_base_url: Some(DEFAULT_NETEASE_BASE_URL.to_owned()),
            qq_base_url: Some(DEFAULT_QQ_BASE_URL.to_owned()),
            timeout: DEFAULT_FETCH_TIMEOUT,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
        }
    }
}

/// Multi-tier lyrics fetcher executing the strict LyricSync priority cascade.
#[derive(Debug, Clone)]
pub struct LyricsFetcher {
    lrclib: Option<LrclibClient>,
    http: Client,
    config: LyricsFetcherConfig,
}

impl LyricsFetcher {
    /// Creates a [`LyricsFetcher`] with default production endpoints (LRCLIB + NetEase + QQ Music).
    pub fn new() -> Result<Self, FetchError> {
        let lrclib = LrclibClient::new()?;
        Self::with_clients(Some(lrclib), LyricsFetcherConfig::default())
    }

    /// Creates a [`LyricsFetcher`] with custom LRCLIB client and endpoint configuration
    /// (useful for deterministic local mock-server tests or selective provider toggling).
    pub fn with_clients(
        lrclib: Option<LrclibClient>,
        config: LyricsFetcherConfig,
    ) -> Result<Self, FetchError> {
        let http = Client::builder()
            .user_agent(&config.user_agent)
            .timeout(config.timeout)
            .build()?;
        Ok(Self {
            lrclib,
            http,
            config,
        })
    }

    /// Runs the full lyrics fetcher cascade and returns [`FetchResult`].
    pub async fn fetch(&self, track: &TrackMetadata, req: FetchRequest<'_>) -> FetchResult {
        self.fetch_detailed(track, req).await.result
    }

    /// Runs the full lyrics fetcher cascade and returns [`DetailedFetchResult`] with provider info.
    pub async fn fetch_detailed(
        &self,
        track: &TrackMetadata,
        req: FetchRequest<'_>,
    ) -> DetailedFetchResult {
        // --------------------------------------------------------------------
        // Priority 1: Official Spotify UNSYNCED lyrics passed directly from UI
        // (highest trust, ZERO web requests, always `FetchResult::Exact`).
        // --------------------------------------------------------------------
        if let Some(raw) = req.spotify_unsynced_lyrics {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return DetailedFetchResult {
                    result: FetchResult::Exact(trimmed.to_owned()),
                    provider: Some(FetchProvider::SpotifyUnsynced),
                };
            }
        }

        // Keep track of the best `NeedsConfirmation` candidate across tiers in case a later tier
        // yields an `Exact` match.
        let mut fallback_confirmation: Option<(FetchProvider, String)> = None;

        // --------------------------------------------------------------------
        // Priority 2: LRCLIB `plainLyrics` (via `crates/core`)
        // --------------------------------------------------------------------
        if let Some(lrclib) = &self.lrclib {
            if let Ok(Some(record)) = lrclib.get_lyrics(track).await
                && let Some(eval) = evaluate_lrclib_record(track, &record, true)
            {
                match eval {
                    CandidateDecision::Exact(text) => {
                        return DetailedFetchResult {
                            result: FetchResult::Exact(text),
                            provider: Some(FetchProvider::LrclibGet),
                        };
                    }
                    CandidateDecision::NeedsConfirmation(text) => {
                        fallback_confirmation.get_or_insert((FetchProvider::LrclibGet, text));
                    }
                }
            }

            if let Ok(records) = lrclib.search_lyrics(track).await {
                if let Some(eval) = select_best_lrclib_search(track, &records) {
                    match eval {
                        CandidateDecision::Exact(text) => {
                            return DetailedFetchResult {
                                result: FetchResult::Exact(text),
                                provider: Some(FetchProvider::LrclibSearch),
                            };
                        }
                        CandidateDecision::NeedsConfirmation(text) => {
                            fallback_confirmation
                                .get_or_insert((FetchProvider::LrclibSearch, text));
                        }
                    }
                }
            }
        }

        // If LRCLIB already found a `NeedsConfirmation` candidate, we can still return it after
        // checking whether open APIs or explicit Bandcamp descriptions have a strong match.
        // --------------------------------------------------------------------
        // Priority 3a: NetEase Cloud Music (non-Cloudflare open API)
        // --------------------------------------------------------------------
        if let Some(base_url) = self.config.netease_base_url.as_deref()
            && let Some(eval) = self.fetch_from_netease(base_url, track).await
        {
            match eval {
                CandidateDecision::Exact(text) => {
                    return DetailedFetchResult {
                        result: FetchResult::Exact(text),
                        provider: Some(FetchProvider::NetEase),
                    };
                }
                CandidateDecision::NeedsConfirmation(text) => {
                    fallback_confirmation.get_or_insert((FetchProvider::NetEase, text));
                }
            }
        }

        // --------------------------------------------------------------------
        // Priority 3b: QQ Music (non-Cloudflare open API)
        // --------------------------------------------------------------------
        if let Some(base_url) = self.config.qq_base_url.as_deref()
            && let Some(eval) = self.fetch_from_qq(base_url, track).await
        {
            match eval {
                CandidateDecision::Exact(text) => {
                    return DetailedFetchResult {
                        result: FetchResult::Exact(text),
                        provider: Some(FetchProvider::QqMusic),
                    };
                }
                CandidateDecision::NeedsConfirmation(text) => {
                    fallback_confirmation.get_or_insert((FetchProvider::QqMusic, text));
                }
            }
        }

        // --------------------------------------------------------------------
        // Priority 3c: Bandcamp HTML / SoundCloud & Bandcamp track description
        // --------------------------------------------------------------------
        if let Some(html) = req.bandcamp_html
            && let Some(lyrics) = extract_lyrics_from_bandcamp_html(html)
            && check_candidate_guard(track, Some(&track.track_name), Some(&track.artist_name), &lyrics)
                .is_none()
        {
            if is_ambiguous_or_short_title(&track.track_name) {
                fallback_confirmation.get_or_insert((FetchProvider::TrackDescription, lyrics));
            } else {
                return DetailedFetchResult {
                    result: FetchResult::Exact(lyrics),
                    provider: Some(FetchProvider::TrackDescription),
                };
            }
        }

        if let Some(desc) = req.track_description
            && let Some(extracted) = extract_lyrics_from_track_description(desc)
            && check_candidate_guard(
                track,
                Some(&track.track_name),
                Some(&track.artist_name),
                &extracted.text,
            )
            .is_none()
        {
            if extracted.explicit_lyrics_header && !is_ambiguous_or_short_title(&track.track_name) {
                return DetailedFetchResult {
                    result: FetchResult::Exact(extracted.text),
                    provider: Some(FetchProvider::TrackDescription),
                };
            }
            fallback_confirmation.get_or_insert((FetchProvider::TrackDescription, extracted.text));
        }

        if let Some((provider, full_text)) = fallback_confirmation {
            return DetailedFetchResult {
                result: FetchResult::NeedsConfirmation {
                    preview_lines: build_preview_lines(&full_text),
                    full_text,
                },
                provider: Some(provider),
            };
        }

        DetailedFetchResult {
            result: FetchResult::NotFound,
            provider: None,
        }
    }

    async fn fetch_from_netease(
        &self,
        base_url: &str,
        track: &TrackMetadata,
    ) -> Option<CandidateDecision> {
        let base = base_url.trim_end_matches('/');
        let query = format!("{} {}", track.artist_name.trim(), track.track_name.trim());
        let search_url = format!("{base}/api/search/get");

        let resp = self
            .http
            .get(&search_url)
            .header(USER_AGENT, &self.config.user_agent)
            .header(REFERER, "https://music.163.com/")
            .query(&[("type", "1"), ("limit", "5"), ("s", query.as_str())])
            .send()
            .await
            .ok()?;

        if !resp.status().is_success() {
            return None;
        }

        let payload: NetEaseSearchResponse = resp.json().await.ok()?;
        let songs = payload.result?.songs?;

        let mut best_song: Option<(&NetEaseSong, MatchQuality)> = None;
        for song in &songs {
            let artist_joined = song
                .artists
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");

            // Reject obvious translation/romanized titles before spending another request.
            if has_banned_translation_marker(track, Some(&song.name), Some(&artist_joined), "")
                .is_some()
            {
                continue;
            }

            let quality = assess_metadata_match(
                track,
                Some(&song.name),
                Some(&artist_joined),
                song.duration,
            );
            if quality == MatchQuality::Rejected {
                continue;
            }
            if best_song.is_none_or(|(_, best_q)| quality > best_q) {
                best_song = Some((song, quality));
            }
        }

        let (song, quality) = best_song?;
        let artist_joined = song
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        let lyric_url = format!("{base}/api/song/lyric");
        let lyric_resp = self
            .http
            .get(&lyric_url)
            .header(USER_AGENT, &self.config.user_agent)
            .header(REFERER, "https://music.163.com/")
            .query(&[
                ("id", song.id.to_string()),
                ("lv", "1".to_owned()),
                ("tv", "-1".to_owned()),
            ])
            .send()
            .await
            .ok()?;

        if !lyric_resp.status().is_success() {
            return None;
        }

        let lyric_payload: NetEaseLyricResponse = lyric_resp.json().await.ok()?;
        let raw_lrc = lyric_payload.lrc?.lyric?;
        let plain = strip_lrc_to_plain(&raw_lrc);

        finalize_candidate(track, Some(&song.name), Some(&artist_joined), &plain, quality)
    }

    async fn fetch_from_qq(
        &self,
        base_url: &str,
        track: &TrackMetadata,
    ) -> Option<CandidateDecision> {
        let base = base_url.trim_end_matches('/');
        let query = format!("{} {}", track.artist_name.trim(), track.track_name.trim());
        let search_url = format!("{base}/soso/fcgi-bin/client_search_cp");

        let resp = self
            .http
            .get(&search_url)
            .header(USER_AGENT, &self.config.user_agent)
            .header(REFERER, "https://y.qq.com/")
            .query(&[("w", query.as_str()), ("format", "json"), ("n", "5")])
            .send()
            .await
            .ok()?;

        if !resp.status().is_success() {
            return None;
        }

        let payload: QqSearchResponse = resp.json().await.ok()?;
        let songs = payload.data?.song?.list?;

        let mut best_song: Option<(&QqSong, MatchQuality)> = None;
        for song in &songs {
            let artist_joined = song
                .singer
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");

            if has_banned_translation_marker(track, Some(&song.songname), Some(&artist_joined), "")
                .is_some()
            {
                continue;
            }

            let dur_ms = song.interval.map(|secs| secs.saturating_mul(1000));
            let quality = assess_metadata_match(
                track,
                Some(&song.songname),
                Some(&artist_joined),
                dur_ms,
            );
            if quality == MatchQuality::Rejected {
                continue;
            }
            if best_song.is_none_or(|(_, best_q)| quality > best_q) {
                best_song = Some((song, quality));
            }
        }

        let (song, quality) = best_song?;
        let artist_joined = song
            .singer
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");

        let lyric_url = format!("{base}/lyric/fcgi-bin/fcg_query_lyric_new.fcg");
        let lyric_resp = self
            .http
            .get(&lyric_url)
            .header(USER_AGENT, &self.config.user_agent)
            .header(REFERER, "https://y.qq.com/")
            .query(&[
                ("songmid", song.songmid.as_str()),
                ("format", "json"),
                ("nobase64", "1"),
            ])
            .send()
            .await
            .ok()?;

        if !lyric_resp.status().is_success() {
            return None;
        }

        let lyric_payload: QqLyricResponse = lyric_resp.json().await.ok()?;
        let raw = lyric_payload.lyric?;
        let decoded = decode_html_entities(&maybe_decode_base64(&raw));
        let plain = strip_lrc_to_plain(&decoded);

        finalize_candidate(
            track,
            Some(&song.songname),
            Some(&artist_joined),
            &plain,
            quality,
        )
    }
}

// ============================================================================
// Anti-Translation & Script Guard
// ============================================================================

/// Banned translation / romanization substrings (case-insensitive) that disqualify a candidate
/// unless the exact marker already appears in the requested track's own metadata.
const BANNED_TRANSLATION_MARKERS: &[&str] = &[
    "english translation",
    "english translations",
    "translations",
    "translation",
    "translated",
    "romanized",
    "romanization",
    "romanizations",
    "romaji",
    "rōmaji",
    "transliteration",
    "genius english",
    "genius romanizations",
    "eng trans",
    "eng sub",
    "color coded",
];

/// Checks whether a candidate lyrics record must be rejected due to empty lyrics, banned
/// translation/romanization markers (`English Translation`, `Translations`, `Romanized`,
/// `Romaji`, etc.), or an obvious primary script mismatch against the track's script.
#[must_use]
pub fn check_candidate_guard(
    track: &TrackMetadata,
    candidate_title: Option<&str>,
    candidate_artist: Option<&str>,
    candidate_lyrics: &str,
) -> Option<CandidateRejection> {
    let trimmed = candidate_lyrics.trim();
    if trimmed.is_empty() {
        return Some(CandidateRejection::EmptyLyrics);
    }

    if let Some(marker) =
        has_banned_translation_marker(track, candidate_title, candidate_artist, trimmed)
    {
        return Some(CandidateRejection::TranslationOrRomanized { marker });
    }

    if let Some((track_script, lyrics_script)) =
        detect_obvious_script_mismatch(track, candidate_title, trimmed)
    {
        return Some(CandidateRejection::ScriptMismatch {
            track_script,
            lyrics_script,
        });
    }

    None
}

fn has_banned_translation_marker(
    track: &TrackMetadata,
    candidate_title: Option<&str>,
    candidate_artist: Option<&str>,
    candidate_lyrics: &str,
) -> Option<String> {
    let track_meta_lower = format!(
        "{} {} {}",
        track.track_name.to_lowercase(),
        track.artist_name.to_lowercase(),
        track.album_name.to_lowercase()
    );

    // Inspect candidate title, artist, and first two header lines of the lyrics body.
    let lyrics_head: String = candidate_lyrics
        .lines()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();

    let fields = [
        candidate_title.unwrap_or("").to_lowercase(),
        candidate_artist.unwrap_or("").to_lowercase(),
        lyrics_head,
    ];

    for field in &fields {
        if field.is_empty() {
            continue;
        }
        for &marker in BANNED_TRANSLATION_MARKERS {
            if field.contains(marker) && !track_meta_lower.contains(marker) {
                return Some(marker.to_owned());
            }
        }
    }

    None
}

fn detect_obvious_script_mismatch(
    track: &TrackMetadata,
    candidate_title: Option<&str>,
    candidate_lyrics: &str,
) -> Option<(TokenScript, TokenScript)> {
    // Determine expected script primarily from the track title (falling back to artist only when
    // the track title has no letters, e.g. `"1999"` or `"4:44"`).
    let title_script = detect_primary_script(&track.track_name);
    let expected_script = if is_lexical_script(title_script) {
        title_script
    } else {
        let artist_script = detect_primary_script(&track.artist_name);
        if is_lexical_script(artist_script) {
            artist_script
        } else {
            return None;
        }
    };

    let (lyrics_primary, total_alpha, expected_share, latin_share) =
        analyze_lyrics_scripts(candidate_lyrics, expected_script);

    if total_alpha < 8 || !is_lexical_script(lyrics_primary) {
        return None;
    }

    // Case 1: Track title is clearly NON-LATIN (Cyrillic, Japanese, Korean, Chinese, Arabic,
    // Hebrew, Greek, Thai, Lao, Khmer, Myanmar, Indic).
    if expected_script != TokenScript::Latin {
        // Reject when candidate lyrics are overwhelmingly Latin (English translation / Romaji / Romanized)
        // with almost none of the track's script.
        if latin_share >= 0.70 && expected_share < 0.10 {
            return Some((expected_script, TokenScript::Latin));
        }

        // Reject when candidate lyrics are overwhelmingly a different incompatible non-Latin script.
        if lyrics_primary != expected_script
            && !scripts_compatible(expected_script, lyrics_primary)
            && expected_share < 0.10
        {
            return Some((expected_script, lyrics_primary));
        }
    } else {
        // Case 2: Track title is Latin.
        // If candidate title itself switched into an incompatible non-Latin script while track title
        // & artist are both Latin, reject!
        let artist_script = detect_primary_script(&track.artist_name);
        let both_latin = artist_script == TokenScript::Latin || !is_lexical_script(artist_script);

        if both_latin {
            if let Some(cand_t) = candidate_title {
                let cand_title_script = detect_primary_script(cand_t);
                if is_lexical_script(cand_title_script)
                    && cand_title_script != TokenScript::Latin
                    && latin_share < 0.10
                {
                    return Some((TokenScript::Latin, lyrics_primary));
                }
            }

            // If BOTH title & artist are purely Latin, and lyrics are overwhelmingly a non-CJK/non-Hangul
            // foreign script (e.g. Arabic, Cyrillic, Hebrew, Thai, Greek, Indic) with <5% Latin,
            // it is an obvious mismatch/translation.
            if lyrics_primary != TokenScript::Latin
                && !matches!(
                    lyrics_primary,
                    TokenScript::Japanese | TokenScript::Korean | TokenScript::Chinese
                )
                && latin_share < 0.05
            {
                return Some((TokenScript::Latin, lyrics_primary));
            }
        }
    }

    None
}

fn analyze_lyrics_scripts(
    lyrics: &str,
    expected: TokenScript,
) -> (TokenScript, usize, f32, f32) {
    let has_kana = lyrics.chars().any(is_kana);
    let han_is_ja = has_kana || expected == TokenScript::Japanese;

    let mut counts: [(TokenScript, usize); 13] = [
        (TokenScript::Latin, 0),
        (TokenScript::Cyrillic, 0),
        (TokenScript::Greek, 0),
        (TokenScript::Arabic, 0),
        (TokenScript::Hebrew, 0),
        (TokenScript::Indic, 0),
        (TokenScript::Thai, 0),
        (TokenScript::Lao, 0),
        (TokenScript::Khmer, 0),
        (TokenScript::Myanmar, 0),
        (TokenScript::Japanese, 0),
        (TokenScript::Korean, 0),
        (TokenScript::Chinese, 0),
    ];
    let mut total = 0usize;

    for ch in lyrics.chars() {
        if !ch.is_alphabetic() {
            continue;
        }
        let s = classify_char_script(ch, han_is_ja);
        if let Some(entry) = counts.iter_mut().find(|(k, _)| *k == s) {
            entry.1 += 1;
            total += 1;
        }
    }

    if total == 0 {
        return (TokenScript::Punctuation, 0, 0.0, 0.0);
    }

    let (primary, _) = counts
        .iter()
        .copied()
        .max_by_key(|&(_, c)| c)
        .unwrap_or((TokenScript::Other, 0));

    let expected_count: usize = counts
        .iter()
        .filter(|&&(s, _)| s == expected || scripts_compatible(expected, s))
        .map(|&(_, c)| c)
        .sum();
    let latin_count = counts
        .iter()
        .find(|&&(s, _)| s == TokenScript::Latin)
        .map_or(0, |&(_, c)| c);

    (
        primary,
        total,
        expected_count as f32 / total as f32,
        latin_count as f32 / total as f32,
    )
}

fn scripts_compatible(expected: TokenScript, actual: TokenScript) -> bool {
    expected == actual
        || matches!(
            (expected, actual),
            (TokenScript::Japanese, TokenScript::Chinese)
                | (TokenScript::Chinese, TokenScript::Japanese)
        )
}

fn is_lexical_script(s: TokenScript) -> bool {
    !matches!(s, TokenScript::Numeric | TokenScript::Punctuation)
}

// ============================================================================
// Metadata Matching, Short/Ambiguous Title Detection & LRCLIB Selection
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MatchQuality {
    Rejected = 0,
    Fuzzy = 1,
    ExactMetadata = 2,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CandidateDecision {
    Exact(String),
    NeedsConfirmation(String),
}

fn evaluate_lrclib_record(
    track: &TrackMetadata,
    record: &LrclibRecord,
    from_exact_get: bool,
) -> Option<CandidateDecision> {
    if record.instrumental {
        return None;
    }
    let plain = record.plain_lyrics.as_deref()?.trim();
    if plain.is_empty() {
        return None;
    }

    let dur_ms = record.duration.map(|d| (d.max(0.0) * 1000.0).round() as u64);
    let mut quality = assess_metadata_match(
        track,
        record.effective_track_name(),
        record.artist_name.as_deref(),
        dur_ms,
    );

    // `/api/get` matched LRCLIB's exact index even if a mock response omits optional fields.
    if from_exact_get && quality == MatchQuality::Rejected && record.effective_track_name().is_none()
    {
        quality = MatchQuality::ExactMetadata;
    }

    finalize_candidate(
        track,
        record.effective_track_name(),
        record.artist_name.as_deref(),
        plain,
        quality,
    )
}

fn select_best_lrclib_search(
    track: &TrackMetadata,
    records: &[LrclibRecord],
) -> Option<CandidateDecision> {
    let mut best_confirm: Option<String> = None;

    for record in records {
        if let Some(decision) = evaluate_lrclib_record(track, record, false) {
            match decision {
                CandidateDecision::Exact(text) => return Some(CandidateDecision::Exact(text)),
                CandidateDecision::NeedsConfirmation(text) => {
                    best_confirm.get_or_insert(text);
                }
            }
        }
    }

    best_confirm.map(CandidateDecision::NeedsConfirmation)
}

fn finalize_candidate(
    track: &TrackMetadata,
    candidate_title: Option<&str>,
    candidate_artist: Option<&str>,
    plain_lyrics: &str,
    quality: MatchQuality,
) -> Option<CandidateDecision> {
    if quality == MatchQuality::Rejected {
        return None;
    }

    if check_candidate_guard(track, candidate_title, candidate_artist, plain_lyrics).is_some() {
        return None;
    }

    let trimmed = plain_lyrics.trim().to_owned();
    if trimmed.is_empty() {
        return None;
    }

    // Downgrade to `NeedsConfirmation` when:
    // 1. Metadata match is fuzzy, OR
    // 2. Title is short / generic (e.g. `"Intro"`, `"Alone"`), OR
    // 3. Track title & artist are Latin while candidate lyrics are CJK/Hangul (e.g. English-titled J/K-pop).
    let needs_confirm = quality == MatchQuality::Fuzzy
        || is_ambiguous_or_short_title(&track.track_name)
        || is_latin_track_with_cjk_lyrics(track, &trimmed);

    if needs_confirm {
        Some(CandidateDecision::NeedsConfirmation(trimmed))
    } else {
        Some(CandidateDecision::Exact(trimmed))
    }
}

fn is_latin_track_with_cjk_lyrics(track: &TrackMetadata, lyrics: &str) -> bool {
    let title_s = detect_primary_script(&track.track_name);
    let artist_s = detect_primary_script(&track.artist_name);
    if title_s != TokenScript::Latin || (is_lexical_script(artist_s) && artist_s != TokenScript::Latin)
    {
        return false;
    }
    let lyrics_s = detect_primary_script(lyrics);
    matches!(
        lyrics_s,
        TokenScript::Japanese | TokenScript::Korean | TokenScript::Chinese
    )
}

fn assess_metadata_match(
    track: &TrackMetadata,
    candidate_title: Option<&str>,
    candidate_artist: Option<&str>,
    candidate_duration_ms: Option<u64>,
) -> MatchQuality {
    let track_title_norm = normalize_meta(&track.track_name);
    let track_title_core = strip_edition_suffix(&track_title_norm);
    let track_artist_norm = normalize_meta(&track.artist_name);

    let cand_title_norm = candidate_title.map(normalize_meta).unwrap_or_default();
    let cand_title_core = strip_edition_suffix(&cand_title_norm);
    let cand_artist_norm = candidate_artist.map(normalize_meta).unwrap_or_default();

    let title_exact = !cand_title_norm.is_empty()
        && (cand_title_norm == track_title_norm || cand_title_core == track_title_core);
    let title_fuzzy = !cand_title_core.is_empty()
        && !track_title_core.is_empty()
        && (cand_title_core.contains(&track_title_core)
            || track_title_core.contains(&cand_title_core)
            || token_overlap_ratio(&track_title_core, &cand_title_core) >= 0.6);

    if !title_exact && !title_fuzzy {
        return MatchQuality::Rejected;
    }

    let artist_exact = !cand_artist_norm.is_empty()
        && (cand_artist_norm == track_artist_norm
            || primary_artist(&cand_artist_norm) == primary_artist(&track_artist_norm));
    let artist_fuzzy = !cand_artist_norm.is_empty()
        && !track_artist_norm.is_empty()
        && (cand_artist_norm.contains(primary_artist(&track_artist_norm))
            || track_artist_norm.contains(primary_artist(&cand_artist_norm)));

    if !artist_exact && !artist_fuzzy {
        return MatchQuality::Rejected;
    }

    // Duration check (when both sides report duration > 0).
    let (dur_exact, dur_acceptable) = match candidate_duration_ms {
        Some(cand_ms) if cand_ms > 0 && track.duration_ms > 0 => {
            let delta = cand_ms.abs_diff(track.duration_ms);
            (delta <= 2_500, delta <= 15_000)
        }
        _ => (false, true),
    };

    if !dur_acceptable {
        return MatchQuality::Rejected;
    }

    if title_exact && artist_exact && (dur_exact || track.duration_ms == 0) {
        MatchQuality::ExactMetadata
    } else {
        MatchQuality::Fuzzy
    }
}

/// Returns `true` for generic or very short track titles (`"Intro"`, `"Alone"`, `"Outro"`,
/// `"Stay"`, `"Home"`, etc.) that easily collide across albums/artists and should trigger
/// [`FetchResult::NeedsConfirmation`] when fetched from external APIs.
#[must_use]
pub fn is_ambiguous_or_short_title(title: &str) -> bool {
    let norm = normalize_meta(title);
    let core = strip_edition_suffix(&norm);
    if core.is_empty() {
        return true;
    }

    const GENERIC_TITLES: &[&str] = &[
        "intro",
        "outro",
        "interlude",
        "skit",
        "alone",
        "home",
        "stay",
        "love",
        "time",
        "run",
        "untitled",
        "prelude",
        "prologue",
        "epilogue",
        "finale",
        "dream",
        "dreams",
        "hello",
        "sorry",
        "again",
        "alive",
        "ghost",
        "angel",
        "smile",
        "tears",
        "water",
        "light",
        "night",
        "bonus",
        "bonus track",
        "track 1",
    ];
    if GENERIC_TITLES.contains(&core.as_str()) {
        return true;
    }

    // Very short single-word Latin titles (<= 5 chars, e.g. "Intro", "Alone", "Stay") collide often.
    let is_single_word = !core.contains(' ');
    let script = detect_primary_script(&core);
    is_single_word && script == TokenScript::Latin && core.chars().count() <= 5
}

/// Builds the preview snippet (`preview_lines`) shown in the UI confirmation prompt.
#[must_use]
pub fn build_preview_lines(full_text: &str) -> Vec<String> {
    full_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(CONFIRMATION_PREVIEW_LINE_COUNT)
        .map(ToOwned::to_owned)
        .collect()
}

// ============================================================================
// Bandcamp & SoundCloud Track Description / HTML Lyrics Extraction
// ============================================================================

/// Result of extracting lyrics from a Bandcamp or SoundCloud track description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedDescriptionLyrics {
    pub text: String,
    /// `true` when an explicit `Lyrics:` / `Words:` / `Текст:` / `歌詞:` header marked the block.
    pub explicit_lyrics_header: bool,
}

/// Extracts lyrics from a Bandcamp or SoundCloud track description while stripping social links,
/// release credits, hashtags, and promotional footers.
#[must_use]
pub fn extract_lyrics_from_track_description(
    description: &str,
) -> Option<ExtractedDescriptionLyrics> {
    let normalized = description.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.lines().collect();

    // 1. Look for an explicit lyrics section header (`Lyrics:`, `LYRICS`, `--- Lyrics ---`, `Words:`, `Текст:`, `歌詞:`, `가사:`, `歌词:`).
    for (idx, &raw_line) in lines.iter().enumerate() {
        if let Some(inline_rest) = match_description_lyrics_header(raw_line) {
            let mut body = Vec::new();
            if !inline_rest.is_empty() {
                body.push(inline_rest.to_owned());
            }
            for &next_line in &lines[idx + 1..] {
                let trimmed = next_line.trim();
                if is_description_footer_or_stop_line(trimmed) {
                    break;
                }
                if trimmed.is_empty() {
                    if !body.is_empty() && body.last().is_some_and(|l| !l.is_empty()) {
                        body.push(String::new());
                    }
                    continue;
                }
                body.push(trimmed.to_owned());
            }
            while body.last().is_some_and(String::is_empty) {
                body.pop();
            }
            let non_empty = body.iter().filter(|l| !l.is_empty()).count();
            if non_empty >= 2 {
                return Some(ExtractedDescriptionLyrics {
                    text: body.join("\n"),
                    explicit_lyrics_header: true,
                });
            }
        }
    }

    // 2. Fallback heuristic: unlabeled description that looks cleanly like multi-line lyrics
    //    (>= 4 non-empty lines, zero promo/credit headers, low URL density).
    let mut clean_lines = Vec::new();
    let mut url_or_promo_lines = 0usize;
    for &raw_line in &lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if is_description_footer_or_stop_line(trimmed) {
            url_or_promo_lines += 1;
            continue;
        }
        clean_lines.push(trimmed.to_owned());
    }

    if clean_lines.len() >= 4 && url_or_promo_lines == 0 {
        return Some(ExtractedDescriptionLyrics {
            text: clean_lines.join("\n"),
            explicit_lyrics_header: false,
        });
    }

    None
}

/// Extracts lyrics from a Bandcamp track page HTML `<div class="tralbumData lyricsText">...</div>`.
#[must_use]
pub fn extract_lyrics_from_bandcamp_html(html: &str) -> Option<String> {
    let marker = "lyricsText";
    let marker_idx = html.find(marker)?;
    let after_marker = &html[marker_idx..];
    let open_end = after_marker.find('>')?;
    let content_start = &after_marker[open_end + 1..];
    let close_idx = content_start.find("</div>")?;
    let inner = &content_start[..close_idx];

    // Replace `<br>`, `<br/>`, `<br />` with newlines and strip any remaining HTML tags.
    let with_newlines = inner
        .replace("<br />", "\n")
        .replace("<br/>", "\n")
        .replace("<br>", "\n")
        .replace("<BR>", "\n");
    let stripped = strip_html_tags(&with_newlines);
    let decoded = decode_html_entities(&stripped);

    let lines: Vec<&str> = decoded
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 2 {
        return None;
    }
    Some(lines.join("\n"))
}

fn match_description_lyrics_header(line: &str) -> Option<&str> {
    let trimmed = line.trim().trim_matches(|c| matches!(c, '-' | '=' | '*' | '_' | '~' | ' '));
    let lower = trimmed.to_lowercase();
    for header in [
        "lyrics",
        "lyric",
        "words",
        "text",
        "текст песни",
        "текст",
        "歌詞",
        "가사",
        "歌词",
    ] {
        if lower == header {
            return Some("");
        }
        if let Some(rest) = lower.strip_prefix(header)
            && (rest.starts_with(':') || rest.starts_with('：'))
        {
            let byte_off = header.len();
            let orig_rest = trimmed.get(byte_off..)?.trim_start_matches([':', '：']).trim();
            return Some(orig_rest);
        }
    }
    None
}

fn is_description_footer_or_stop_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    if lower.contains("http://")
        || lower.contains("https://")
        || lower.contains("www.")
        || lower.starts_with('©')
        || lower.starts_with('℗')
        || trimmed.starts_with('#')
    {
        return true;
    }

    const STOP_PREFIXES: &[&str] = &[
        "credits",
        "released ",
        "produced by",
        "mixed by",
        "mastered by",
        "written by",
        "recorded at",
        "follow ",
        "stream",
        "download",
        "buy ",
        "spotify:",
        "instagram:",
        "twitter:",
        "youtube:",
        "soundcloud:",
        "bandcamp:",
        "all rights reserved",
        "license:",
    ];
    STOP_PREFIXES.iter().any(|p| lower.starts_with(p))
}

fn strip_html_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

// ============================================================================
// LRC Stripping, Base64/HTML Entity Decoding & Wire Models
// ============================================================================

/// Strips standard LRC `[mm:ss.xx]` timestamps, ID tags (`[ti:]`, `[ar:]`, etc.), and
/// NetEase/QQ credit lines from synced LRC responses to recover clean plain lyrics.
#[must_use]
pub fn strip_lrc_to_plain(lrc: &str) -> String {
    let mut lines = Vec::new();
    for raw in lrc.replace("\r\n", "\n").replace('\r', "\n").lines() {
        let mut s = raw.trim();
        // Skip metadata header tags like `[ti:...]`, `[ar:...]`, `[al:...]`, `[by:...]`, `[offset:...]`.
        if is_lrc_metadata_tag(s) {
            continue;
        }
        // Strip leading `[mm:ss.xx]` / `[mm:ss.xxx]` timestamps (possibly repeated per line).
        while let Some(rest) = strip_leading_lrc_timestamp(s) {
            s = rest.trim_start();
        }
        // Skip NetEase/QQ composer credit lines (`作词 : ...`, `作曲 : ...`, `编曲 : ...`).
        if is_cjk_credit_line(s) || s.is_empty() {
            continue;
        }
        lines.push(s.to_owned());
    }
    lines.join("\n")
}

fn is_lrc_metadata_tag(s: &str) -> bool {
    if let Some(inner) = s.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        let lower = inner.to_lowercase();
        for prefix in ["ti:", "ar:", "al:", "au:", "by:", "offset:", "re:", "ve:", "length:"] {
            if lower.starts_with(prefix) {
                return true;
            }
        }
    }
    false
}

fn strip_leading_lrc_timestamp(s: &str) -> Option<&str> {
    let rest = s.strip_prefix('[')?;
    let close = rest.find(']')?;
    let inside = &rest[..close];
    let (mins, secs) = inside.split_once(':')?;
    if !mins.is_empty()
        && mins.chars().all(|c| c.is_ascii_digit())
        && !secs.is_empty()
        && secs
            .chars()
            .all(|c| c.is_ascii_digit() || c == '.' || c == ':')
    {
        Some(&rest[close + 1..])
    } else {
        None
    }
}

fn is_cjk_credit_line(s: &str) -> bool {
    let trimmed = s.trim();
    const PREFIXES: &[&str] = &[
        "作词", "作曲", "编曲", "制作人", "混音", "母带", "录音", "出品", "监制",
        "作詞", "編曲", "製作人",
    ];
    PREFIXES.iter().any(|p| {
        trimmed.strip_prefix(p).is_some_and(|rest| {
            let r = rest.trim_start();
            r.starts_with(':') || r.starts_with('：')
        })
    })
}

fn decode_html_entities(s: &str) -> String {
    s.replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&nbsp;", " ")
}

fn maybe_decode_base64(input: &str) -> String {
    let trimmed = input.trim();
    if trimmed.contains('[') || trimmed.contains('\n') || trimmed.len() < 16 {
        return trimmed.to_owned();
    }
    if !trimmed
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return trimmed.to_owned();
    }
    decode_base64_utf8(trimmed).unwrap_or_else(|| trimmed.to_owned())
}

fn decode_base64_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    if bytes.len() % 4 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks_exact(4) {
        let v0 = b64_val(chunk[0])?;
        let v1 = b64_val(chunk[1])?;
        out.push((v0 << 2) | (v1 >> 4));
        if chunk[2] != b'=' {
            let v2 = b64_val(chunk[2])?;
            out.push((v1 << 4) | (v2 >> 2));
            if chunk[3] != b'=' {
                let v3 = b64_val(chunk[3])?;
                out.push((v2 << 6) | v3);
            }
        }
    }
    String::from_utf8(out).ok()
}

fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn normalize_meta(s: &str) -> String {
    s.to_lowercase()
        .replace(['’', '‘', 'ʼ'], "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_edition_suffix(s: &str) -> String {
    let mut cur = s.trim().to_owned();
    // Strip trailing ` - remastered ...`, ` - single version`, ` (remastered ...)`, ` (feat. ...)`
    for sep in [" - ", " (", " ["] {
        if let Some(idx) = cur.find(sep) {
            let tail = &cur[idx + sep.len()..];
            let is_edition = [
                "remaster",
                "single",
                "album",
                "radio",
                "edit",
                "version",
                "feat.",
                "ft.",
                "live",
                "deluxe",
                "explicit",
                "clean",
            ]
            .iter()
            .any(|kw| tail.contains(kw));
            if is_edition {
                cur.truncate(idx);
            }
        }
    }
    cur.trim().to_owned()
}

fn primary_artist(norm_artist: &str) -> &str {
    norm_artist
        .split([',', '&', ';'])
        .next()
        .map(str::trim)
        .unwrap_or(norm_artist)
}

fn token_overlap_ratio(a: &str, b: &str) -> f32 {
    let a_words: Vec<&str> = a
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let b_words: Vec<&str> = b
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if a_words.is_empty() || b_words.is_empty() {
        return 0.0;
    }
    let matches = a_words.iter().filter(|w| b_words.contains(w)).count();
    let denom = a_words.len().max(b_words.len());
    matches as f32 / denom as f32
}

// ============================================================================
// NetEase & QQ Music JSON Deserialization Models
// ============================================================================

#[derive(Debug, Deserialize)]
struct NetEaseSearchResponse {
    result: Option<NetEaseSearchResult>,
}

#[derive(Debug, Deserialize)]
struct NetEaseSearchResult {
    songs: Option<Vec<NetEaseSong>>,
}

#[derive(Debug, Deserialize)]
struct NetEaseSong {
    id: u64,
    name: String,
    #[serde(default)]
    artists: Vec<NetEaseArtist>,
    duration: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct NetEaseArtist {
    name: String,
}

#[derive(Debug, Deserialize)]
struct NetEaseLyricResponse {
    lrc: Option<NetEaseLrcBlock>,
}

#[derive(Debug, Deserialize)]
struct NetEaseLrcBlock {
    lyric: Option<String>,
}

#[derive(Debug, Deserialize)]
struct QqSearchResponse {
    data: Option<QqSearchData>,
}

#[derive(Debug, Deserialize)]
struct QqSearchData {
    song: Option<QqSongList>,
}

#[derive(Debug, Deserialize)]
struct QqSongList {
    list: Option<Vec<QqSong>>,
}

#[derive(Debug, Deserialize)]
struct QqSong {
    songmid: String,
    songname: String,
    #[serde(default)]
    singer: Vec<QqSinger>,
    interval: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct QqSinger {
    name: String,
}

#[derive(Debug, Deserialize)]
struct QqLyricResponse {
    lyric: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sample_track(title: &str, artist: &str, duration_ms: u64) -> TrackMetadata {
        TrackMetadata {
            spotify_uri: "spotify:track:test123".to_owned(),
            track_name: title.to_owned(),
            artist_name: artist.to_owned(),
            album_name: "Album".to_owned(),
            duration_ms,
            is_local: false,
        }
    }

    async fn spawn_mock_http<F>(handler: F) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let handler = Arc::new(handler);

        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let hits_inner = Arc::clone(&hits_clone);
                let handler_inner = Arc::clone(&handler);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    hits_inner.fetch_add(1, Ordering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let (status, body) = handler_inner(path);
                    let reason = match status {
                        200 => "OK",
                        404 => "Not Found",
                        _ => "Error",
                    };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (format!("http://{addr}"), hits, task)
    }

    #[tokio::test]
    async fn priority_1_spotify_unsynced_returns_exact_with_zero_web_requests() {
        let (base_url, hits, server) = spawn_mock_http(|_| (200, "{}".to_owned())).await;
        let lrclib = LrclibClient::with_base_url(&base_url, DEFAULT_USER_AGENT).unwrap();
        let fetcher = LyricsFetcher::with_clients(
            Some(lrclib),
            LyricsFetcherConfig {
                netease_base_url: Some(base_url.clone()),
                qq_base_url: Some(base_url),
                ..LyricsFetcherConfig::default()
            },
        )
        .unwrap();

        // Even for a short title like `"Intro"`, official Spotify UNSYNCED is ALWAYS `Exact` with 0 requests!
        let track = sample_track("Intro", "The xx", 127_000);
        let detailed = fetcher
            .fetch_detailed(
                &track,
                FetchRequest {
                    spotify_unsynced_lyrics: Some("Line one\nLine two"),
                    ..FetchRequest::default()
                },
            )
            .await;

        assert_eq!(
            detailed.result,
            FetchResult::Exact("Line one\nLine two".to_owned())
        );
        assert_eq!(detailed.provider, Some(FetchProvider::SpotifyUnsynced));
        assert_eq!(hits.load(Ordering::SeqCst), 0);
        server.abort();
    }

    #[tokio::test]
    async fn priority_2_lrclib_plain_exact_and_short_title_confirmation() {
        let (base_url, _, server) = spawn_mock_http(|path| {
            if path.starts_with("/api/get") && path.contains("Still") {
                (
                    200,
                    serde_json::json!({
                        "id": 10,
                        "trackName": "Still Alive",
                        "artistName": "Jonathan Coulton",
                        "duration": 176.0,
                        "instrumental": false,
                        "plainLyrics": "This was a triumph.\nI'm making a note here: HUGE SUCCESS."
                    })
                    .to_string(),
                )
            } else if path.starts_with("/api/get") && path.contains("Alone") {
                (
                    200,
                    serde_json::json!({
                        "id": 11,
                        "trackName": "Alone",
                        "artistName": "Marshmello",
                        "duration": 273.0,
                        "instrumental": false,
                        "plainLyrics": "I'm so alone\nNothing feels like home\nI'm so alone\nTrying to find my way back home\nExtra line"
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".to_owned())
            }
        })
        .await;

        let lrclib = LrclibClient::with_base_url(&base_url, DEFAULT_USER_AGENT).unwrap();
        let fetcher = LyricsFetcher::with_clients(
            Some(lrclib),
            LyricsFetcherConfig {
                netease_base_url: None,
                qq_base_url: None,
                ..LyricsFetcherConfig::default()
            },
        )
        .unwrap();

        let exact_track = sample_track("Still Alive", "Jonathan Coulton", 176_400);
        assert_eq!(
            fetcher.fetch(&exact_track, FetchRequest::default()).await,
            FetchResult::Exact(
                "This was a triumph.\nI'm making a note here: HUGE SUCCESS.".to_owned()
            )
        );

        let short_track = sample_track("Alone", "Marshmello", 273_000);
        match fetcher.fetch(&short_track, FetchRequest::default()).await {
            FetchResult::NeedsConfirmation {
                preview_lines,
                full_text,
            } => {
                assert_eq!(preview_lines.len(), 4);
                assert_eq!(preview_lines[0], "I'm so alone");
                assert!(full_text.contains("Extra line"));
            }
            other => panic!("expected NeedsConfirmation for short title 'Alone', got {other:?}"),
        }

        server.abort();
    }

    #[test]
    fn anti_translation_and_script_guard_rejects_translations_romaji_and_mismatches() {
        let jp_track = sample_track("夜に駆ける", "YOASOBI", 261_000);

        // Reject explicit `English Translation`, `Translations`, `Romanized`, `Romaji`.
        for (bad_title, bad_artist) in [
            ("Yoru ni Kakeru (English Translation)", "YOASOBI"),
            ("夜に駆ける", "Genius English Translations"),
            ("夜に駆ける (Romanized)", "YOASOBI"),
            ("夜に駆ける [Romaji]", "YOASOBI"),
        ] {
            let rej = check_candidate_guard(
                &jp_track,
                Some(bad_title),
                Some(bad_artist),
                "沈むように溶けてゆくように",
            );
            assert!(
                matches!(rej, Some(CandidateRejection::TranslationOrRomanized { .. })),
                "expected TranslationOrRomanized for ({bad_title:?}, {bad_artist:?}), got {rej:?}"
            );
        }

        // Reject script mismatch: Japanese track receiving all-Latin romaji/English lyrics!
        let script_rej = check_candidate_guard(
            &jp_track,
            Some("夜に駆ける"),
            Some("YOASOBI"),
            "Shizumu you ni tokete yuku you ni\nFutaridake no sora ga hirogaru yoru ni",
        );
        assert!(matches!(
            script_rej,
            Some(CandidateRejection::ScriptMismatch {
                track_script: TokenScript::Japanese,
                lyrics_script: TokenScript::Latin,
            })
        ));

        // Accept genuine Japanese lyrics (even with occasional English words!).
        assert_eq!(
            check_candidate_guard(
                &jp_track,
                Some("夜に駆ける"),
                Some("YOASOBI"),
                "沈むように溶けてゆくように\n二人だけの空が広がる夜に\nさよなら baby"
            ),
            None
        );

        // Russian track rejects English translation lyrics.
        let ru_track = sample_track("Группа крови", "Кино", 285_000);
        assert!(matches!(
            check_candidate_guard(
                &ru_track,
                Some("Группа крови"),
                Some("Кино"),
                "Warm place, but the streets are waiting for the prints of our feet"
            ),
            Some(CandidateRejection::ScriptMismatch {
                track_script: TokenScript::Cyrillic,
                lyrics_script: TokenScript::Latin,
            })
        ));
    }

    #[tokio::test]
    async fn priority_3_cascade_falls_back_to_netease_qq_and_bandcamp_description() {
        // 1. LRCLIB rejects a Romanized candidate -> cascades to NetEase -> returns Exact!
        let (lrclib_url, _, lrclib_srv) = spawn_mock_http(|path| {
            if path.starts_with("/api/get") {
                (
                    200,
                    serde_json::json!({
                        "id": 99,
                        "trackName": "青花瓷 (Romanized)",
                        "artistName": "周杰伦",
                        "duration": 239.0,
                        "instrumental": false,
                        "plainLyrics": "su pei gou le chu qing hua bi feng nong zhuan dan"
                    })
                    .to_string(),
                )
            } else {
                (200, "[]".to_owned())
            }
        })
        .await;

        let (netease_url, _, netease_srv) = spawn_mock_http(|path| {
            if path.starts_with("/api/search/get") {
                (
                    200,
                    serde_json::json!({
                        "result": {
                            "songs": [{
                                "id": 186016,
                                "name": "青花瓷",
                                "artists": [{"name": "周杰伦"}],
                                "duration": 239000
                            }]
                        }
                    })
                    .to_string(),
                )
            } else if path.starts_with("/api/song/lyric") {
                (
                    200,
                    serde_json::json!({
                        "lrc": {
                            "lyric": "[00:00.00]作词 : 方文山\n[00:01.00]作曲 : 周杰伦\n[00:21.50]素胚勾勒出青花笔锋浓转淡\n[00:26.10]瓶身描绘的牡丹一如你初妆"
                        }
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".to_owned())
            }
        })
        .await;

        let lrclib = LrclibClient::with_base_url(&lrclib_url, DEFAULT_USER_AGENT).unwrap();
        let fetcher = LyricsFetcher::with_clients(
            Some(lrclib),
            LyricsFetcherConfig {
                netease_base_url: Some(netease_url),
                qq_base_url: None,
                ..LyricsFetcherConfig::default()
            },
        )
        .unwrap();

        let zh_track = sample_track("青花瓷", "周杰伦", 239_000);
        let res = fetcher.fetch_detailed(&zh_track, FetchRequest::default()).await;
        assert_eq!(res.provider, Some(FetchProvider::NetEase));
        assert_eq!(
            res.result,
            FetchResult::Exact("素胚勾勒出青花笔锋浓转淡\n瓶身描绘的牡丹一如你初妆".to_owned())
        );

        lrclib_srv.abort();
        netease_srv.abort();

        // 2. QQ Music fallback (decoding HTML entities & stripping LRC timestamps).
        let (qq_url, _, qq_srv) = spawn_mock_http(|path| {
            if path.contains("client_search_cp") {
                (
                    200,
                    serde_json::json!({
                        "data": {
                            "song": {
                                "list": [{
                                    "songmid": "001abc",
                                    "songname": "Bohemian Rhapsody",
                                    "singer": [{"name": "Queen"}],
                                    "interval": 354
                                }]
                            }
                        }
                    })
                    .to_string(),
                )
            } else if path.contains("fcg_query_lyric_new") {
                (
                    200,
                    serde_json::json!({
                        "lyric": "[ti:Bohemian Rhapsody]\n[00:01.00]Is this the real life?\n[00:04.50]It&apos;s just fantasy"
                    })
                    .to_string(),
                )
            } else {
                (404, "{}".to_owned())
            }
        })
        .await;

        let qq_fetcher = LyricsFetcher::with_clients(
            None,
            LyricsFetcherConfig {
                netease_base_url: None,
                qq_base_url: Some(qq_url),
                ..LyricsFetcherConfig::default()
            },
        )
        .unwrap();
        let queen_track = sample_track("Bohemian Rhapsody", "Queen", 354_000);
        let qq_res = qq_fetcher
            .fetch_detailed(&queen_track, FetchRequest::default())
            .await;
        assert_eq!(qq_res.provider, Some(FetchProvider::QqMusic));
        assert_eq!(
            qq_res.result,
            FetchResult::Exact("Is this the real life?\nIt's just fantasy".to_owned())
        );
        qq_srv.abort();

        // 3. Bandcamp / SoundCloud description fallback + NotFound when nothing matches.
        let offline_fetcher = LyricsFetcher::with_clients(
            None,
            LyricsFetcherConfig {
                netease_base_url: None,
                qq_base_url: None,
                ..LyricsFetcherConfig::default()
            },
        )
        .unwrap();

        let desc = "\
New single out now!
Stream: https://soundcloud.com/example

Lyrics:
Walking through the neon rain
Calling out your name again

Produced by Indie Studio
Instagram: @indieartist
#indie #synthwave";

        let indie_track = sample_track("Neon Rain", "Indie Artist", 210_000);
        let desc_res = offline_fetcher
            .fetch_detailed(
                &indie_track,
                FetchRequest {
                    track_description: Some(desc),
                    ..FetchRequest::default()
                },
            )
            .await;
        assert_eq!(desc_res.provider, Some(FetchProvider::TrackDescription));
        assert_eq!(
            desc_res.result,
            FetchResult::Exact("Walking through the neon rain\nCalling out your name again".to_owned())
        );

        // Bandcamp HTML extraction.
        let bc_html = r#"<div class="tralbumData lyricsText">Under the silver moon<br/>We dance until the dawn</div>"#;
        assert_eq!(
            extract_lyrics_from_bandcamp_html(bc_html).as_deref(),
            Some("Under the silver moon\nWe dance until the dawn")
        );

        // NotFound when no source supplies lyrics.
        assert_eq!(
            offline_fetcher.fetch(&indie_track, FetchRequest::default()).await,
            FetchResult::NotFound
        );
    }

    #[tokio::test]
    async fn fuzzy_lrclib_search_and_intro_title_require_confirmation_and_qq_decodes_base64() {
        let (base_url, _, server) = spawn_mock_http(|path| {
            if path.starts_with("/api/get") {
                (404, "{}".to_owned())
            } else if path.starts_with("/api/search") {
                (
                    200,
                    serde_json::json!([
                        {
                            "id": 201,
                            "trackName": "Intro (Remastered 2020)",
                            "artistName": "The xx",
                            "duration": 132.0,
                            "instrumental": false,
                            "plainLyrics": "First line of intro\nSecond line of intro\nThird line"
                        }
                    ])
                    .to_string(),
                )
            } else {
                (404, "{}".to_owned())
            }
        })
        .await;

        let lrclib = LrclibClient::with_base_url(&base_url, DEFAULT_USER_AGENT).unwrap();
        let fetcher = LyricsFetcher::with_clients(
            Some(lrclib),
            LyricsFetcherConfig {
                netease_base_url: None,
                qq_base_url: None,
                ..LyricsFetcherConfig::default()
            },
        )
        .unwrap();

        let intro_track = sample_track("Intro", "The xx", 127_000);
        match fetcher.fetch(&intro_track, FetchRequest::default()).await {
            FetchResult::NeedsConfirmation {
                preview_lines,
                full_text,
            } => {
                assert_eq!(preview_lines, vec!["First line of intro", "Second line of intro", "Third line"]);
                assert!(full_text.starts_with("First line"));
            }
            other => panic!("expected NeedsConfirmation for fuzzy/short Intro, got {other:?}"),
        }
        server.abort();

        // Base64-encoded QQ Music lyric payload: `[00:01.00]Hello world\n[00:05.00]Goodbye`
        let b64 = "WzAwOjAxLjAwXUhlbGxvIHdvcmxkClswMDowNS4wMF1Hb29kYnll";
        let decoded = maybe_decode_base64(b64);
        assert_eq!(strip_lrc_to_plain(&decoded), "Hello world\nGoodbye");
    }
}
