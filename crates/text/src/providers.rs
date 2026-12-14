//! Concurrent multi-provider lyrics cascade (`WordSynced > LineSynced > Static`) executed in Rust
//! inside `crates/text` so Spotify's CSP never blocks external APIs.
//!
//! Supported online providers:
//! 1. `lrc.red` (ISRC direct `/s/{isrc}.ttml` + `/search.json`, Retry-After aware, mandatory attribution)
//! 2. `Unison` (`https://unison.betterlyrics.org/lyrics`, keyless, ETag/If-None-Match cache, mandatory attribution)
//! 3. `Better Lyrics API` (`https://api.betterlyrics.org` + fallback `https://lyrics-api.boidu.dev`,
//!    independent `/getLyrics`, `/qq/getLyrics`, `/kugou/getLyrics` endpoints)
//! 4. `Apple Music` via iTunes Search (`±2s` duration match) + Paxsenix `/apple-music/lyrics?id=...` ONLY
//! 5. `LRCLIB` (`/api/get` & `/api/search`: `lyricsfile`, `syncedLyrics`, `plainLyrics`)
//! 6. `KuGou` (`mobileservice.kugou.com` + `lyrics.kugou.com`) & `NetEase` (`music.163.com`, YRC + LRC)

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lyricsync_core::{
    DEFAULT_USER_AGENT, LrclibClient, LrclibPublishStatus, LrclibRecord, LyricsAttribution,
    LyricsDocument, LyricsSource, SPOTIFY_TRACK_URI_PREFIX, SyncedLine, TrackMetadata,
};
use reqwest::header::{ETAG, IF_NONE_MATCH, REFERER, RETRY_AFTER, USER_AGENT};
use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use tokio::task::JoinSet;

use crate::fetcher::check_candidate_guard;
use crate::parsers::{
    LyricsQualityTier, ParsedLyrics, finalize_synced_lines, parse_any_lyrics_payload,
    parse_kugou_base64_lrc, parse_lrc_or_elrc, parse_lyricsfile_to_parsed, parse_netease_yrc,
    parse_paxsenix_apple_music, parse_ttml,
};
use crate::romanize::{TokenScript, detect_primary_script};

/// Default `lrc.red` base URL.
pub const DEFAULT_LRC_RED_BASE_URL: &str = "https://lrc.red";

/// Default Unison API base URL.
pub const DEFAULT_UNISON_BASE_URL: &str = "https://unison.betterlyrics.org";

/// Primary Better Lyrics API base URL.
pub const DEFAULT_BETTER_LYRICS_PRIMARY_URL: &str = "https://api.betterlyrics.org";

/// Fallback Better Lyrics API base URL.
pub const DEFAULT_BETTER_LYRICS_FALLBACK_URL: &str = "https://lyrics-api.boidu.dev";

/// Default iTunes Search API base URL.
pub const DEFAULT_ITUNES_SEARCH_BASE_URL: &str = "https://itunes.apple.com";

/// Default Paxsenix Apple Music lyrics base URL (ONLY `/apple-music/lyrics` is ever called).
pub const DEFAULT_PAXSENIX_BASE_URL: &str = "https://lyrics.paxsenix.org";

/// Default KuGou mobile song search base URL.
pub const DEFAULT_KUGOU_SEARCH_BASE_URL: &str = "https://mobileservice.kugou.com";

/// Default KuGou lyrics search/download base URL.
pub const DEFAULT_KUGOU_LYRICS_BASE_URL: &str = "https://lyrics.kugou.com";

/// Default NetEase Cloud Music base URL.
pub const DEFAULT_NETEASE_PROVIDER_BASE_URL: &str = "https://music.163.com";

/// Default total resolve budget (~5 seconds) keeping the Spotify UI snappy.
pub const DEFAULT_TOTAL_RESOLVE_TIMEOUT: Duration = Duration::from_millis(5_000);

/// Default per-provider HTTP timeout inside the concurrent cascade.
pub const DEFAULT_PER_PROVIDER_TIMEOUT: Duration = Duration::from_millis(4_500);

/// Default strict duration match tolerance (`±3s`).
pub const DEFAULT_DURATION_TOLERANCE_MS: u64 = 3_000;

/// Strict duration tolerance for iTunes Search Apple Music track lookup (`±2s`).
pub const ITUNES_DURATION_TOLERANCE_MS: u64 = 2_000;

/// Maximum in-memory entries stored in the Unison `ETag` cache.
const MAX_UNISON_ETAG_ENTRIES: usize = 256;

/// Upper cap for `lrc.red` `Retry-After` cooldown honoring.
const MAX_LRC_RED_COOLDOWN: Duration = Duration::from_secs(60);

/// Errors returned while constructing [`MultiProviderResolver`].
#[derive(Debug, Error)]
pub enum ResolverError {
    #[error("HTTP client build error: {0}")]
    HttpClient(#[from] reqwest::Error),

    #[error("LRCLIB client init error: {0}")]
    LrclibInit(#[from] lyricsync_core::LrclibError),
}

/// Logical lyrics provider participating in quality-tier resolution and tie-breaking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnlineProvider {
    LocalCache,
    LrcRed,
    AppleMusic,
    Unison,
    BetterLyrics,
    Spotify,
    Lrclib,
    NetEase,
    KuGou,
}

impl OnlineProvider {
    /// Stable snake_case identifier returned to the Spicetify UI.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalCache => "local_cache",
            Self::LrcRed => "lrc_red",
            Self::AppleMusic => "apple_music",
            Self::Unison => "unison",
            Self::BetterLyrics => "better_lyrics",
            Self::Spotify => "spotify",
            Self::Lrclib => "lrclib",
            Self::NetEase => "netease",
            Self::KuGou => "kugou",
        }
    }

    /// Human-readable display label shown in the Spicetify header pill.
    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::LocalCache => "Local AI",
            Self::LrcRed => "lrc.red",
            Self::AppleMusic => "Apple Music",
            Self::Unison => "Unison",
            Self::BetterLyrics => "Better Lyrics",
            Self::Spotify => "Spotify",
            Self::Lrclib => "LRCLIB",
            Self::NetEase => "NetEase",
            Self::KuGou => "KuGou",
        }
    }

    /// Tie-breaking priority rank within `WordSynced` or `LineSynced` tiers (lower = higher priority):
    /// `LocalCache > lrc.red > Apple Music > Unison > Better Lyrics > Spotify > LRCLIB > NetEase > KuGou`.
    #[must_use]
    pub const fn synced_priority_rank(self) -> u8 {
        match self {
            Self::LocalCache => 0,
            Self::LrcRed => 1,
            Self::AppleMusic => 2,
            Self::Unison => 3,
            Self::BetterLyrics => 4,
            Self::Spotify => 5,
            Self::Lrclib => 6,
            Self::NetEase => 7,
            Self::KuGou => 8,
        }
    }

    /// Tie-breaking priority rank when ALL providers only return `Static` text (lower = higher priority):
    /// `Spotify UNSYNCED > Apple Music > lrc.red > Unison > Better Lyrics > LRCLIB plainLyrics > NetEase > KuGou`.
    #[must_use]
    pub const fn static_priority_rank(self) -> u8 {
        match self {
            Self::Spotify => 0,
            Self::AppleMusic => 1,
            Self::LrcRed => 2,
            Self::Unison => 3,
            Self::BetterLyrics => 4,
            Self::Lrclib => 5,
            Self::NetEase => 6,
            Self::KuGou => 7,
            Self::LocalCache => 8,
        }
    }

    /// Maps this provider onto [`LyricsSource`] for downstream alignment / serialization.
    #[must_use]
    pub const fn lyrics_source(self) -> LyricsSource {
        match self {
            Self::Spotify => LyricsSource::SpotifyUnsynced,
            Self::Lrclib => LyricsSource::LrclibPlain,
            Self::LocalCache
            | Self::LrcRed
            | Self::AppleMusic
            | Self::Unison
            | Self::BetterLyrics
            | Self::NetEase
            | Self::KuGou => LyricsSource::External,
        }
    }
}

/// Native Spotify `color-lyrics` payload parsed by `spicetify-app` and forwarded into `/resolve`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SpotifyLyricsInput {
    /// e.g. `"WORD_SYNCED"`, `"SYLLABLE_SYNCED"`, `"LINE_SYNCED"`, `"UNSYNCED"`.
    #[serde(default)]
    pub sync_type: String,
    /// Synchronized lines (empty for `"UNSYNCED"`).
    #[serde(default)]
    pub lines: Vec<SyncedLine>,
    /// Plain lyrics text (always populated for `"UNSYNCED"`, optional for synced).
    #[serde(default)]
    pub plain_text: Option<String>,
}

/// A single validated candidate returned by an online provider or Spotify input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderCandidate {
    pub provider: OnlineProvider,
    pub parsed: ParsedLyrics,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<LyricsAttribution>,
}

impl ProviderCandidate {
    /// Converts this winning candidate into a [`LyricsDocument`] ready for API / UI delivery.
    #[must_use]
    pub fn into_lyrics_document(self, track: TrackMetadata, saved_offset_ms: i64) -> LyricsDocument {
        let effective_offset = if saved_offset_ms != 0 {
            saved_offset_ms
        } else {
            self.parsed.offset_ms
        };
        let sync_mode = self.parsed.sync_mode();
        let has_lyrics = self.parsed.has_non_empty_lyrics();
        let source_label = Some(self.provider.display_label().to_owned());
        LyricsDocument {
            track,
            sync_mode,
            source: self.provider.lyrics_source(),
            language: self.parsed.language,
            // Never mark a document containing actual lyric lines/text as instrumental.
            instrumental: !has_lyrics && self.parsed.instrumental,
            offset_ms: effective_offset,
            lines: self.parsed.lines,
            plain: self.parsed.plain,
            attribution: self.attribution,
            source_label,
            lrclib_publish_status: LrclibPublishStatus::NotApplicable,
        }
    }
}

/// Outcome of [`MultiProviderResolver::resolve_online_lyrics`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedOnlineLyrics {
    pub winner: ProviderCandidate,
}

/// Configuration for [`MultiProviderResolver`] (every provider URL can be overridden or disabled
/// for deterministic offline unit tests).
#[derive(Debug, Clone)]
pub struct MultiProviderConfig {
    pub lrc_red_base_url: Option<String>,
    pub unison_base_url: Option<String>,
    pub better_lyrics_base_urls: Vec<String>,
    pub itunes_search_base_url: Option<String>,
    pub paxsenix_base_url: Option<String>,
    pub kugou_search_base_url: Option<String>,
    pub kugou_lyrics_base_url: Option<String>,
    pub netease_base_url: Option<String>,
    pub total_timeout: Duration,
    pub per_provider_timeout: Duration,
    pub duration_tolerance_ms: u64,
    pub user_agent: String,
}

