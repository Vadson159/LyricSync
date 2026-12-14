//! Shared domain types, protocol constants, self-cleaning SQLite cache, Lyricsfile Draft 1.0 /
//! LRC serialization, and LRCLIB client + native PoW + 5-factor confidence gate for LyricSync.

pub mod cache;
pub mod lrclib;
pub mod lyricsfile;
pub mod models;
pub mod update;

/// Default loopback host bound exclusively by the local LyricSync agent.
pub const LOOPBACK_HOST: &str = "127.0.0.1";

/// Inclusive loopback port range probed by the Spicetify client and local agent.
pub const PORT_RANGE: std::ops::RangeInclusive<u16> = 47821..=47825;

/// HTTP authentication header carrying the per-installation 256-bit hex token.
pub const TOKEN_HEADER: &str = "X-LyricSync-Token";

pub use cache::{
    AssetCleanupReport, CacheDb, CacheError, CachedLyrics, CachedTranslation, CleanupReport,
    DEFAULT_MAX_CACHE_BYTES, DEFAULT_MAX_TRANSLATIONS_CACHE_BYTES,
    DEFAULT_STALE_ASSET_MAX_AGE_DAYS, NewLyricsCacheEntry, NewTranslationCacheEntry,
    OrphanSweepReport, POST_PUBLISH_PURGE_SECS, cleanup_stale_assets, cleanup_stale_assets_at,
    compute_lines_hash, record_asset_use, record_asset_use_at, sweep_orphan_downloads,
};
pub use lrclib::{
    ChallengeResponse, ConfidenceGateConfig, ConfidenceGateDecision, ConfidenceGateInput,
    CtcVocalMetrics, DEFAULT_LRCLIB_BASE_URL, DEFAULT_USER_AGENT, FormattedLrclibQuery,
    GateRejectionReason, LrclibClient, LrclibError, LrclibRecord, POW_CHALLENGE_TTL, PowSolution,
    PublishBlockReason, PublishPayload, PublishReceipt, PublishSafetyStatus,
    REQUEST_CHALLENGE_TIMEOUT, StructuralAnomaly, format_provider_lrclib_metadata,
    should_auto_publish, should_auto_publish_with_config, solve_pow, solve_pow_with_ttl,
    verify_pow,
};
pub use lyricsfile::{
    LYRICSFILE_VERSION, LyricsfileDocument, LyricsfileError, LyricsfileLine, LyricsfileMetadata,
    LyricsfileWord, format_lrc_timestamp, is_spaceless_script_char, normalize_word_texts,
    parse_lyricsfile_yaml, to_lrc, to_lrc_with_metadata, to_lyricsfile_yaml,
};
pub use models::{
    APP_DIR_NAME, LrclibPublishStatus, LyricsAttribution, LyricsDocument, LyricsSource,
    ParseSyncModeError, RuntimePathError, RuntimePaths, SPOTIFY_LOCAL_URI_PREFIX,
    SPOTIFY_TRACK_URI_PREFIX, SyncJobStatus, SyncMode, SyncedLine, SyncedWord, TrackMetadata,
    has_explicit_instrumental_tag,
};
pub use update::{
    GITHUB_REPO, RELEASE_PUBLIC_KEY_B64, UPDATE_URL_ENV_VAR, UpdateAvailableInfo, UpdateError,
    UpdateManifest, UpdateStatus, default_update_manifest_url, is_allowed_download_url,
    is_newer_version, is_update_available, is_update_available_for_current, is_valid_sha256_hex,
    normalize_version_display, parse_and_validate_manifest, parse_semver,
    resolve_update_manifest_url, resolve_update_manifest_url_from, sha256_hex_bytes,
    sha256_hex_file, validate_manifest, verify_manifest_signature, verify_sha256_bytes,
    verify_sha256_file,
};