impl Default for MultiProviderConfig {
    fn default() -> Self {
        Self {
            lrc_red_base_url: Some(DEFAULT_LRC_RED_BASE_URL.to_owned()),
            unison_base_url: Some(DEFAULT_UNISON_BASE_URL.to_owned()),
            better_lyrics_base_urls: vec![
                DEFAULT_BETTER_LYRICS_PRIMARY_URL.to_owned(),
                DEFAULT_BETTER_LYRICS_FALLBACK_URL.to_owned(),
            ],
            itunes_search_base_url: Some(DEFAULT_ITUNES_SEARCH_BASE_URL.to_owned()),
            paxsenix_base_url: Some(DEFAULT_PAXSENIX_BASE_URL.to_owned()),
            kugou_search_base_url: Some(DEFAULT_KUGOU_SEARCH_BASE_URL.to_owned()),
            kugou_lyrics_base_url: Some(DEFAULT_KUGOU_LYRICS_BASE_URL.to_owned()),
            netease_base_url: Some(DEFAULT_NETEASE_PROVIDER_BASE_URL.to_owned()),
            total_timeout: DEFAULT_TOTAL_RESOLVE_TIMEOUT,
            per_provider_timeout: DEFAULT_PER_PROVIDER_TIMEOUT,
            duration_tolerance_ms: DEFAULT_DURATION_TOLERANCE_MS,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
        }
    }
}

impl MultiProviderConfig {
    /// Constructs an all-offline config with every external provider disabled (ideal for unit tests).
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            lrc_red_base_url: None,
            unison_base_url: None,
            better_lyrics_base_urls: Vec::new(),
            itunes_search_base_url: None,
            paxsenix_base_url: None,
            kugou_search_base_url: None,
            kugou_lyrics_base_url: None,
            netease_base_url: None,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone)]
struct UnisonEtagEntry {
    etag: String,
    candidate: ProviderCandidate,
}

#[derive(Debug, Default)]
struct UnisonEtagCache {
    order: VecDeque<String>,
    entries: HashMap<String, UnisonEtagEntry>,
}

impl UnisonEtagCache {
    fn get(&self, key: &str) -> Option<UnisonEtagEntry> {
        self.entries.get(key).cloned()
    }

    fn insert(&mut self, key: String, entry: UnisonEtagEntry) {
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = entry;
            return;
        }
        while self.entries.len() >= MAX_UNISON_ETAG_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, entry);
    }
}

/// Concurrent multi-provider lyrics resolver implementing strict `WordSynced > LineSynced > Static`
/// selection with metadata/duration guards, `lrc.red` Retry-After honoring, and Unison ETag caching.
#[derive(Debug, Clone)]
pub struct MultiProviderResolver {
    http: Client,
    lrclib: Option<LrclibClient>,
    config: MultiProviderConfig,
    lrc_red_cooldown_until: Arc<Mutex<Option<Instant>>>,
    unison_etag_cache: Arc<Mutex<UnisonEtagCache>>,
}

impl MultiProviderResolver {
    /// Creates a production [`MultiProviderResolver`] with all external providers enabled.
    pub fn new() -> Result<Self, ResolverError> {
        let lrclib = LrclibClient::new()?;
        Self::with_config(Some(lrclib), MultiProviderConfig::default())
    }

    /// Creates a [`MultiProviderResolver`] with custom LRCLIB client and endpoint configuration.
    pub fn with_config(
        lrclib: Option<LrclibClient>,
        config: MultiProviderConfig,
    ) -> Result<Self, ResolverError> {
        let http = Client::builder()
            .user_agent(&config.user_agent)
            .timeout(config.per_provider_timeout)
            .build()?;

        Ok(Self {
            http,
            lrclib,
            config,
            lrc_red_cooldown_until: Arc::new(Mutex::new(None)),
            unison_etag_cache: Arc::new(Mutex::new(UnisonEtagCache::default())),
        })
    }

    /// Queries all configured external providers concurrently within a bounded ~5s total timeout
    /// alongside any native Spotify `color-lyrics` passed from `spicetify-app`, returning the
    /// highest-quality winning candidate (`WordSynced > LineSynced > Static`).
    pub async fn resolve_online_lyrics(
        &self,
        track: &TrackMetadata,
        isrc: Option<&str>,
        spotify_lyrics: Option<&SpotifyLyricsInput>,
    ) -> Option<ResolvedOnlineLyrics> {
        let mut candidates: Vec<ProviderCandidate> = Vec::new();

        if let Some(sp_cand) = spotify_lyrics.and_then(|s| parse_spotify_input(s, track.duration_ms))
        {
            candidates.push(sp_cand);
        }

        let has_searchable_meta =
            !track.track_name.trim().is_empty() && !track.artist_name.trim().is_empty();
        let clean_isrc = isrc
            .map(str::trim)
            .filter(|s| s.len() >= 8 && s.chars().all(|c| c.is_ascii_alphanumeric()))
            .map(str::to_ascii_uppercase);

        if has_searchable_meta || clean_isrc.is_some() {
            let mut set: JoinSet<(OnlineProvider, Option<ProviderCandidate>)> = JoinSet::new();
            let mut pending_providers: Vec<OnlineProvider> = Vec::new();
            let per_timeout = self.config.per_provider_timeout;

            // 1. lrc.red
            if let Some(base) = self.config.lrc_red_base_url.clone() {
                let resolver = self.clone();
                let t = track.clone();
                let isrc_owned = clean_isrc.clone();
                pending_providers.push(OnlineProvider::LrcRed);
                set.spawn(async move {
                    let res = tokio::time::timeout(
                        per_timeout,
                        resolver.fetch_lrc_red(&base, &t, isrc_owned.as_deref()),
                    )
                    .await
                    .ok()
                    .flatten();
                    (OnlineProvider::LrcRed, res)
                });
            }

            // 2. Unison
            if let Some(base) = self.config.unison_base_url.clone()
                && (has_searchable_meta || clean_isrc.is_some())
            {
                let resolver = self.clone();
                let t = track.clone();
                let isrc_owned = clean_isrc.clone();
                pending_providers.push(OnlineProvider::Unison);
                set.spawn(async move {
                    let res = tokio::time::timeout(
                        per_timeout,
                        resolver.fetch_unison(&base, &t, isrc_owned.as_deref()),
                    )
                    .await
                    .ok()
                    .flatten();
                    (OnlineProvider::Unison, res)
                });
            }

            // 3. Better Lyrics API (primary + fallback host, 3 independent sub-endpoints)
            if !self.config.better_lyrics_base_urls.is_empty() && has_searchable_meta {
                let resolver = self.clone();
                let t = track.clone();
                pending_providers.push(OnlineProvider::BetterLyrics);
                set.spawn(async move {
                    let res = tokio::time::timeout(per_timeout, resolver.fetch_better_lyrics(&t))
                        .await
                        .ok()
                        .flatten();
                    (OnlineProvider::BetterLyrics, res)
                });
            }

            // 4. Apple Music via iTunes Search + Paxsenix
            if let (Some(itunes_base), Some(pax_base)) = (
                self.config.itunes_search_base_url.clone(),
                self.config.paxsenix_base_url.clone(),
            ) && has_searchable_meta
            {
                let resolver = self.clone();
                let t = track.clone();
                pending_providers.push(OnlineProvider::AppleMusic);
                set.spawn(async move {
                    let res = tokio::time::timeout(
                        per_timeout,
                        resolver.fetch_apple_music_paxsenix(&itunes_base, &pax_base, &t),
                    )
                    .await
                    .ok()
                    .flatten();
                    (OnlineProvider::AppleMusic, res)
                });
            }

            // 5. LRCLIB (/api/get & /api/search)
            if let Some(lrclib) = self.lrclib.clone()
                && has_searchable_meta
            {
                let resolver = self.clone();
                let t = track.clone();
                pending_providers.push(OnlineProvider::Lrclib);
                set.spawn(async move {
                    let res = tokio::time::timeout(per_timeout, resolver.fetch_lrclib(&lrclib, &t))
                        .await
                        .ok()
                        .flatten();
                    (OnlineProvider::Lrclib, res)
                });
            }

            // 6a. KuGou direct
            if let (Some(search_base), Some(lyrics_base)) = (
                self.config.kugou_search_base_url.clone(),
                self.config.kugou_lyrics_base_url.clone(),
            ) && has_searchable_meta
            {
                let resolver = self.clone();
                let t = track.clone();
                pending_providers.push(OnlineProvider::KuGou);
                set.spawn(async move {
                    let res = tokio::time::timeout(
                        per_timeout,
                        resolver.fetch_kugou(&search_base, &lyrics_base, &t),
                    )
                    .await
                    .ok()
                    .flatten();
                    (OnlineProvider::KuGou, res)
                });
            }

            // 6b. NetEase direct (YRC + LRC)
            if let Some(base) = self.config.netease_base_url.clone()
                && has_searchable_meta
            {
                let resolver = self.clone();
                let t = track.clone();
                pending_providers.push(OnlineProvider::NetEase);
                set.spawn(async move {
                    let res = tokio::time::timeout(per_timeout, resolver.fetch_netease(&base, &t))
                        .await
                        .ok()
                        .flatten();
                    (OnlineProvider::NetEase, res)
                });
            }

            let deadline = tokio::time::Instant::now() + self.config.total_timeout;
            loop {
                if set.is_empty() {
                    break;
                }

                // Early exit once we already have a non-empty WordSynced winner that NO still-pending
                // provider can beat under the strict tie-breaking order.
                if let Some(best_word_rank) = candidates
                    .iter()
                    .filter(|c| {
                        !c.parsed.instrumental
                            && c.parsed.quality == LyricsQualityTier::WordSynced
                            && !c.parsed.lines.is_empty()
                    })
                    .map(|c| c.provider.synced_priority_rank())
                    .min()
                {
                    let any_higher_pending = pending_providers
                        .iter()
                        .any(|p| p.synced_priority_rank() < best_word_rank);
                    if !any_higher_pending {
                        set.abort_all();
                        break;
                    }
                }

                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => {
                        set.abort_all();
                        break;
                    }
                    joined = set.join_next() => {
                        match joined {
                            Some(Ok((prov, maybe_cand))) => {
                                pending_providers.retain(|&p| p != prov);
                                if let Some(cand) = maybe_cand {
                                    candidates.push(cand);
                                }
                            }
                            Some(Err(_)) => {}
                            None => break,
                        }
                    }
                }
            }
        }

        let winner = select_best_candidate(candidates)?;
        Some(ResolvedOnlineLyrics { winner })
    }

    // ------------------------------------------------------------------------
    // Provider 1: lrc.red (ISRC /s/{isrc}.ttml + /search.json)
    // ------------------------------------------------------------------------

    async fn fetch_lrc_red(
        &self,
        base_url: &str,
        track: &TrackMetadata,
        isrc: Option<&str>,
    ) -> Option<ProviderCandidate> {
        if self.is_lrc_red_in_cooldown() {
            return None;
        }
        let base = base_url.trim_end_matches('/');

        // 1. Direct lookup by ISRC (`/s/{isrc}.ttml`) when available.
        if let Some(code) = isrc {
            if let Some(cand) = self
                .fetch_lrc_red_ttml(base, code, track, None, None)
                .await
            {
                return Some(cand);
            }
            if self.is_lrc_red_in_cooldown() {
                return None;
            }
        }

        if track.track_name.trim().is_empty() || track.artist_name.trim().is_empty() {
            return None;
        }

        // 2. Metadata search (`/search.json?q=...`) -> pick best verified hit -> fetch `/s/{isrc}.ttml`.
        let query = format!("{} {}", track.artist_name.trim(), track.track_name.trim());
        let search_url = format!("{base}/search.json");
        let resp = self
            .http
            .get(&search_url)
            .header(USER_AGENT, &self.config.user_agent)
            .query(&[("q", query.as_str())])
            .send()
            .await
            .ok()?;

        if matches!(
            resp.status(),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
        ) {
            self.record_lrc_red_retry_after(&resp);
            return None;
        }
        if !resp.status().is_success() {
            return None;
        }

        let payload: Value = resp.json().await.ok()?;
        let hits = payload
            .get("hits")
            .and_then(Value::as_array)
            .or_else(|| payload.as_array())?;

        let mut best: Option<(String, Option<String>, Option<String>, u8)> = None;
        for hit in hits {
            let Some(hit_isrc) = hit
                .get("isrc")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let title = hit.get("title").and_then(Value::as_str);
            let artist = hit.get("artist").and_then(Value::as_str);
            let dur_ms = hit
                .get("duration")
                .and_then(Value::as_f64)
                .filter(|d| d.is_finite() && *d > 0.0)
                .map(|d| (d * 1000.0).round() as u64);

            let score = score_metadata_match(
                track,
                title,
                artist,
                dur_ms,
                self.config.duration_tolerance_ms,
            );
            if score == 0 {
                continue;
            }
            if best.as_ref().is_none_or(|b| score > b.3) {
                best = Some((
                    hit_isrc.to_owned(),
                    title.map(ToOwned::to_owned),
                    artist.map(ToOwned::to_owned),
                    score,
                ));
            }
        }

        let (matched_isrc, matched_title, matched_artist, _) = best?;
        self.fetch_lrc_red_ttml(
            base,
            &matched_isrc,
            track,
            matched_title.as_deref(),
            matched_artist.as_deref(),
        )
        .await
    }

    async fn fetch_lrc_red_ttml(
        &self,
        base: &str,
        isrc: &str,
        track: &TrackMetadata,
        cand_title: Option<&str>,
        cand_artist: Option<&str>,
    ) -> Option<ProviderCandidate> {
        let url = format!("{base}/s/{isrc}.ttml");
        let resp = self
            .http
            .get(&url)
            .header(USER_AGENT, &self.config.user_agent)
            .send()
            .await
            .ok()?;

        if matches!(
            resp.status(),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
        ) {
            self.record_lrc_red_retry_after(&resp);
            return None;
        }
        if !resp.status().is_success() {
            return None;
        }

        let body = resp.text().await.ok()?;
        let parsed = parse_ttml(&body, non_zero_u64(track.duration_ms))?;
        if check_candidate_guard(track, cand_title, cand_artist, &parsed.plain).is_some() {
            return None;
        }

        Some(ProviderCandidate {
            provider: OnlineProvider::LrcRed,
            parsed,
            attribution: Some(LyricsAttribution {
                provider_name: "lrc.red".to_owned(),
                provider_url: Some("https://lrc.red".to_owned()),
                submitter_name: None,
                submitter_url: None,
            }),
        })
    }

    fn is_lrc_red_in_cooldown(&self) -> bool {
        let guard = self
            .lrc_red_cooldown_until
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.is_some_and(|until| Instant::now() < until)
    }

    fn record_lrc_red_retry_after(&self, resp: &reqwest::Response) {
        let secs = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(5);
        let delay = Duration::from_secs(secs).min(MAX_LRC_RED_COOLDOWN);
        let mut guard = self
            .lrc_red_cooldown_until
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(Instant::now() + delay);
    }

    // ------------------------------------------------------------------------
    // Provider 2: Unison (https://unison.betterlyrics.org/lyrics, ETag cache)
    // ------------------------------------------------------------------------

    async fn fetch_unison(
        &self,
        base_url: &str,
        track: &TrackMetadata,
        isrc: Option<&str>,
    ) -> Option<ProviderCandidate> {
        let base = base_url.trim_end_matches('/');
        let url = format!("{base}/lyrics");

        let mut params: Vec<(&str, String)> = Vec::new();
        let title = track.track_name.trim();
        let artist = track.artist_name.trim();
        if !title.is_empty() {
            params.push(("song", title.to_owned()));
        }
        if !artist.is_empty() {
            params.push(("artist", artist.to_owned()));
        }
        let album = track.album_name.trim();
        if !album.is_empty() {
            params.push(("album", album.to_owned()));
        }
        if track.duration_ms > 0 {
            params.push(("duration", track.duration_secs_rounded().to_string()));
        }
        if let Some(code) = isrc {
            params.push(("isrc", code.to_owned()));
        }
        if let Some(sp_id) = extract_spotify_track_id(&track.spotify_uri) {
            params.push(("spotify", sp_id.to_owned()));
        }

        let cache_key = format!(
            "{}|{}|{}|{}|{}",
            normalize_meta_key(title),
            normalize_meta_key(artist),
            normalize_meta_key(album),
            track.duration_secs_rounded(),
            isrc.unwrap_or("")
        );

        let cached_entry = self
            .unison_etag_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&cache_key);

        let mut req_builder = self
            .http
            .get(&url)
            .header(USER_AGENT, &self.config.user_agent)
            .query(&params);
        if let Some(ref entry) = cached_entry {
            req_builder = req_builder.header(IF_NONE_MATCH, &entry.etag);
        }

        let resp = req_builder.send().await.ok()?;
        if resp.status() == StatusCode::NOT_MODIFIED {
            return cached_entry.map(|e| e.candidate);
        }
        if !resp.status().is_success() {
            return None;
        }

        let resp_etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let payload: Value = resp.json().await.ok()?;
        if payload.get("success").and_then(Value::as_bool) == Some(false) {
            return None;
        }
        let data = payload.get("data").unwrap_or(&payload);

        let lyrics_raw = data
            .get("lyrics")
            .or_else(|| data.get("ttml"))
            .and_then(Value::as_str)?;
        if lyrics_raw.trim().is_empty() {
            return None;
        }

        let cand_title = data
            .get("song")
            .or_else(|| data.get("title"))
            .and_then(Value::as_str);
        let cand_artist = data.get("artist").and_then(Value::as_str);
        let cand_dur_ms = data
            .get("duration")
            .and_then(Value::as_f64)
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| if d > 2_000.0 { d.round() as u64 } else { (d * 1000.0).round() as u64 });

        if (cand_title.is_some() || cand_artist.is_some() || cand_dur_ms.is_some())
            && !verify_optional_metadata(
                track,
                cand_title,
                cand_artist,
                cand_dur_ms,
                self.config.duration_tolerance_ms,
            )
        {
            return None;
        }

        let parsed = parse_any_lyrics_payload(lyrics_raw, non_zero_u64(track.duration_ms))?;
        if check_candidate_guard(track, cand_title, cand_artist, &parsed.plain).is_some() {
            return None;
        }

        let video_id = data
            .get("videoId")
            .or_else(|| data.get("video_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let provider_url = data
            .get("songUrl")
            .or_else(|| data.get("url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
            .map(ToOwned::to_owned)
            .or_else(|| {
                video_id.map(|vid| format!("https://unison.betterlyrics.org/song/{vid}"))
            })
            .or_else(|| Some("https://unison.betterlyrics.org".to_owned()));

        let submitter = data.get("submitter");
        let submitter_name = submitter
            .and_then(|s| s.get("displayName").or_else(|| s.get("display_name")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let submitter_key_id = submitter
            .and_then(|s| s.get("keyId").or_else(|| s.get("key_id")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let submitter_url = submitter
            .and_then(|s| s.get("url").or_else(|| s.get("curatorUrl")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
            .map(ToOwned::to_owned)
            .or_else(|| {
                submitter_key_id
                    .map(|kid| format!("https://unison.betterlyrics.org/curator/{kid}"))
            });

        let candidate = ProviderCandidate {
            provider: OnlineProvider::Unison,
            parsed,
            attribution: Some(LyricsAttribution {
                provider_name: "Lyrics from Unison".to_owned(),
                provider_url,
                submitter_name,
                submitter_url,
            }),
        };

        if let Some(etag) = resp_etag {
            self.unison_etag_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(
                    cache_key,
                    UnisonEtagEntry {
                        etag,
                        candidate: candidate.clone(),
                    },
                );
        }

        Some(candidate)
    }

    // ------------------------------------------------------------------------
    // Provider 3: Better Lyrics API (3 independent cache-first endpoints + fallback host)
    // ------------------------------------------------------------------------

    async fn fetch_better_lyrics(&self, track: &TrackMetadata) -> Option<ProviderCandidate> {
        // Query all 3 public cache-first endpoints independently & concurrently so a 401/429 on
        // one endpoint never blocks the others.
        let (main_res, qq_res, kugou_res) = tokio::join!(
            self.fetch_better_lyrics_endpoint("/getLyrics", track),
            self.fetch_better_lyrics_endpoint("/qq/getLyrics", track),
            self.fetch_better_lyrics_endpoint("/kugou/getLyrics", track),
        );

        // Pick highest quality tier among the 3 Better Lyrics sub-endpoints
        // (preferring main `/getLyrics` > `/qq/getLyrics` > `/kugou/getLyrics` on ties).
        let mut best: Option<ProviderCandidate> = None;
        for cand in [main_res, qq_res, kugou_res].into_iter().flatten() {
            if best
                .as_ref()
                .is_none_or(|cur| cand.parsed.quality > cur.parsed.quality)
            {
                best = Some(cand);
            }
        }
        best
    }

    async fn fetch_better_lyrics_endpoint(
        &self,
        endpoint_path: &str,
        track: &TrackMetadata,
    ) -> Option<ProviderCandidate> {
        let mut params: Vec<(&str, String)> = vec![
            ("s", track.track_name.trim().to_owned()),
            ("a", track.artist_name.trim().to_owned()),
        ];
        if !track.album_name.trim().is_empty() {
            params.push(("al", track.album_name.trim().to_owned()));
        }
        if track.duration_ms > 0 {
            params.push(("d", track.duration_secs_rounded().to_string()));
        }

        for base_raw in &self.config.better_lyrics_base_urls {
            let base = base_raw.trim_end_matches('/');
            let url = format!("{base}{endpoint_path}");
            let resp = match self
                .http
                .get(&url)
                .header(USER_AGENT, &self.config.user_agent)
                .query(&params)
                .send()
                .await
            {
                Ok(r) => r,
                Err(_) => continue, // Try fallback host on transport failure
            };

            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED || status == StatusCode::TOO_MANY_REQUESTS {
                // This endpoint is rate-limited/auth-gated on this host; try fallback host if any.
                continue;
            }
            if status.is_server_error() {
                continue;
            }
            if !status.is_success() {
                return None;
            }

            let body = resp.text().await.ok()?;
            let trimmed = body.trim();
            if trimmed.is_empty() {
                continue;
            }

            let (lyrics_str, cand_title, cand_artist, cand_dur_ms) =
                if trimmed.starts_with('{') {
                    let Ok(json) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    if json.get("success").and_then(Value::as_bool) == Some(false) {
                        return None;
                    }
                    let data = json.get("data").unwrap_or(&json);
                    let raw_lyrics = data
                        .get("ttml")
                        .or_else(|| data.get("lyrics"))
                        .or_else(|| data.get("lrc"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let Some(raw_lyrics) = raw_lyrics else {
                        continue;
                    };
                    let title = data
                        .get("song")
                        .or_else(|| data.get("title"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let artist = data
                        .get("artist")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned);
                    let dur_ms = data
                        .get("duration")
                        .and_then(Value::as_f64)
                        .filter(|d| d.is_finite() && *d > 0.0)
                        .map(|d| {
                            if d > 2_000.0 {
                                d.round() as u64
                            } else {
                                (d * 1000.0).round() as u64
                            }
                        });
                    (raw_lyrics, title, artist, dur_ms)
                } else {
                    (trimmed.to_owned(), None, None, None)
                };

            if (cand_title.is_some() || cand_artist.is_some() || cand_dur_ms.is_some())
                && !verify_optional_metadata(
                    track,
                    cand_title.as_deref(),
                    cand_artist.as_deref(),
                    cand_dur_ms,
                    self.config.duration_tolerance_ms,
                )
            {
                return None;
            }

            let Some(parsed) =
                parse_any_lyrics_payload(&lyrics_str, non_zero_u64(track.duration_ms))
            else {
                continue;
            };
            if check_candidate_guard(
                track,
                cand_title.as_deref(),
                cand_artist.as_deref(),
                &parsed.plain,
            )
            .is_some()
            {
                return None;
            }

            return Some(ProviderCandidate {
                provider: OnlineProvider::BetterLyrics,
                parsed,
                attribution: Some(LyricsAttribution {
                    provider_name: "Better Lyrics".to_owned(),
                    provider_url: Some("https://betterlyrics.org".to_owned()),
                    submitter_name: None,
                    submitter_url: None,
                }),
            });
        }

        None
    }

    // ------------------------------------------------------------------------
    // Provider 4: Apple Music via iTunes Search (±2s + regional storefronts) + Paxsenix
    // ------------------------------------------------------------------------

    async fn fetch_apple_music_paxsenix(
        &self,
        itunes_base: &str,
        paxsenix_base: &str,
        track: &TrackMetadata,
    ) -> Option<ProviderCandidate> {
        let term = format!("{} {}", track.artist_name.trim(), track.track_name.trim());
        let search_url = format!("{}/search", itunes_base.trim_end_matches('/'));

        // 1. Default storefront lookup first; if no strict ±2s title+artist match is found,
        //    automatically retry with script-appropriate regional Apple Music storefronts.
        let mut matched = self
            .search_itunes_storefront(&search_url, &term, None, track)
            .await;

        if matched.is_none() {
            for country in itunes_fallback_countries(track) {
                if let Some(hit) = self
                    .search_itunes_storefront(&search_url, &term, Some(country), track)
                    .await
                {
                    matched = Some(hit);
                    break;
                }
            }
        }

        let matched = matched?;
        let track_id = matched.track_id?;

        // Fetch ONLY `https://lyrics.paxsenix.org/apple-music/lyrics?id={trackId}`.
        // Never call deprecated non-Apple Paxsenix endpoints.
        let lyrics_url = format!(
            "{}/apple-music/lyrics",
            paxsenix_base.trim_end_matches('/')
        );
        let lyr_resp = self
            .http
            .get(&lyrics_url)
            .header(USER_AGENT, &self.config.user_agent)
            .query(&[("id", track_id.to_string())])
            .send()
            .await
            .ok()?;

        if !lyr_resp.status().is_success() {
            return None;
        }

        let json: Value = lyr_resp.json().await.ok()?;
        let parsed = parse_paxsenix_apple_music(&json, non_zero_u64(track.duration_ms))?;
        if check_candidate_guard(
            track,
            matched.track_name.as_deref(),
            matched.artist_name.as_deref(),
            &parsed.plain,
        )
        .is_some()
        {
            return None;
        }

        Some(ProviderCandidate {
            provider: OnlineProvider::AppleMusic,
            parsed,
            attribution: Some(LyricsAttribution {
                provider_name: "Apple Music".to_owned(),
                provider_url: None,
                submitter_name: None,
                submitter_url: None,
            }),
        })
    }

    async fn search_itunes_storefront(
        &self,
        search_url: &str,
        term: &str,
        country: Option<&str>,
        track: &TrackMetadata,
    ) -> Option<ItunesTrack> {
        let mut params: Vec<(&str, &str)> = vec![
            ("term", term),
            ("entity", "song"),
            ("limit", "10"),
        ];
        if let Some(cc) = country {
            params.push(("country", cc));
        }

        let resp = self
            .http
            .get(search_url)
            .header(USER_AGENT, &self.config.user_agent)
            .query(&params)
            .send()
            .await
            .ok()?;

        if !resp.status().is_success() {
            return None;
        }

        let search_json: ItunesSearchResponse = resp.json().await.ok()?;
        let mut best: Option<(ItunesTrack, u8)> = None;
        for item in search_json.results {
            let Some(track_id) = item.track_id else {
                continue;
            };
            if track_id == 0 {
                continue;
            }
            let score = score_metadata_match(
                track,
                item.track_name.as_deref(),
                item.artist_name.as_deref(),
                item.track_time_millis,
                ITUNES_DURATION_TOLERANCE_MS,
            );
            if score == 0 {
                continue;
            }
            if best.as_ref().is_none_or(|(_, best_s)| score > *best_s) {
                best = Some((item, score));
            }
        }

        best.map(|(item, _)| item)
    }

    // ------------------------------------------------------------------------
    // Provider 5: LRCLIB (/api/get & /api/search -> Lyricsfile > syncedLyrics > plainLyrics)
    // ------------------------------------------------------------------------

    async fn fetch_lrclib(
        &self,
        lrclib: &LrclibClient,
        track: &TrackMetadata,
    ) -> Option<ProviderCandidate> {
        let mut best: Option<ProviderCandidate> = None;

        if let Ok(Some(record)) = lrclib.get_lyrics(track).await
            && let Some(cand) = self.evaluate_lrclib_record(track, &record, true)
        {
            if cand.parsed.quality == LyricsQualityTier::WordSynced {
                return Some(cand);
            }
            best = Some(cand);
        }

        if let Ok(records) = lrclib.search_lyrics(track).await {
            for record in &records {
                if let Some(cand) = self.evaluate_lrclib_record(track, record, false) {
                    if best
                        .as_ref()
                        .is_none_or(|cur| cand.parsed.quality > cur.parsed.quality)
                    {
                        best = Some(cand);
                    }
                    if best
                        .as_ref()
                        .is_some_and(|c| c.parsed.quality == LyricsQualityTier::WordSynced)
                    {
                        break;
                    }
                }
            }
        }

        best
    }

    fn evaluate_lrclib_record(
        &self,
        track: &TrackMetadata,
        record: &LrclibRecord,
        from_exact_get: bool,
    ) -> Option<ProviderCandidate> {
        if record.instrumental {
            return None;
        }

        let cand_title = record.effective_track_name();
        let cand_artist = record.artist_name.as_deref();
        let cand_dur_ms = record
            .duration
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| (d * 1000.0).round() as u64);

        if !from_exact_get || cand_title.is_some() || cand_artist.is_some() {
            let score = score_metadata_match(
                track,
                cand_title,
                cand_artist,
                cand_dur_ms,
                self.config.duration_tolerance_ms,
            );
            if score == 0 && !(from_exact_get && cand_title.is_none()) {
                return None;
            }
        }

        let dur_opt = non_zero_u64(track.duration_ms);
        let parsed = record
            .lyricsfile
            .as_deref()
            .and_then(|y| parse_lyricsfile_to_parsed(y, dur_opt))
            .or_else(|| {
                record
                    .synced_lyrics
                    .as_deref()
                    .and_then(|lrc| parse_lrc_or_elrc(lrc, dur_opt))
            })
            .or_else(|| {
                record
                    .plain_lyrics
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|plain| ParsedLyrics {
                        quality: LyricsQualityTier::Static,
                        lines: Vec::new(),
                        plain: plain.to_owned(),
                        language: None,
                        offset_ms: 0,
                        instrumental: false,
                    })
            })?;

        if check_candidate_guard(track, cand_title, cand_artist, &parsed.plain).is_some() {
            return None;
        }

        Some(ProviderCandidate {
            provider: OnlineProvider::Lrclib,
            parsed,
            attribution: Some(LyricsAttribution {
                provider_name: "LRCLIB".to_owned(),
                provider_url: Some("https://lrclib.net".to_owned()),
                submitter_name: None,
                submitter_url: None,
            }),
        })
    }

    // ------------------------------------------------------------------------
    // Provider 6a: KuGou Direct (mobileservice.kugou.com + lyrics.kugou.com)
    // ------------------------------------------------------------------------

    async fn fetch_kugou(
        &self,
        search_base: &str,
        lyrics_base: &str,
        track: &TrackMetadata,
    ) -> Option<ProviderCandidate> {
        let keyword = format!("{} {}", track.artist_name.trim(), track.track_name.trim());
        let search_url = format!("{}/api/v3/search/song", search_base.trim_end_matches('/'));
        let resp = self
            .http
            .get(&search_url)
            .header(USER_AGENT, &self.config.user_agent)
            .query(&[
                ("version", "9108"),
                ("plat", "0"),
                ("pagesize", "5"),
                ("showtype", "0"),
                ("keyword", keyword.as_str()),
            ])
            .send()
            .await
            .ok()?;

        if !resp.status().is_success() {
            return None;
        }

        let payload: KuGouSearchResponse = resp.json().await.ok()?;
        let songs = payload.data?.info;
        let mut best: Option<(&KuGouSong, u8)> = None;
        for song in &songs {
            if song.hash.trim().is_empty() {
                continue;
            }
            let dur_ms = song.duration.map(|s| s.saturating_mul(1000));
            let score = score_metadata_match(
                track,
                Some(&song.songname),
                Some(&song.singername),
                dur_ms,
                self.config.duration_tolerance_ms,
            );
            if score == 0 {
                continue;
            }
            if best.as_ref().is_none_or(|(_, s)| score > *s) {
                best = Some((song, score));
            }
        }

        let (matched, _) = best?;
        let cand_search_url = format!("{}/search", lyrics_base.trim_end_matches('/'));
        let dur_param = matched
            .duration
            .map(|s| s.saturating_mul(1000))
            .unwrap_or(track.duration_ms)
            .to_string();
        let kg_keyword = format!("{} - {}", track.artist_name.trim(), track.track_name.trim());

        let cand_resp = self
            .http
            .get(&cand_search_url)
            .header(USER_AGENT, &self.config.user_agent)
            .query(&[
                ("ver", "1"),
                ("man", "yes"),
                ("client", "mobi"),
                ("keyword", kg_keyword.as_str()),
                ("duration", dur_param.as_str()),
                ("hash", matched.hash.as_str()),
            ])
            .send()
            .await
            .ok()?;

        if !cand_resp.status().is_success() {
            return None;
        }

        let cand_payload: KuGouLyricSearchResponse = cand_resp.json().await.ok()?;
        let candidate = cand_payload.candidates.into_iter().find(|c| {
            if c.id.trim().is_empty() || c.accesskey.trim().is_empty() {
                return false;
            }
            if track.duration_ms > 0 && c.duration > 0 {
                c.duration.abs_diff(track.duration_ms) <= self.config.duration_tolerance_ms
            } else {
                true
            }
        })?;

        let download_url = format!("{}/download", lyrics_base.trim_end_matches('/'));
        let dl_resp = self
            .http
            .get(&download_url)
            .header(USER_AGENT, &self.config.user_agent)
            .query(&[
                ("ver", "1"),
                ("client", "pc"),
                ("id", candidate.id.as_str()),
                ("accesskey", candidate.accesskey.as_str()),
                ("fmt", "lrc"),
                ("charset", "utf8"),
            ])
            .send()
            .await
            .ok()?;

        if !dl_resp.status().is_success() {
            return None;
        }

        let dl_payload: KuGouDownloadResponse = dl_resp.json().await.ok()?;
        let parsed =
            parse_kugou_base64_lrc(&dl_payload.content?, non_zero_u64(track.duration_ms))?;

        if check_candidate_guard(
            track,
            Some(&matched.songname),
            Some(&matched.singername),
            &parsed.plain,
        )
        .is_some()
        {
            return None;
        }

        Some(ProviderCandidate {
            provider: OnlineProvider::KuGou,
            parsed,
            attribution: Some(LyricsAttribution {
                provider_name: "KuGou".to_owned(),
                provider_url: None,
                submitter_name: None,
                submitter_url: None,
            }),
        })
    }

    // ------------------------------------------------------------------------
    // Provider 6b: NetEase Direct (music.163.com — YRC word-synced > LRC line-synced)
    // ------------------------------------------------------------------------

    async fn fetch_netease(
        &self,
        base_url: &str,
        track: &TrackMetadata,
    ) -> Option<ProviderCandidate> {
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

        let payload: NetEaseSearchResp = resp.json().await.ok()?;
        let songs = payload.result?.songs?;

        let mut best: Option<(&NetEaseSongItem, String, u8)> = None;
        for song in &songs {
            let artist_joined = song
                .artists
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let score = score_metadata_match(
                track,
                Some(&song.name),
                Some(&artist_joined),
                song.duration,
                self.config.duration_tolerance_ms,
            );
            if score == 0 {
                continue;
            }
            if best.as_ref().is_none_or(|b| score > b.2) {
                best = Some((song, artist_joined, score));
            }
        }

        let (song, artist_joined, _) = best?;
        let lyric_url = format!("{base}/api/song/lyric");
        let lyr_resp = self
            .http
            .get(&lyric_url)
            .header(USER_AGENT, &self.config.user_agent)
            .header(REFERER, "https://music.163.com/")
            .query(&[
                ("id", song.id.to_string()),
                ("lv", "1".to_owned()),
                ("yv", "1".to_owned()),
                ("tv", "-1".to_owned()),
            ])
            .send()
            .await
            .ok()?;

        if !lyr_resp.status().is_success() {
            return None;
        }

        let lyr_payload: NetEaseLyricResp = lyr_resp.json().await.ok()?;
        let dur_opt = non_zero_u64(track.duration_ms);

        // Prefer YRC word-synced > LRC line-synced.
        let parsed = lyr_payload
            .yrc
            .and_then(|y| y.lyric)
            .and_then(|raw| parse_netease_yrc(&raw, dur_opt))
            .or_else(|| {
                lyr_payload
                    .lrc
                    .and_then(|l| l.lyric)
                    .and_then(|raw| parse_lrc_or_elrc(&raw, dur_opt))
            })?;

        if check_candidate_guard(track, Some(&song.name), Some(&artist_joined), &parsed.plain)
            .is_some()
        {
            return None;
        }

        Some(ProviderCandidate {
            provider: OnlineProvider::NetEase,
            parsed,
            attribution: Some(LyricsAttribution {
                provider_name: "NetEase Cloud Music".to_owned(),
                provider_url: None,
                submitter_name: None,
                submitter_url: None,
            }),
        })
    }
}

// ============================================================================
// Strict Quality-Tier Selection & Spotify Input Conversion
// ============================================================================

/// Selects script-appropriate regional Apple Music / iTunes storefront `country` codes to retry
/// when the default US search returns no strict title+artist+duration (`±2s`) match.
#[must_use]
pub fn itunes_fallback_countries(track: &TrackMetadata) -> Vec<&'static str> {
    let combined = format!(
        "{} {} {}",
        track.track_name, track.artist_name, track.album_name
    );

    // Check explicit non-Latin scripts in title first, then combined metadata.
    let title_script = detect_primary_script(&track.track_name);
    let artist_script = detect_primary_script(&track.artist_name);
    let primary = if !matches!(
        title_script,
        TokenScript::Latin | TokenScript::Numeric | TokenScript::Punctuation | TokenScript::Other
    ) {
        title_script
    } else if !matches!(
        artist_script,
        TokenScript::Latin | TokenScript::Numeric | TokenScript::Punctuation | TokenScript::Other
    ) {
        artist_script
    } else {
        detect_primary_script(&combined)
    };

    match primary {
        TokenScript::Cyrillic => {
            let has_ukrainian = combined
                .chars()
                .any(|c| matches!(c, 'є' | 'і' | 'ї' | 'ґ' | 'Є' | 'І' | 'Ї' | 'Ґ'));
            if has_ukrainian {
                vec!["UA", "RU", "KZ"]
            } else {
                vec!["RU", "KZ"]
            }
        }
        TokenScript::Japanese => vec!["JP"],
        TokenScript::Korean => vec!["KR"],
        TokenScript::Chinese => vec!["TW", "HK"],
        TokenScript::Arabic => vec!["AE", "SA"],
        TokenScript::Hebrew => vec!["IL"],
        TokenScript::Greek => vec!["GR"],
        TokenScript::Thai => vec!["TH"],
        TokenScript::Indic => vec!["IN"],
        _ => {
            // Latin / European / Spanish / Polish / German / French diacritic hints.
            let has_polish = combined.chars().any(|c| {
                matches!(
                    c,
                    'ą' | 'ć'
                        | 'ę'
                        | 'ł'
                        | 'ń'
                        | 'ś'
                        | 'ź'
                        | 'ż'
                        | 'Ą'
                        | 'Ć'
                        | 'Ę'
                        | 'Ł'
                        | 'Ń'
                        | 'Ś'
                        | 'Ź'
                        | 'Ż'
                )
            });
            if has_polish {
                return vec!["PL", "GB", "DE"];
            }

            let has_spanish_distinct = combined
                .chars()
                .any(|c| matches!(c, 'ñ' | 'Ñ' | '¿' | '¡'));
            if has_spanish_distinct {
                return vec!["ES", "MX"];
            }

            let has_portuguese_distinct = combined
                .chars()
                .any(|c| matches!(c, 'ã' | 'õ' | 'Ã' | 'Õ'));
            if has_portuguese_distinct {
                return vec!["BR", "PT"];
            }

            let has_german_distinct = combined
                .chars()
                .any(|c| matches!(c, 'ß' | 'ä' | 'ö' | 'ü' | 'Ä' | 'Ö' | 'Ü'));
            if has_german_distinct {
                return vec!["DE", "GB"];
            }

            let has_turkish_distinct = combined
                .chars()
                .any(|c| matches!(c, 'ğ' | 'ş' | 'ı' | 'İ' | 'Ğ' | 'Ş'));
            if has_turkish_distinct {
                return vec!["TR", "DE"];
            }

            let has_spanish_accent = combined.chars().any(|c| {
                matches!(
                    c,
                    'á' | 'é' | 'í' | 'ó' | 'ú' | 'Á' | 'É' | 'Í' | 'Ó' | 'Ú'
                )
            });
            if has_spanish_accent {
                return vec!["ES", "MX", "PL"];
            }

            // General Latin indie fallback (UK / Germany / Poland).
            vec!["GB", "DE", "PL"]
        }
    }
}

/// Normalizes and filters a single candidate before quality-tier selection:
/// - Rejects any candidate flagged `instrumental: true` so a bad provider entry NEVER wins over
///   real lyrics or terminates the cascade.
/// - Treats `lines.is_empty()` as NOT a valid synced document: downgrades to `Static` if non-empty
///   `plain` text exists, or discards completely if both `lines` and `plain` are empty.
fn normalize_candidate_for_selection(mut cand: ProviderCandidate) -> Option<ProviderCandidate> {
    if cand.parsed.instrumental {
        return None;
    }

    if cand.parsed.quality.is_synced() && cand.parsed.lines.is_empty() {
        if cand.parsed.plain.trim().is_empty() {
            return None;
        }
        cand.parsed.quality = LyricsQualityTier::Static;
    }

    if cand.parsed.quality == LyricsQualityTier::Static && cand.parsed.plain.trim().is_empty() {
        return None;
    }

    Some(cand)
}

/// Selects the highest-quality lyrics candidate strictly enforcing:
/// 1. Invalid empty / `instrumental: true` candidates are NEVER allowed to win.
/// 2. Empty `lines: []` is NEVER treated as `LineSynced` or `WordSynced`.
/// 3. Quality tier: **`WordSynced` > `LineSynced` > `Static`**.
/// 4. Tie-breaker within `WordSynced` / `LineSynced`:
///    `LocalCache > lrc.red > Apple Music > Unison > Better Lyrics > Spotify > LRCLIB > NetEase > KuGou`.
/// 5. Tie-breaker within `Static` (when ALL candidates are plain text):
///    `Spotify UNSYNCED > Apple Music > lrc.red > Unison > Better Lyrics > LRCLIB > NetEase > KuGou`.
#[must_use]
pub fn select_best_candidate(candidates: Vec<ProviderCandidate>) -> Option<ProviderCandidate> {
    candidates
        .into_iter()
        .filter_map(normalize_candidate_for_selection)
        .max_by(|a, b| {
            let tier_cmp = a.parsed.quality.cmp(&b.parsed.quality);
            if tier_cmp != std::cmp::Ordering::Equal {
                return tier_cmp;
            }
            // Lower rank number = higher priority -> reverse ordering for `max_by`.
            let rank_a = if a.parsed.quality.is_synced() {
                a.provider.synced_priority_rank()
            } else {
                a.provider.static_priority_rank()
            };
            let rank_b = if b.parsed.quality.is_synced() {
                b.provider.synced_priority_rank()
            } else {
                b.provider.static_priority_rank()
            };
            rank_b.cmp(&rank_a)
        })
}

/// Converts a parsed Spotify `color-lyrics` payload forwarded from `spicetify-app` into a
/// [`ProviderCandidate`] participating in the unified quality-tier selection.
#[must_use]
pub fn parse_spotify_input(
    input: &SpotifyLyricsInput,
    duration_ms: u64,
) -> Option<ProviderCandidate> {
    let sync_upper = input.sync_type.trim().to_ascii_uppercase();
    let attribution = Some(LyricsAttribution {
        provider_name: "Spotify".to_owned(),
        provider_url: None,
        submitter_name: None,
        submitter_url: None,
    });

    if !input.lines.is_empty() && sync_upper != "UNSYNCED" {
        let finalized = finalize_synced_lines(input.lines.clone(), non_zero_u64(duration_ms));
        if !finalized.is_empty() {
            let has_words = finalized.iter().any(|l| !l.words.is_empty());
            let quality = if has_words
                || matches!(sync_upper.as_str(), "WORD_SYNCED" | "SYLLABLE_SYNCED")
            {
                if has_words {
                    LyricsQualityTier::WordSynced
                } else {
                    LyricsQualityTier::LineSynced
                }
            } else {
                LyricsQualityTier::LineSynced
            };
            let plain = input
                .plain_text
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| {
                    finalized
                        .iter()
                        .map(|l| l.text.as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                });
            return Some(ProviderCandidate {
                provider: OnlineProvider::Spotify,
                parsed: ParsedLyrics {
                    quality,
                    lines: finalized,
                    plain,
                    language: None,
                    offset_ms: 0,
                    instrumental: false,
                },
                attribution,
            });
        }
    }

    let plain = input
        .plain_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            let joined = input
                .lines
                .iter()
                .map(|l| l.text.trim())
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            (!joined.is_empty()).then_some(joined)
        })?;

    Some(ProviderCandidate {
        provider: OnlineProvider::Spotify,
        parsed: ParsedLyrics {
            quality: LyricsQualityTier::Static,
            lines: Vec::new(),
            plain,
            language: None,
            offset_ms: 0,
            instrumental: false,
        },
        attribution,
    })
}

// ============================================================================
// Strict Metadata Verification Helpers
// ============================================================================

/// Scores a provider candidate's metadata against `track` (`0` = rejected, `1..=100` = match quality).
///
/// Enforces:
/// - Normalized title match (exact, core-without-edition-suffix, or high token overlap `>= 0.65`)
/// - Normalized artist match (exact, primary artist match, or shared credited artist)
/// - Strict duration tolerance (`<= duration_tolerance_ms` whenever both durations are `> 0`)
#[must_use]
pub fn score_metadata_match(
    track: &TrackMetadata,
    cand_title: Option<&str>,
    cand_artist: Option<&str>,
    cand_duration_ms: Option<u64>,
    duration_tolerance_ms: u64,
) -> u8 {
    // 1. Strict duration guard when both sides report duration > 0.
    let dur_bonus = match cand_duration_ms {
        Some(cand_ms) if cand_ms > 0 && track.duration_ms > 0 => {
            let delta = cand_ms.abs_diff(track.duration_ms);
            if delta > duration_tolerance_ms {
                return 0;
            }
            if delta <= 1_000 { 20 } else { 10 }
        }
        _ => 5,
    };

    let track_title = normalize_meta_key(&track.track_name);
    let track_core = strip_edition_suffix(&track_title);
    let track_artist = normalize_meta_key(&track.artist_name);

    let c_title = cand_title.map(normalize_meta_key).unwrap_or_default();
    let c_core = strip_edition_suffix(&c_title);
    let c_artist = cand_artist.map(normalize_meta_key).unwrap_or_default();

    if c_title.is_empty() || track_title.is_empty() {
        return 0;
    }

    let title_score: u8 = if c_title == track_title {
        45
    } else if !c_core.is_empty() && c_core == track_core {
        40
    } else if !c_core.is_empty()
        && !track_core.is_empty()
        && (token_overlap(&track_core, &c_core) >= 0.65
            || (track_core.chars().count() >= 4
                && c_core.chars().count() >= 4
                && (c_core.contains(&track_core) || track_core.contains(&c_core))))
    {
        25
    } else {
        return 0;
    };

    if c_artist.is_empty() || track_artist.is_empty() {
        return 0;
    }

    let track_artists = split_artists(&track_artist);
    let cand_artists = split_artists(&c_artist);

    let artist_score: u8 = if c_artist == track_artist {
        35
    } else if track_artists
        .iter()
        .any(|ta| cand_artists.iter().any(|ca| ca == ta))
    {
        30
    } else if track_artists.iter().any(|ta| {
        ta.chars().count() >= 2
            && cand_artists
                .iter()
                .any(|ca| ca.chars().count() >= 2 && (ca.contains(ta) || ta.contains(ca)))
    }) {
        20
    } else {
        return 0;
    };

    title_score.saturating_add(artist_score).saturating_add(dur_bonus)
}

fn verify_optional_metadata(
    track: &TrackMetadata,
    cand_title: Option<&str>,
    cand_artist: Option<&str>,
    cand_duration_ms: Option<u64>,
    duration_tolerance_ms: u64,
) -> bool {
    if let Some(cand_ms) = cand_duration_ms
        && cand_ms > 0
        && track.duration_ms > 0
        && cand_ms.abs_diff(track.duration_ms) > duration_tolerance_ms
    {
        return false;
    }

    if cand_title.is_some() && cand_artist.is_some() {
        return score_metadata_match(
            track,
            cand_title,
            cand_artist,
            cand_duration_ms,
            duration_tolerance_ms,
        ) > 0;
    }

    if let Some(t) = cand_title {
        let track_core = strip_edition_suffix(&normalize_meta_key(&track.track_name));
        let cand_core = strip_edition_suffix(&normalize_meta_key(t));
        if !track_core.is_empty()
            && !cand_core.is_empty()
            && cand_core != track_core
            && token_overlap(&track_core, &cand_core) < 0.5
            && !cand_core.contains(&track_core)
            && !track_core.contains(&cand_core)
        {
            return false;
        }
    }

    true
}

fn normalize_meta_key(s: &str) -> String {
    let lowered = s
        .to_lowercase()
        .replace(['’', '‘', 'ʼ'], "'")
        .replace('ё', "е");
    let mut out = String::with_capacity(lowered.len());
    let mut prev_space = true;
    for ch in lowered.chars() {
        if ch.is_alphanumeric() || ch == '\'' || ch == '-' || ch == '(' || ch == ')' || ch == '[' || ch == ']' {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_owned()
}

fn strip_edition_suffix(norm: &str) -> String {
    let mut cur = norm.trim().to_owned();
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
                "feat",
                "ft",
                "live",
                "deluxe",
                "explicit",
                "clean",
                "bonus",
                "mono",
                "stereo",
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

fn split_artists(norm: &str) -> Vec<String> {
    let replaced = norm
        .replace(" feat ", ",")
        .replace(" ft ", ",")
        .replace(" & ", ",")
        .replace(" x ", ",")
        .replace([';', '/', '、'], ",");
    replaced
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn token_overlap(a: &str, b: &str) -> f32 {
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

fn extract_spotify_track_id(uri: &str) -> Option<&str> {
    let rest = uri.strip_prefix(SPOTIFY_TRACK_URI_PREFIX)?;
    let id = rest.split(['?', '#']).next().unwrap_or(rest);
    if id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        Some(id)
    } else {
        None
    }
}

fn non_zero_u64(v: u64) -> Option<u64> {
    (v > 0).then_some(v)
}

// ============================================================================
// Provider Wire Deserialization DTOs
// ============================================================================

#[derive(Debug, Deserialize)]
struct ItunesSearchResponse {
    #[serde(default)]
    results: Vec<ItunesTrack>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ItunesTrack {
    track_id: Option<u64>,
    track_name: Option<String>,
    artist_name: Option<String>,
    track_time_millis: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct KuGouSearchResponse {
    data: Option<KuGouSearchData>,
}

#[derive(Debug, Deserialize)]
struct KuGouSearchData {
    #[serde(default)]
    info: Vec<KuGouSong>,
}

#[derive(Debug, Deserialize)]
struct KuGouSong {
    #[serde(default)]
    songname: String,
    #[serde(default)]
    singername: String,
    duration: Option<u64>,
    #[serde(default)]
    hash: String,
}

#[derive(Debug, Deserialize)]
struct KuGouLyricSearchResponse {
    #[serde(default)]
    candidates: Vec<KuGouCandidate>,
}

#[derive(Debug, Deserialize)]
struct KuGouCandidate {
    #[serde(default)]
    id: String,
    #[serde(default)]
    accesskey: String,
    #[serde(default)]
    duration: u64,
}

#[derive(Debug, Deserialize)]
struct KuGouDownloadResponse {
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NetEaseSearchResp {
    result: Option<NetEaseSearchRes>,
}

#[derive(Debug, Deserialize)]
struct NetEaseSearchRes {
    songs: Option<Vec<NetEaseSongItem>>,
}

#[derive(Debug, Deserialize)]
struct NetEaseSongItem {
    id: u64,
    name: String,
    #[serde(default)]
    artists: Vec<NetEaseArtistItem>,
    duration: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct NetEaseArtistItem {
    name: String,
}

#[derive(Debug, Deserialize)]
struct NetEaseLyricResp {
    yrc: Option<NetEaseLrcText>,
    lrc: Option<NetEaseLrcText>,
}

#[derive(Debug, Deserialize)]
struct NetEaseLrcText {
    lyric: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyricsync_core::SyncedWord;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sample_track(title: &str, artist: &str, duration_ms: u64) -> TrackMetadata {
        TrackMetadata {
            spotify_uri: "spotify:track:4uLU6hMCjMI75M1A2tKUQC".to_owned(),
            track_name: title.to_owned(),
            artist_name: artist.to_owned(),
            album_name: "Album".to_owned(),
            duration_ms,
            is_local: false,
        }
    }

    fn make_candidate(provider: OnlineProvider, quality: LyricsQualityTier) -> ProviderCandidate {
        let lines = match quality {
            LyricsQualityTier::WordSynced => vec![SyncedLine {
                start_ms: 1_000,
                end_ms: 2_500,
                text: "Hello world".to_owned(),
                words: vec![
                    SyncedWord {
                        text: "Hello ".to_owned(),
                        start_ms: 1_000,
                        end_ms: 1_700,
                        confidence: 1.0,
                    },
                    SyncedWord {
                        text: "world".to_owned(),
                        start_ms: 1_700,
                        end_ms: 2_500,
                        confidence: 1.0,
                    },
                ],
            }],
            LyricsQualityTier::LineSynced => vec![SyncedLine {
                start_ms: 1_000,
                end_ms: 2_500,
                text: "Hello world".to_owned(),
                words: Vec::new(),
            }],
            LyricsQualityTier::Static => Vec::new(),
        };
        ProviderCandidate {
            provider,
            parsed: ParsedLyrics {
                quality,
                lines,
                plain: "Hello world".to_owned(),
                language: None,
                offset_ms: 0,
                instrumental: false,
            },
            attribution: None,
        }
    }

    async fn spawn_mock_http<F>(handler: F) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)
    where
        F: Fn(&str, &str) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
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
                    let mut buf = vec![0u8; 8192];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    hits_inner.fetch_add(1, Ordering::SeqCst);
                    let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let first_line = req.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                    let (status, extra_headers, body) = handler_inner(path, &req);
                    let reason = match status {
                        200 => "OK",
                        304 => "Not Modified",
                        401 => "Unauthorized",
                        404 => "Not Found",
                        429 => "Too Many Requests",
                        503 => "Service Unavailable",
                        _ => "Error",
                    };
                    let mut header_str = String::new();
                    for (k, v) in extra_headers {
                        header_str.push_str(&format!("{k}: {v}\r\n"));
                    }
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\n{header_str}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        (format!("http://{addr}"), hits, task)
    }

    #[test]
    fn quality_tier_selection_strictly_prefers_word_over_line_over_static_and_breaks_ties() {
        // 1. WordSynced from KuGou MUST beat LineSynced from lrc.red & Spotify!
        let winner = select_best_candidate(vec![
            make_candidate(OnlineProvider::Spotify, LyricsQualityTier::LineSynced),
            make_candidate(OnlineProvider::LrcRed, LyricsQualityTier::LineSynced),
            make_candidate(OnlineProvider::KuGou, LyricsQualityTier::WordSynced),
            make_candidate(OnlineProvider::Unison, LyricsQualityTier::Static),
        ])
        .unwrap();
        assert_eq!(winner.provider, OnlineProvider::KuGou);
        assert_eq!(winner.parsed.quality, LyricsQualityTier::WordSynced);

        // 2. LineSynced from LRCLIB MUST beat Static from Spotify!
        let winner = select_best_candidate(vec![
            make_candidate(OnlineProvider::Spotify, LyricsQualityTier::Static),
            make_candidate(OnlineProvider::Lrclib, LyricsQualityTier::LineSynced),
        ])
        .unwrap();
        assert_eq!(winner.provider, OnlineProvider::Lrclib);
        assert_eq!(winner.parsed.quality, LyricsQualityTier::LineSynced);

        // 3. Ties within WordSynced: LocalCache > lrc.red > AppleMusic > Unison > BetterLyrics > Spotify > LRCLIB
        let winner = select_best_candidate(vec![
            make_candidate(OnlineProvider::Lrclib, LyricsQualityTier::WordSynced),
            make_candidate(OnlineProvider::Unison, LyricsQualityTier::WordSynced),
            make_candidate(OnlineProvider::LrcRed, LyricsQualityTier::WordSynced),
            make_candidate(OnlineProvider::BetterLyrics, LyricsQualityTier::WordSynced),
        ])
        .unwrap();
        assert_eq!(winner.provider, OnlineProvider::LrcRed);

        // 4. Ties within Static: Spotify UNSYNCED wins over lrc.red / Unison / LRCLIB!
        let winner = select_best_candidate(vec![
            make_candidate(OnlineProvider::Lrclib, LyricsQualityTier::Static),
            make_candidate(OnlineProvider::LrcRed, LyricsQualityTier::Static),
            make_candidate(OnlineProvider::Unison, LyricsQualityTier::Static),
            make_candidate(OnlineProvider::Spotify, LyricsQualityTier::Static),
        ])
        .unwrap();
        assert_eq!(winner.provider, OnlineProvider::Spotify);
        assert_eq!(winner.parsed.quality, LyricsQualityTier::Static);
    }

    #[tokio::test]
    async fn lrc_red_sets_mandatory_attribution_and_honors_retry_after_cooldown() {
        let ttml = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div><p begin="0:01.000" end="0:03.000"><span begin="0:01.000" end="0:02.000">Hello</span> <span begin="0:02.000" end="0:03.000">world</span></p></div></body></tt>"#;
        let ttml_owned = ttml.to_owned();

        let (base_url, hits, srv) = spawn_mock_http(move |path, req| {
            assert!(
                req.to_ascii_lowercase().contains("user-agent: lyricsync/"),
                "lrc.red must receive identifying User-Agent"
            );
            if path == "/s/USSM11306169.ttml" {
                (
                    200,
                    vec![("Content-Type".into(), "application/ttml+xml".into())],
                    ttml_owned.clone(),
                )
            } else if path == "/s/RATE99999999.ttml" {
                (
                    429,
                    vec![("Retry-After".into(), "30".into())],
                    "rate limited".to_owned(),
                )
            } else {
                (404, vec![], String::new())
            }
        })
        .await;

        let mut cfg = MultiProviderConfig::disabled();
        cfg.lrc_red_base_url = Some(base_url);
        let resolver = MultiProviderResolver::with_config(None, cfg).unwrap();
        let track = sample_track("Hello World", "Artist", 180_000);

        let resolved = resolver
            .resolve_online_lyrics(&track, Some("USSM11306169"), None)
            .await
            .expect("lrc.red should resolve ISRC TTML");
        assert_eq!(resolved.winner.provider, OnlineProvider::LrcRed);
        assert_eq!(resolved.winner.parsed.quality, LyricsQualityTier::WordSynced);
        assert_eq!(
            resolved.winner.attribution,
            Some(LyricsAttribution {
                provider_name: "lrc.red".to_owned(),
                provider_url: Some("https://lrc.red".to_owned()),
                submitter_name: None,
                submitter_url: None,
            })
        );

        // Trigger 429 + Retry-After -> next call immediately respects cooldown without hitting server.
        let before = hits.load(Ordering::SeqCst);
        assert!(
            resolver
                .resolve_online_lyrics(&track, Some("RATE99999999"), None)
                .await
                .is_none()
        );
        let after_429 = hits.load(Ordering::SeqCst);
        assert_eq!(after_429, before + 1);

        assert!(
            resolver
                .resolve_online_lyrics(&track, Some("USSM11306169"), None)
                .await
                .is_none()
        );
        assert_eq!(hits.load(Ordering::SeqCst), after_429);
        srv.abort();
    }

    #[tokio::test]
    async fn unison_sets_mandatory_attribution_and_uses_etag_if_none_match_cache() {
        let saw_if_none_match = Arc::new(AtomicUsize::new(0));
        let saw_inm_srv = Arc::clone(&saw_if_none_match);

        let (base_url, _hits, srv) = spawn_mock_http(move |path, req| {
            if !path.starts_with("/lyrics") {
                return (404, vec![], String::new());
            }
            if req.to_ascii_lowercase().contains("if-none-match: \"etag-v1\"") {
                saw_inm_srv.fetch_add(1, Ordering::SeqCst);
                return (304, vec![], String::new());
            }
            let body = serde_json::json!({
                "success": true,
                "data": {
                    "videoId": "Ugr4KKK_SqY",
                    "song": "Explorer",
                    "artist": "Justice",
                    "duration": 240,
                    "format": "ttml",
                    "lyrics": "<tt xmlns=\"http://www.w3.org/ns/ttml\"><body><div><p begin=\"0:01.000\" end=\"0:03.000\"><span begin=\"0:01.000\" end=\"0:02.000\">Into</span> <span begin=\"0:02.000\" end=\"0:03.000\">space</span></p></div></body></tt>",
                    "submitter": {
                        "keyId": "usr_42abc",
                        "displayName": "CuratorAlice"
                    }
                }
            })
            .to_string();
            (
                200,
                vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("ETag".into(), "\"etag-v1\"".into()),
                ],
                body,
            )
        })
        .await;

        let mut cfg = MultiProviderConfig::disabled();
        cfg.unison_base_url = Some(base_url);
        let resolver = MultiProviderResolver::with_config(None, cfg).unwrap();
        let track = sample_track("Explorer", "Justice", 240_000);

        // 1st call: 200 OK with ETag & mandatory attribution
        let first = resolver
            .resolve_online_lyrics(&track, None, None)
            .await
            .expect("Unison should resolve");
        assert_eq!(first.winner.provider, OnlineProvider::Unison);
        assert_eq!(first.winner.parsed.quality, LyricsQualityTier::WordSynced);
        assert_eq!(
            first.winner.attribution,
            Some(LyricsAttribution {
                provider_name: "Lyrics from Unison".to_owned(),
                provider_url: Some("https://unison.betterlyrics.org/song/Ugr4KKK_SqY".to_owned()),
                submitter_name: Some("CuratorAlice".to_owned()),
                submitter_url: Some("https://unison.betterlyrics.org/curator/usr_42abc".to_owned()),
            })
        );

        // 2nd call: sends `If-None-Match: "etag-v1"` -> 304 Not Modified -> serves cached result!
        let second = resolver
            .resolve_online_lyrics(&track, None, None)
            .await
            .expect("Unison 304 should return cached candidate");
        assert_eq!(saw_if_none_match.load(Ordering::SeqCst), 1);
        assert_eq!(second.winner, first.winner);
        srv.abort();
    }

    #[tokio::test]
    async fn better_lyrics_401_on_one_endpoint_does_not_block_other_endpoints() {
        let (base_url, _hits, srv) = spawn_mock_http(|path, _req| {
            if path.starts_with("/getLyrics") {
                (401, vec![], "unauthorized".to_owned())
            } else if path.starts_with("/qq/getLyrics") {
                (429, vec![], "rate limited".to_owned())
            } else if path.starts_with("/kugou/getLyrics") {
                let body = serde_json::json!({
                    "lyrics": "[00:01.00]<00:01.00>Still <00:01.50>alive<00:02.20>"
                })
                .to_string();
                (200, vec![("Content-Type".into(), "application/json".into())], body)
            } else {
                (404, vec![], String::new())
            }
        })
        .await;

        let mut cfg = MultiProviderConfig::disabled();
        cfg.better_lyrics_base_urls = vec![base_url];
        let resolver = MultiProviderResolver::with_config(None, cfg).unwrap();
        let track = sample_track("Still Alive", "Jonathan Coulton", 176_000);

        let resolved = resolver
            .resolve_online_lyrics(&track, None, None)
            .await
            .expect("kugou/getLyrics should succeed despite 401/429 on sibling endpoints");
        assert_eq!(resolved.winner.provider, OnlineProvider::BetterLyrics);
        assert_eq!(resolved.winner.parsed.quality, LyricsQualityTier::WordSynced);
        assert_eq!(
            resolved.winner.attribution.as_ref().map(|a| a.provider_name.as_str()),
            Some("Better Lyrics")
        );
        srv.abort();
    }

    #[tokio::test]
    async fn apple_music_itunes_strict_2s_tolerance_and_paxsenix_word_sync() {
        let (base_url, _hits, srv) = spawn_mock_http(|path, _req| {
            if path.starts_with("/search") {
                let body = serde_json::json!({
                    "results": [
                        {
                            "trackId": 11111,
                            "trackName": "Still Alive",
                            "artistName": "Jonathan Coulton",
                            "trackTimeMillis": 190000 // +14s -> MUST be rejected (> ±2s)
                        },
                        {
                            "trackId": 22222,
                            "trackName": "Still Alive",
                            "artistName": "Jonathan Coulton",
                            "trackTimeMillis": 177500 // +1.5s -> MUST match (<= ±2s)
                        }
                    ]
                })
                .to_string();
                (200, vec![("Content-Type".into(), "application/json".into())], body)
            } else if path.starts_with("/apple-music/lyrics?id=22222") {
                let body = serde_json::json!({
                    "type": "Syllable",
                    "content": [
                        {
                            "timestamp": 1000,
                            "endtime": 3000,
                            "text": [
                                { "text": "This", "timestamp": 1000, "endtime": 1500, "part": false },
                                { "text": "was", "timestamp": 1500, "endtime": 2100, "part": false },
                                { "text": "great", "timestamp": 2100, "endtime": 3000, "part": false }
                            ]
                        }
                    ]
                })
                .to_string();
                (200, vec![("Content-Type".into(), "application/json".into())], body)
            } else {
                (404, vec![], String::new())
            }
        })
        .await;

        let mut cfg = MultiProviderConfig::disabled();
        cfg.itunes_search_base_url = Some(base_url.clone());
        cfg.paxsenix_base_url = Some(base_url);
        let resolver = MultiProviderResolver::with_config(None, cfg).unwrap();
        let track = sample_track("Still Alive", "Jonathan Coulton", 176_000);

        let resolved = resolver
            .resolve_online_lyrics(&track, None, None)
            .await
            .expect("Apple Music + Paxsenix should resolve track 22222");
        assert_eq!(resolved.winner.provider, OnlineProvider::AppleMusic);
        assert_eq!(resolved.winner.parsed.quality, LyricsQualityTier::WordSynced);
        assert_eq!(resolved.winner.parsed.lines[0].text, "This was great");
        srv.abort();
    }

    #[tokio::test]
    async fn netease_yrc_and_kugou_base64_resolve_and_bounded_timeout_keeps_fast_winner() {
        let (fast_url, _hits, fast_srv) = spawn_mock_http(|path, _req| {
            if path.starts_with("/api/search/get") {
                let body = serde_json::json!({
                    "result": {
                        "songs": [{
                            "id": 9876,
                            "name": "Горести",
                            "artists": [{ "name": "sylva" }],
                            "duration": 181000
                        }]
                    }
                })
                .to_string();
                (200, vec![("Content-Type".into(), "application/json".into())], body)
            } else if path.starts_with("/api/song/lyric") {
                let body = serde_json::json!({
                    "yrc": { "lyric": "[1000,2000](1000,900,0)Горести (1900,1100,0)уходят" }
                })
                .to_string();
                (200, vec![("Content-Type".into(), "application/json".into())], body)
            } else {
                (404, vec![], String::new())
            }
        })
        .await;

        // Spawn a hanging mock server to verify bounded total timeout preserves fast winners.
        let hang_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hang_addr = hang_listener.local_addr().unwrap();
        let hang_srv = tokio::spawn(async move {
            while let Ok((_sock, _)) = hang_listener.accept().await {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });

        let mut cfg = MultiProviderConfig::disabled();
        cfg.lrc_red_base_url = Some(format!("http://{hang_addr}"));
        cfg.netease_base_url = Some(fast_url);
        cfg.total_timeout = Duration::from_millis(350);
        cfg.per_provider_timeout = Duration::from_millis(300);

        let resolver = MultiProviderResolver::with_config(None, cfg).unwrap();
        let track = sample_track("Горести", "sylva", 180_000);

        let started = Instant::now();
        let resolved = resolver
            .resolve_online_lyrics(&track, None, None)
            .await
            .expect("fast NetEase YRC should still win even when lrc.red hangs");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(resolved.winner.provider, OnlineProvider::NetEase);
        assert_eq!(resolved.winner.parsed.quality, LyricsQualityTier::WordSynced);
        assert_eq!(resolved.winner.parsed.lines[0].text, "Горести уходят");

        fast_srv.abort();
        hang_srv.abort();
    }

    #[tokio::test]
    async fn instrumental_or_empty_provider_never_blocks_valid_lyrics_or_sets_line_synced() {
        use lyricsync_core::SyncMode;

        // 1. High-priority provider with `instrumental: true` MUST NOT block lower-priority valid lyrics.
        let bad_instrumental = ProviderCandidate {
            provider: OnlineProvider::LrcRed,
            parsed: ParsedLyrics {
                quality: LyricsQualityTier::WordSynced,
                lines: Vec::new(),
                plain: String::new(),
                language: None,
                offset_ms: 0,
                instrumental: true,
            },
            attribution: None,
        };
        let bad_empty_synced = ProviderCandidate {
            provider: OnlineProvider::AppleMusic,
            parsed: ParsedLyrics {
                quality: LyricsQualityTier::LineSynced,
                lines: Vec::new(),
                plain: String::new(),
                language: None,
                offset_ms: 0,
                instrumental: false,
            },
            attribution: None,
        };
        let valid_lrclib = make_candidate(OnlineProvider::Lrclib, LyricsQualityTier::LineSynced);

        let winner = select_best_candidate(vec![
            bad_instrumental.clone(),
            bad_empty_synced.clone(),
            valid_lrclib,
        ])
        .expect("valid provider must win over instrumental/empty candidates");
        assert_eq!(winner.provider, OnlineProvider::Lrclib);
        assert_eq!(winner.parsed.quality, LyricsQualityTier::LineSynced);
        assert!(!winner.parsed.lines.is_empty());

        // 2. Only empty / instrumental candidates -> select_best_candidate returns None.
        assert!(select_best_candidate(vec![bad_instrumental, bad_empty_synced]).is_none());

        // 3. Empty `lines: []` with non-empty `plain` MUST downgrade to Static and NEVER be LineSynced/WordSynced.
        let empty_lines_with_plain = ProviderCandidate {
            provider: OnlineProvider::Spotify,
            parsed: ParsedLyrics {
                quality: LyricsQualityTier::LineSynced,
                lines: Vec::new(),
                plain: "First line\nSecond line".to_owned(),
                language: None,
                offset_ms: 0,
                instrumental: false,
            },
            attribution: None,
        };
        assert_eq!(empty_lines_with_plain.parsed.sync_mode(), SyncMode::Unsynced);

        let downgraded = select_best_candidate(vec![empty_lines_with_plain])
            .expect("plain fallback should survive as Static");
        assert_eq!(downgraded.parsed.quality, LyricsQualityTier::Static);
        let doc = downgraded.into_lyrics_document(sample_track("Song", "Artist", 180_000), 0);
        assert_eq!(doc.sync_mode, SyncMode::Unsynced);
        assert!(doc.lines.is_empty());
        assert!(!doc.instrumental);

        // 4. End-to-end: LRCLIB returning `instrumental: true` on /api/get MUST NOT block NetEase lyrics!
        let (mock_url, _hits, srv) = spawn_mock_http(|path, _req| {
            if path.starts_with("/api/get") {
                let body = serde_json::json!({
                    "id": 999,
                    "trackName": "Не забывай",
                    "artistName": "Venst",
                    "duration": 182.0,
                    "instrumental": true,
                    "plainLyrics": null,
                    "syncedLyrics": null
                })
                .to_string();
                (200, vec![("Content-Type".into(), "application/json".into())], body)
            } else if path.starts_with("/api/search?") && !path.contains("/get") {
                (200, vec![("Content-Type".into(), "application/json".into())], "[]".to_owned())
            } else if path.starts_with("/api/search/get") {
                let body = serde_json::json!({
                    "result": {
                        "songs": [{
                            "id": 5511,
                            "name": "Не забывай",
                            "artists": [{ "name": "Venst" }],
                            "duration": 182000
                        }]
                    }
                })
                .to_string();
                (200, vec![("Content-Type".into(), "application/json".into())], body)
            } else if path.starts_with("/api/song/lyric") {
                let body = serde_json::json!({
                    "lrc": { "lyric": "[00:05.00]Не забывай меня\n[00:10.00]Сквозь города" }
                })
                .to_string();
                (200, vec![("Content-Type".into(), "application/json".into())], body)
            } else {
                (404, vec![], String::new())
            }
        })
        .await;

        let lrclib = LrclibClient::with_base_url(mock_url.clone(), DEFAULT_USER_AGENT).unwrap();
        let mut cfg = MultiProviderConfig::disabled();
        cfg.netease_base_url = Some(mock_url);
        let resolver = MultiProviderResolver::with_config(Some(lrclib), cfg).unwrap();

        let track = sample_track("Не забывай", "Venst", 182_000);
        let resolved = resolver
            .resolve_online_lyrics(&track, None, None)
            .await
            .expect("bad LRCLIB instrumental flag must never block NetEase synced lyrics");
        assert_eq!(resolved.winner.provider, OnlineProvider::NetEase);
        assert_eq!(resolved.winner.parsed.quality, LyricsQualityTier::LineSynced);
        assert_eq!(resolved.winner.parsed.lines.len(), 2);
        assert!(!resolved.winner.parsed.instrumental);

        srv.abort();
    }

    #[tokio::test]
    async fn apple_music_itunes_retries_regional_storefronts_for_cyrillic_and_non_us_scripts() {
        // 1. Verify script-appropriate regional storefront mapping.
        assert_eq!(
            itunes_fallback_countries(&sample_track("Не забывай", "Venst", 182_000)),
            vec!["RU", "KZ"]
        );
        assert_eq!(
            itunes_fallback_countries(&sample_track("Żółć", "Artysta", 180_000)),
            vec!["PL", "GB", "DE"]
        );
        assert_eq!(
            itunes_fallback_countries(&sample_track("夜に駆ける", "YOASOBI", 261_000)),
            vec!["JP"]
        );
        assert_eq!(
            itunes_fallback_countries(&sample_track("봄날", "BTS", 274_000)),
            vec!["KR"]
        );
        assert_eq!(
            itunes_fallback_countries(&sample_track("晴天", "周杰伦", 269_000)),
            vec!["TW", "HK"]
        );
        assert_eq!(
            itunes_fallback_countries(&sample_track("Mañana Será Bonito", "Karol G", 210_000)),
            vec!["ES", "MX"]
        );

        // 2. End-to-end HTTP test: US default search returns empty -> retries `country=RU` -> resolves Apple Music!
        let seen_paths: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_srv = Arc::clone(&seen_paths);

        let (base_url, _hits, srv) = spawn_mock_http(move |path, _req| {
            seen_srv.lock().unwrap().push(path.to_owned());
            if path.starts_with("/search") {
                if path.contains("country=RU") {
                    let body = serde_json::json!({
                        "results": [
                            {
                                "trackId": 777888,
                                "trackName": "Не забывай",
                                "artistName": "Venst",
                                "trackTimeMillis": 181500
                            }
                        ]
                    })
                    .to_string();
                    (200, vec![("Content-Type".into(), "application/json".into())], body)
                } else {
                    (
                        200,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"results":[]}"#.to_owned(),
                    )
                }
            } else if path.starts_with("/apple-music/lyrics?id=777888") {
                let body = serde_json::json!({
                    "type": "Syllable",
                    "content": [
                        {
                            "timestamp": 1000,
                            "endtime": 3500,
                            "text": [
                                { "text": "Не", "timestamp": 1000, "endtime": 1600, "part": false },
                                { "text": "забывай", "timestamp": 1600, "endtime": 3500, "part": false }
                            ]
                        }
                    ]
                })
                .to_string();
                (200, vec![("Content-Type".into(), "application/json".into())], body)
            } else {
                (404, vec![], String::new())
            }
        })
        .await;

        let mut cfg = MultiProviderConfig::disabled();
        cfg.itunes_search_base_url = Some(base_url.clone());
        cfg.paxsenix_base_url = Some(base_url);
        let resolver = MultiProviderResolver::with_config(None, cfg).unwrap();

        let track = sample_track("Не забывай", "Venst", 182_000);
        let resolved = resolver
            .resolve_online_lyrics(&track, None, None)
            .await
            .expect("Cyrillic track must resolve via RU regional iTunes storefront fallback");
        assert_eq!(resolved.winner.provider, OnlineProvider::AppleMusic);
        assert_eq!(resolved.winner.parsed.quality, LyricsQualityTier::WordSynced);
        assert_eq!(resolved.winner.parsed.lines[0].text, "Не забывай");

        let paths = seen_paths.lock().unwrap().clone();
        assert!(
            paths.iter().any(|p| p.starts_with("/search") && !p.contains("country=")),
            "must try default storefront first: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.starts_with("/search") && p.contains("country=RU")),
            "must retry with country=RU for Cyrillic tracks: {paths:?}"
        );
        assert!(
            paths.iter().any(|p| p.starts_with("/apple-music/lyrics?id=777888")),
            "must fetch Paxsenix Apple Music lyrics for regional trackId: {paths:?}"
        );

        let doc = resolved.winner.into_lyrics_document(track, 0);
        assert_eq!(doc.source_label.as_deref(), Some("Apple Music"));

        srv.abort();
    }
}
