//! Self-cleaning SQLite cache (`lyrics_cache` + `translations_cache` + persistent `track_offsets`)
//! and asset sweepers.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::models::SyncMode;

/// Strict default byte quota enforced on `lyrics_cache` (15 MiB).
pub const DEFAULT_MAX_CACHE_BYTES: u64 = 15 * 1024 * 1024;

/// Strict default byte quota enforced on `translations_cache` (5 MiB).
pub const DEFAULT_MAX_TRANSLATIONS_CACHE_BYTES: u64 = 5 * 1024 * 1024;

/// Age threshold (48 hours) after which LRCLIB-published `lyrics_cache` rows are purged.
pub const POST_PUBLISH_PURGE_SECS: i64 = 48 * 60 * 60;

/// Default maximum inactivity window in days for optional cached assets (`htdemucs`, lazy CJK dicts).
pub const DEFAULT_STALE_ASSET_MAX_AGE_DAYS: u64 = 30;

/// Filename inside `cache_dir` storing last-used Unix timestamps for optional cached assets.
pub const ASSET_USAGE_MANIFEST: &str = "asset_usage.json";

/// Errors returned by SQLite cache operations and asset maintenance helpers.
#[derive(Debug, Error)]
pub enum CacheError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("filesystem error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid sync_mode stored in cache: {0}")]
    InvalidSyncMode(String),

    #[error("failed to parse or serialize asset usage metadata: {0}")]
    AssetMetadata(#[from] serde_json::Error),

    #[error("relative asset path escapes cache directory: {0:?}")]
    InvalidAssetPath(PathBuf),
}

/// Input payload inserted or updated in the `lyrics_cache` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewLyricsCacheEntry {
    pub spotify_uri: String,
    pub lyricsfile_yaml: String,
    pub lrc_text: String,
    pub sync_mode: SyncMode,
    pub published_to_lrclib: bool,
    pub published_at: Option<i64>,
}

impl NewLyricsCacheEntry {
    /// Computes the logical UTF-8 payload byte size accounted toward the 15 MB cache quota.
    #[must_use]
    pub fn computed_size_bytes(&self) -> u64 {
        (self.spotify_uri.len()
            + self.lyricsfile_yaml.len()
            + self.lrc_text.len()
            + self.sync_mode.as_str().len()) as u64
    }
}

/// A row retrieved from the `lyrics_cache` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedLyrics {
    pub spotify_uri: String,
    pub lyricsfile_yaml: String,
    pub lrc_text: String,
    pub sync_mode: SyncMode,
    pub published_to_lrclib: bool,
    pub published_at: Option<i64>,
    pub size_bytes: u64,
    pub last_accessed_at: i64,
}

/// Input payload inserted or updated in the `translations_cache` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTranslationCacheEntry {
    pub spotify_uri: String,
    pub target_lang: String,
    pub lines_hash: String,
    pub translated_lines_json: String,
    pub model_used: String,
}

impl NewTranslationCacheEntry {
    /// Computes the logical UTF-8 payload byte size accounted toward the 5 MiB translations quota.
    #[must_use]
    pub fn computed_size_bytes(&self) -> u64 {
        (self.spotify_uri.len()
            + self.target_lang.len()
            + self.lines_hash.len()
            + self.translated_lines_json.len()
            + self.model_used.len()) as u64
    }
}

/// A row retrieved from the `translations_cache` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedTranslation {
    pub spotify_uri: String,
    pub target_lang: String,
    pub lines_hash: String,
    pub translated_lines_json: String,
    pub model_used: String,
    pub size_bytes: u64,
    pub last_accessed_at: i64,
}

/// Computes a deterministic, collision-free SHA-256 hex digest over an ordered slice of lyric lines.
///
/// Length-prefixing each line ensures `["a\nb"]` and `["a", "b"]` never collide.
#[must_use]
pub fn compute_lines_hash(lines: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((lines.len() as u64).to_le_bytes());
    for line in lines {
        hasher.update((line.len() as u64).to_le_bytes());
        hasher.update(line.as_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Summary returned by [`CacheDb::run_cleanup`] and [`CacheDb::run_cleanup_at`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupReport {
    /// Number of `lyrics_cache` entries purged after being published to LRCLIB > 48h ago.
    pub purged_published_count: usize,
    /// Bytes freed from `lyrics_cache` by the 48h post-publish purge.
    pub purged_published_bytes: u64,
    /// Number of `lyrics_cache` entries evicted via LRU to satisfy the byte quota.
    pub evicted_lru_count: usize,
    /// Bytes freed from `lyrics_cache` by LRU quota eviction.
    pub evicted_lru_bytes: u64,
    /// Total remaining bytes tracked in `lyrics_cache` after cleanup.
    pub remaining_bytes: u64,
    /// Number of `translations_cache` entries evicted via LRU to satisfy the 5 MiB byte quota.
    pub evicted_translations_lru_count: usize,
    /// Bytes freed from `translations_cache` by LRU quota eviction.
    pub evicted_translations_lru_bytes: u64,
    /// Total remaining bytes tracked in `translations_cache` after cleanup.
    pub remaining_translations_bytes: u64,
    /// Number of SQLite freelist pages reclaimed by `PRAGMA incremental_vacuum;`.
    pub reclaimed_pages: u64,
}

/// Summary returned by [`cleanup_stale_assets`] and [`cleanup_stale_assets_at`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AssetCleanupReport {
    pub removed_assets: Vec<PathBuf>,
    pub freed_bytes: u64,
}

/// Summary returned by [`sweep_orphan_downloads`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrphanSweepReport {
    pub removed_files: Vec<PathBuf>,
    pub freed_bytes: u64,
}

/// Self-cleaning SQLite cache backed by bundled `rusqlite`.
///
/// Uses `PRAGMA auto_vacuum = INCREMENTAL` and `PRAGMA journal_mode = TRUNCATE` so no
/// `-wal`/`-shm` sidecar files are created and `PRAGMA incremental_vacuum` shrinks the
/// database file physically on disk.
pub struct CacheDb {
    conn: Connection,
    max_cache_bytes: u64,
    max_translations_cache_bytes: u64,
}

impl CacheDb {
    /// Opens (or creates) the SQLite cache at `path` with the strict 15 MB lyrics / 5 MB translations quotas.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, CacheError> {
        Self::open_with_quotas(
            path,
            DEFAULT_MAX_CACHE_BYTES,
            DEFAULT_MAX_TRANSLATIONS_CACHE_BYTES,
        )
    }

    /// Opens (or creates) the SQLite cache at `path` with a custom `lyrics_cache` byte quota.
    pub fn open_with_quota(
        path: impl AsRef<Path>,
        max_cache_bytes: u64,
    ) -> Result<Self, CacheError> {
        Self::open_with_quotas(
            path,
            max_cache_bytes,
            DEFAULT_MAX_TRANSLATIONS_CACHE_BYTES,
        )
    }

    /// Opens (or creates) the SQLite cache at `path` with custom byte quotas for both
    /// `lyrics_cache` and `translations_cache`.
    pub fn open_with_quotas(
        path: impl AsRef<Path>,
        max_cache_bytes: u64,
        max_translations_cache_bytes: u64,
    ) -> Result<Self, CacheError> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|source| CacheError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let conn = Connection::open(path)?;
        Self::init_connection(conn, max_cache_bytes, max_translations_cache_bytes)
    }

    /// Opens an in-memory SQLite cache (useful for lightweight unit tests).
    pub fn open_in_memory() -> Result<Self, CacheError> {
        Self::open_in_memory_with_quotas(
            DEFAULT_MAX_CACHE_BYTES,
            DEFAULT_MAX_TRANSLATIONS_CACHE_BYTES,
        )
    }

    /// Opens an in-memory SQLite cache with a custom `lyrics_cache` byte quota.
    pub fn open_in_memory_with_quota(max_cache_bytes: u64) -> Result<Self, CacheError> {
        Self::open_in_memory_with_quotas(max_cache_bytes, DEFAULT_MAX_TRANSLATIONS_CACHE_BYTES)
    }

    /// Opens an in-memory SQLite cache with custom byte quotas for both `lyrics_cache` and
    /// `translations_cache`.
    pub fn open_in_memory_with_quotas(
        max_cache_bytes: u64,
        max_translations_cache_bytes: u64,
    ) -> Result<Self, CacheError> {
        let conn = Connection::open_in_memory()?;
        Self::init_connection(conn, max_cache_bytes, max_translations_cache_bytes)
    }

    fn init_connection(
        conn: Connection,
        max_cache_bytes: u64,
        max_translations_cache_bytes: u64,
    ) -> Result<Self, CacheError> {
        // Set `busy_timeout` FIRST so every subsequent PRAGMA / DDL respects the 5s lock wait.
        conn.pragma_update(None, "busy_timeout", 5000i64)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;

        // Must be set before any table creation on a fresh DB so SQLite writes the
        // incremental auto-vacuum header; skip redundant write PRAGMAs when already active so
        // concurrent CLI invocations do not fight an active daemon connection unnecessarily.
        let current_auto_vacuum: i64 =
            conn.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
        if current_auto_vacuum != 2 {
            conn.pragma_update(None, "auto_vacuum", "INCREMENTAL")?;
        }

        let current_journal_mode: String =
            conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if !current_journal_mode.eq_ignore_ascii_case("truncate") {
            let _journal_mode: String = conn.pragma_update_and_check(
                None,
                "journal_mode",
                "TRUNCATE",
                |row| row.get(0),
            )?;
        }

        // If opening a pre-existing non-empty DB whose header had auto_vacuum = NONE (0),
        // run a one-time VACUUM to activate INCREMENTAL (2).
        let after_auto_vacuum: i64 =
            conn.pragma_query_value(None, "auto_vacuum", |row| row.get(0))?;
        if after_auto_vacuum != 2 {
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;")?;
        }

        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS lyrics_cache (
                spotify_uri         TEXT PRIMARY KEY NOT NULL,
                lyricsfile_yaml     TEXT NOT NULL,
                lrc_text            TEXT NOT NULL,
                sync_mode           TEXT NOT NULL,
                published_to_lrclib INTEGER NOT NULL DEFAULT 0,
                published_at        INTEGER,
                size_bytes          INTEGER NOT NULL,
                last_accessed_at    INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_lyrics_cache_last_accessed
                ON lyrics_cache (last_accessed_at ASC);

            CREATE INDEX IF NOT EXISTS idx_lyrics_cache_published
                ON lyrics_cache (published_to_lrclib, published_at)
                WHERE published_to_lrclib = 1;

            CREATE TABLE IF NOT EXISTS translations_cache (
                spotify_uri           TEXT NOT NULL,
                target_lang           TEXT NOT NULL,
                lines_hash            TEXT NOT NULL,
                translated_lines_json TEXT NOT NULL,
                model_used            TEXT NOT NULL,
                size_bytes            INTEGER NOT NULL,
                last_accessed_at      INTEGER NOT NULL,
                PRIMARY KEY (spotify_uri, target_lang, lines_hash)
            );

            CREATE INDEX IF NOT EXISTS idx_translations_cache_last_accessed
                ON translations_cache (last_accessed_at ASC);

            CREATE TABLE IF NOT EXISTS track_offsets (
                spotify_uri TEXT PRIMARY KEY NOT NULL,
                offset_ms   INTEGER NOT NULL
            );",
        )?;

        Ok(Self {
            conn,
            max_cache_bytes,
            max_translations_cache_bytes,
        })
    }

    /// Returns the configured byte quota for `lyrics_cache`.
    #[must_use]
    pub const fn max_cache_bytes(&self) -> u64 {
        self.max_cache_bytes
    }

    /// Returns the configured byte quota for `translations_cache` (default 5 MiB).
    #[must_use]
    pub const fn max_translations_cache_bytes(&self) -> u64 {
        self.max_translations_cache_bytes
    }

    /// Returns SQLite's active `PRAGMA auto_vacuum` integer (`2` = `INCREMENTAL`).
    pub fn auto_vacuum_mode(&self) -> Result<i64, CacheError> {
        Ok(self
            .conn
            .pragma_query_value(None, "auto_vacuum", |row| row.get(0))?)
    }

    /// Returns SQLite's active `PRAGMA journal_mode` string (e.g. `"truncate"`).
    pub fn journal_mode(&self) -> Result<String, CacheError> {
        Ok(self
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))?)
    }

    /// Returns the current SQLite `PRAGMA freelist_count`.
    pub fn freelist_count(&self) -> Result<u64, CacheError> {
        let count: i64 = self
            .conn
            .pragma_query_value(None, "freelist_count", |row| row.get(0))?;
        Ok(count.max(0) as u64)
    }

    /// Inserts or replaces an entry in `lyrics_cache` using the current wall-clock timestamp.
    pub fn put_lyrics(&self, entry: &NewLyricsCacheEntry) -> Result<(), CacheError> {
        self.put_lyrics_at(entry, unix_now_secs())
    }

    /// Inserts or replaces an entry in `lyrics_cache` with an explicit `last_accessed_at` timestamp.
    pub fn put_lyrics_at(
        &self,
        entry: &NewLyricsCacheEntry,
        now_secs: i64,
    ) -> Result<(), CacheError> {
        let size_bytes = entry.computed_size_bytes() as i64;
        let published_flag: i64 = i64::from(entry.published_to_lrclib);
        let published_at = if entry.published_to_lrclib {
            entry.published_at.or(Some(now_secs))
        } else {
            None
        };

        self.conn.execute(
            "INSERT INTO lyrics_cache (
                spotify_uri,
                lyricsfile_yaml,
                lrc_text,
                sync_mode,
                published_to_lrclib,
                published_at,
                size_bytes,
                last_accessed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(spotify_uri) DO UPDATE SET
                lyricsfile_yaml     = excluded.lyricsfile_yaml,
                lrc_text            = excluded.lrc_text,
                sync_mode           = excluded.sync_mode,
                published_to_lrclib = excluded.published_to_lrclib,
                published_at        = excluded.published_at,
                size_bytes          = excluded.size_bytes,
                last_accessed_at    = excluded.last_accessed_at",
            params![
                entry.spotify_uri,
                entry.lyricsfile_yaml,
                entry.lrc_text,
                entry.sync_mode.as_str(),
                published_flag,
                published_at,
                size_bytes,
                now_secs,
            ],
        )?;
        Ok(())
    }

    /// Fetches a cached lyrics entry by `spotify_uri` and bumps `last_accessed_at` on hit.
    pub fn get_lyrics(&self, spotify_uri: &str) -> Result<Option<CachedLyrics>, CacheError> {
        self.get_lyrics_at(spotify_uri, unix_now_secs())
    }

    /// Fetches a cached lyrics entry by `spotify_uri` and sets `last_accessed_at = now_secs` on hit.
    pub fn get_lyrics_at(
        &self,
        spotify_uri: &str,
        now_secs: i64,
    ) -> Result<Option<CachedLyrics>, CacheError> {
        let row = self
            .conn
            .query_row(
                "SELECT spotify_uri, lyricsfile_yaml, lrc_text, sync_mode,
                        published_to_lrclib, published_at, size_bytes
                 FROM lyrics_cache
                 WHERE spotify_uri = ?1",
                params![spotify_uri],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, i64>(6)?,
                    ))
                },
            )
            .optional()?;

        let Some((
            uri,
            lyricsfile_yaml,
            lrc_text,
            sync_mode_raw,
            published_int,
            published_at,
            size_bytes,
        )) = row
        else {
            return Ok(None);
        };

        let sync_mode = SyncMode::from_str(&sync_mode_raw)
            .map_err(|_| CacheError::InvalidSyncMode(sync_mode_raw))?;

        self.conn.execute(
            "UPDATE lyrics_cache SET last_accessed_at = ?1 WHERE spotify_uri = ?2",
            params![now_secs, &uri],
        )?;

        Ok(Some(CachedLyrics {
            spotify_uri: uri,
            lyricsfile_yaml,
            lrc_text,
            sync_mode,
            published_to_lrclib: published_int != 0,
            published_at,
            size_bytes: size_bytes.max(0) as u64,
            last_accessed_at: now_secs,
        }))
    }

    /// Marks an existing `lyrics_cache` entry as published to LRCLIB at the current time.
    pub fn mark_published(&self, spotify_uri: &str) -> Result<bool, CacheError> {
        self.mark_published_at(spotify_uri, unix_now_secs())
    }

    /// Marks an existing `lyrics_cache` entry as published to LRCLIB at `published_at_secs`.
    pub fn mark_published_at(
        &self,
        spotify_uri: &str,
        published_at_secs: i64,
    ) -> Result<bool, CacheError> {
        let changed = self.conn.execute(
            "UPDATE lyrics_cache
             SET published_to_lrclib = 1, published_at = ?1
             WHERE spotify_uri = ?2",
            params![published_at_secs, spotify_uri],
        )?;
        Ok(changed > 0)
    }

    /// Deletes a single entry from `lyrics_cache`. Does NOT touch `track_offsets`.
    pub fn delete_lyrics(&self, spotify_uri: &str) -> Result<bool, CacheError> {
        let changed = self.conn.execute(
            "DELETE FROM lyrics_cache WHERE spotify_uri = ?1",
            params![spotify_uri],
        )?;
        Ok(changed > 0)
    }

    /// Total logical bytes currently stored in `lyrics_cache`.
    pub fn total_lyrics_cache_bytes(&self) -> Result<u64, CacheError> {
        let total: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM lyrics_cache",
            [],
            |r| r.get(0),
        )?;
        Ok(total.max(0) as u64)
    }

    /// Number of rows currently in `lyrics_cache`.
    pub fn lyrics_cache_count(&self) -> Result<u64, CacheError> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM lyrics_cache", [], |r| r.get(0))?;
        Ok(count.max(0) as u64)
    }

    /// Inserts or replaces an entry in `translations_cache` using the current wall-clock timestamp.
    pub fn put_translation(&self, entry: &NewTranslationCacheEntry) -> Result<(), CacheError> {
        self.put_translation_at(entry, unix_now_secs())
    }

    /// Inserts or replaces an entry in `translations_cache` with an explicit `last_accessed_at` timestamp.
    pub fn put_translation_at(
        &self,
        entry: &NewTranslationCacheEntry,
        now_secs: i64,
    ) -> Result<(), CacheError> {
        let size_bytes = entry.computed_size_bytes() as i64;
        self.conn.execute(
            "INSERT INTO translations_cache (
                spotify_uri,
                target_lang,
                lines_hash,
                translated_lines_json,
                model_used,
                size_bytes,
                last_accessed_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(spotify_uri, target_lang, lines_hash) DO UPDATE SET
                translated_lines_json = excluded.translated_lines_json,
                model_used            = excluded.model_used,
                size_bytes            = excluded.size_bytes,
                last_accessed_at      = excluded.last_accessed_at",
            params![
                entry.spotify_uri,
                entry.target_lang,
                entry.lines_hash,
                entry.translated_lines_json,
                entry.model_used,
                size_bytes,
                now_secs,
            ],
        )?;
        Ok(())
    }

    /// Fetches a cached translation by `(spotify_uri, target_lang, lines_hash)` and bumps
    /// `last_accessed_at` on hit.
    pub fn get_translation(
        &self,
        spotify_uri: &str,
        target_lang: &str,
        lines_hash: &str,
    ) -> Result<Option<CachedTranslation>, CacheError> {
        self.get_translation_at(spotify_uri, target_lang, lines_hash, unix_now_secs())
    }

    /// Fetches a cached translation by `(spotify_uri, target_lang, lines_hash)` and sets
    /// `last_accessed_at = now_secs` on hit.
    pub fn get_translation_at(
        &self,
        spotify_uri: &str,
        target_lang: &str,
        lines_hash: &str,
        now_secs: i64,
    ) -> Result<Option<CachedTranslation>, CacheError> {
        let row = self
            .conn
            .query_row(
                "SELECT spotify_uri, target_lang, lines_hash, translated_lines_json,
                        model_used, size_bytes
                 FROM translations_cache
                 WHERE spotify_uri = ?1 AND target_lang = ?2 AND lines_hash = ?3",
                params![spotify_uri, target_lang, lines_hash],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )
            .optional()?;

        let Some((uri, lang, hash, translated_lines_json, model_used, size_bytes)) = row else {
            return Ok(None);
        };

        self.conn.execute(
            "UPDATE translations_cache
             SET last_accessed_at = ?1
             WHERE spotify_uri = ?2 AND target_lang = ?3 AND lines_hash = ?4",
            params![now_secs, &uri, &lang, &hash],
        )?;

        Ok(Some(CachedTranslation {
            spotify_uri: uri,
            target_lang: lang,
            lines_hash: hash,
            translated_lines_json,
            model_used,
            size_bytes: size_bytes.max(0) as u64,
            last_accessed_at: now_secs,
        }))
    }

    /// Deletes a single entry from `translations_cache`.
    pub fn delete_translation(
        &self,
        spotify_uri: &str,
        target_lang: &str,
        lines_hash: &str,
    ) -> Result<bool, CacheError> {
        let changed = self.conn.execute(
            "DELETE FROM translations_cache
             WHERE spotify_uri = ?1 AND target_lang = ?2 AND lines_hash = ?3",
            params![spotify_uri, target_lang, lines_hash],
        )?;
        Ok(changed > 0)
    }

    /// Total logical bytes currently stored in `translations_cache`.
    pub fn total_translations_cache_bytes(&self) -> Result<u64, CacheError> {
        let total: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM translations_cache",
            [],
            |r| r.get(0),
        )?;
        Ok(total.max(0) as u64)
    }

    /// Number of rows currently in `translations_cache`.
    pub fn translations_cache_count(&self) -> Result<u64, CacheError> {
        let count: i64 = self
            .conn
            .query_row("SELECT COUNT(*) FROM translations_cache", [], |r| r.get(0))?;
        Ok(count.max(0) as u64)
    }

    /// Stores or updates the user's manual playback offset (`offset_ms`) for `spotify_uri`.
    ///
    /// Persisted in the dedicated `track_offsets` table (~30 bytes/track) and NEVER deleted by
    /// the 48-hour post-publish purge or LRU eviction on `lyrics_cache`.
    pub fn set_track_offset(&self, spotify_uri: &str, offset_ms: i64) -> Result<(), CacheError> {
        self.conn.execute(
            "INSERT INTO track_offsets (spotify_uri, offset_ms)
             VALUES (?1, ?2)
             ON CONFLICT(spotify_uri) DO UPDATE SET offset_ms = excluded.offset_ms",
            params![spotify_uri, offset_ms],
        )?;
        Ok(())
    }

    /// Retrieves the user's manual playback offset (`offset_ms`) for `spotify_uri`, if any.
    pub fn get_track_offset(&self, spotify_uri: &str) -> Result<Option<i64>, CacheError> {
        let offset = self
            .conn
            .query_row(
                "SELECT offset_ms FROM track_offsets WHERE spotify_uri = ?1",
                params![spotify_uri],
                |r| r.get(0),
            )
            .optional()?;
        Ok(offset)
    }

    /// Explicitly removes a user's manual offset from `track_offsets`.
    pub fn delete_track_offset(&self, spotify_uri: &str) -> Result<bool, CacheError> {
        let changed = self.conn.execute(
            "DELETE FROM track_offsets WHERE spotify_uri = ?1",
            params![spotify_uri],
        )?;
        Ok(changed > 0)
    }

    /// Runs full self-cleaning maintenance using the current wall-clock timestamp:
    /// 1. Purges `lyrics_cache` rows published to LRCLIB > 48 hours ago (honoring optional
    ///    confirmation callback verifying LRCLIB now serves the track). Never touches `track_offsets`.
    /// 2. Enforces the strict byte quota (default 15 MB) via LRU eviction (`last_accessed_at ASC`).
    /// 3. Executes `PRAGMA incremental_vacuum;` so the SQLite file physically shrinks on disk.
    pub fn run_cleanup<F>(
        &mut self,
        confirm_lrclib_serves: Option<F>,
    ) -> Result<CleanupReport, CacheError>
    where
        F: FnMut(&str) -> bool,
    {
        self.run_cleanup_at(unix_now_secs(), confirm_lrclib_serves)
    }

    /// Deterministic variant of [`Self::run_cleanup`] taking an explicit Unix timestamp (`now_secs`).
    pub fn run_cleanup_at<F>(
        &mut self,
        now_secs: i64,
        mut confirm_lrclib_serves: Option<F>,
    ) -> Result<CleanupReport, CacheError>
    where
        F: FnMut(&str) -> bool,
    {
        let mut report = CleanupReport::default();

        // Step 1: Collect candidates published to LRCLIB strictly more than 48 hours ago.
        let cutoff = now_secs.saturating_sub(POST_PUBLISH_PURGE_SECS);
        let candidates: Vec<(String, u64)> = {
            let mut stmt = self.conn.prepare(
                "SELECT spotify_uri, size_bytes
                 FROM lyrics_cache
                 WHERE published_to_lrclib = 1
                   AND published_at IS NOT NULL
                   AND published_at < ?1",
            )?;
            let rows = stmt.query_map(params![cutoff], |r| {
                let uri: String = r.get(0)?;
                let size: i64 = r.get(1)?;
                Ok((uri, size.max(0) as u64))
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let to_purge: Vec<(String, u64)> = candidates
            .into_iter()
            .filter(|(uri, _)| match confirm_lrclib_serves.as_mut() {
                Some(confirm) => confirm(uri),
                None => true,
            })
            .collect();

        // Step 1b + Step 2 inside a single transaction for atomicity and performance.
        {
            let tx = self.conn.transaction()?;
            if !to_purge.is_empty() {
                let mut del_stmt =
                    tx.prepare("DELETE FROM lyrics_cache WHERE spotify_uri = ?1")?;
                for (uri, size) in &to_purge {
                    let deleted = del_stmt.execute(params![uri])?;
                    if deleted > 0 {
                        report.purged_published_count += 1;
                        report.purged_published_bytes =
                            report.purged_published_bytes.saturating_add(*size);
                    }
                }
            }

            let mut total_bytes: u64 = {
                let sum: i64 = tx.query_row(
                    "SELECT COALESCE(SUM(size_bytes), 0) FROM lyrics_cache",
                    [],
                    |r| r.get(0),
                )?;
                sum.max(0) as u64
            };

            if total_bytes > self.max_cache_bytes {
                let victims: Vec<(String, u64)> = {
                    let mut stmt = tx.prepare(
                        "SELECT spotify_uri, size_bytes
                         FROM lyrics_cache
                         ORDER BY last_accessed_at ASC, rowid ASC",
                    )?;
                    let rows = stmt.query_map([], |r| {
                        let uri: String = r.get(0)?;
                        let size: i64 = r.get(1)?;
                        Ok((uri, size.max(0) as u64))
                    })?;
                    rows.collect::<Result<Vec<_>, _>>()?
                };

                let mut del_stmt =
                    tx.prepare("DELETE FROM lyrics_cache WHERE spotify_uri = ?1")?;
                for (uri, size) in victims {
                    if total_bytes <= self.max_cache_bytes {
                        break;
                    }
                    let deleted = del_stmt.execute(params![uri])?;
                    if deleted > 0 {
                        total_bytes = total_bytes.saturating_sub(size);
                        report.evicted_lru_count += 1;
                        report.evicted_lru_bytes = report.evicted_lru_bytes.saturating_add(size);
                    }
                }
            }

            report.remaining_bytes = total_bytes;

            // Step 2b: Enforce the 5 MiB LRU cap on `translations_cache`.
            let mut total_trans_bytes: u64 = {
                let sum: i64 = tx.query_row(
                    "SELECT COALESCE(SUM(size_bytes), 0) FROM translations_cache",
                    [],
                    |r| r.get(0),
                )?;
                sum.max(0) as u64
            };

            if total_trans_bytes > self.max_translations_cache_bytes {
                let victims: Vec<(String, String, String, u64)> = {
                    let mut stmt = tx.prepare(
                        "SELECT spotify_uri, target_lang, lines_hash, size_bytes
                         FROM translations_cache
                         ORDER BY last_accessed_at ASC, rowid ASC",
                    )?;
                    let rows = stmt.query_map([], |r| {
                        let uri: String = r.get(0)?;
                        let lang: String = r.get(1)?;
                        let hash: String = r.get(2)?;
                        let size: i64 = r.get(3)?;
                        Ok((uri, lang, hash, size.max(0) as u64))
                    })?;
                    rows.collect::<Result<Vec<_>, _>>()?
                };

                let mut del_stmt = tx.prepare(
                    "DELETE FROM translations_cache
                     WHERE spotify_uri = ?1 AND target_lang = ?2 AND lines_hash = ?3",
                )?;
                for (uri, lang, hash, size) in victims {
                    if total_trans_bytes <= self.max_translations_cache_bytes {
                        break;
                    }
                    let deleted = del_stmt.execute(params![uri, lang, hash])?;
                    if deleted > 0 {
                        total_trans_bytes = total_trans_bytes.saturating_sub(size);
                        report.evicted_translations_lru_count += 1;
                        report.evicted_translations_lru_bytes =
                            report.evicted_translations_lru_bytes.saturating_add(size);
                    }
                }
            }

            report.remaining_translations_bytes = total_trans_bytes;
            tx.commit()?;
        }

        // Step 3: Physically shrink the SQLite file on disk via incremental_vacuum.
        // Note: SQLite's `PRAGMA incremental_vacuum` steps once per reclaimed page (yielding
        // rows until SQLITE_DONE), so we MUST drain it via `pragma_query` rather than
        // `execute_batch` (which stops after a single `sqlite3_step`).
        let freelist_before = self.freelist_count()?;
        self.conn
            .pragma_query(None, "incremental_vacuum", |_| Ok(()))?;
        let freelist_after = self.freelist_count()?;
        report.reclaimed_pages = freelist_before.saturating_sub(freelist_after);

        Ok(report)
    }
}

/// Records that an optional cached asset (e.g. `models/htdemucs-ft-vocals.onnx` or `dicts/ja-ipadic`)
/// was just used, updating `asset_usage.json` inside `cache_dir`.
pub fn record_asset_use(
    cache_dir: &Path,
    relative_asset_path: impl AsRef<Path>,
) -> Result<(), CacheError> {
    record_asset_use_at(cache_dir, relative_asset_path, unix_now_secs())
}

/// Deterministic variant of [`record_asset_use`] taking an explicit Unix timestamp (`now_secs`).
pub fn record_asset_use_at(
    cache_dir: &Path,
    relative_asset_path: impl AsRef<Path>,
    now_secs: i64,
) -> Result<(), CacheError> {
    let key = normalize_relative_asset_key(relative_asset_path.as_ref())?;
    fs::create_dir_all(cache_dir).map_err(|source| CacheError::Io {
        path: cache_dir.to_path_buf(),
        source,
    })?;
    let mut usage = load_asset_usage(cache_dir)?;
    usage.insert(key, now_secs);
    save_asset_usage(cache_dir, &usage)
}

/// Deletes unused optional cached assets (`htdemucs*` under `cache_dir/models/` and lazy CJK
/// dictionaries under `cache_dir/dicts/`) whose last-used timestamp exceeds `max_age_days`
/// (typically [`DEFAULT_STALE_ASSET_MAX_AGE_DAYS`] = 30).
///
/// Core mandatory models (e.g. `mms-300m-*`) and `cache.sqlite` are never deleted.
pub fn cleanup_stale_assets(
    cache_dir: &Path,
    max_age_days: u64,
) -> Result<AssetCleanupReport, CacheError> {
    cleanup_stale_assets_at(cache_dir, max_age_days, unix_now_secs())
}

/// Deterministic variant of [`cleanup_stale_assets`] taking an explicit Unix timestamp (`now_secs`).
pub fn cleanup_stale_assets_at(
    cache_dir: &Path,
    max_age_days: u64,
    now_secs: i64,
) -> Result<AssetCleanupReport, CacheError> {
    let mut report = AssetCleanupReport::default();
    if !cache_dir.exists() {
        return Ok(report);
    }

    let max_age_secs = (max_age_days.min(i64::MAX as u64 / 86_400) as i64) * 86_400;
    let mut usage = load_asset_usage(cache_dir)?;
    let mut usage_changed = false;

    // 1. Optional vocal-separation models (`htdemucs*`) inside `cache_dir/models`.
    let models_dir = cache_dir.join("models");
    if models_dir.is_dir() {
        clean_optional_dir(
            &models_dir,
            "models",
            is_optional_model_name,
            max_age_secs,
            now_secs,
            &mut usage,
            &mut usage_changed,
            &mut report,
        )?;
    }

    // 2. All lazy dictionaries inside `cache_dir/dicts`.
    let dicts_dir = cache_dir.join("dicts");
    if dicts_dir.is_dir() {
        clean_optional_dir(
            &dicts_dir,
            "dicts",
            |_| true,
            max_age_secs,
            now_secs,
            &mut usage,
            &mut usage_changed,
            &mut report,
        )?;
    }

    // Prune metadata entries whose targets no longer exist on disk.
    let stale_keys: Vec<String> = usage
        .keys()
        .filter(|key| !cache_dir.join(key).exists())
        .cloned()
        .collect();
    for key in stale_keys {
        usage.remove(&key);
        usage_changed = true;
    }

    if usage_changed {
        save_asset_usage(cache_dir, &usage)?;
    }

    Ok(report)
}

/// Recursively removes any leftover `*.download` staging files under `cache_dir`.
///
/// Symlinks are never followed so traversal stays strictly inside `cache_dir`.
pub fn sweep_orphan_downloads(cache_dir: &Path) -> Result<OrphanSweepReport, CacheError> {
    let mut report = OrphanSweepReport::default();
    if !cache_dir.exists() {
        return Ok(report);
    }
    sweep_orphan_downloads_recursive(cache_dir, &mut report)?;
    Ok(report)
}

fn sweep_orphan_downloads_recursive(
    dir: &Path,
    report: &mut OrphanSweepReport,
) -> Result<(), CacheError> {
    let entries = fs::read_dir(dir).map_err(|source| CacheError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|source| CacheError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| CacheError::Io {
            path: path.clone(),
            source,
        })?;

        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            // `cache/staging/` is managed exclusively by the updater (checked against active setup processes).
            if entry.file_name().eq_ignore_ascii_case("staging") {
                continue;
            }
            sweep_orphan_downloads_recursive(&path, report)?;
        } else if file_type.is_file() && is_download_staging_file(&path) {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            fs::remove_file(&path).map_err(|source| CacheError::Io {
                path: path.clone(),
                source,
            })?;
            report.freed_bytes = report.freed_bytes.saturating_add(size);
            report.removed_files.push(path);
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn clean_optional_dir<F>(
    dir: &Path,
    rel_prefix: &str,
    is_optional: F,
    max_age_secs: i64,
    now_secs: i64,
    usage: &mut BTreeMap<String, i64>,
    usage_changed: &mut bool,
    report: &mut AssetCleanupReport,
) -> Result<(), CacheError>
where
    F: Fn(&str) -> bool,
{
    let entries = fs::read_dir(dir).map_err(|source| CacheError::Io {
        path: dir.to_path_buf(),
        source,
    })?;

    for entry_res in entries {
        let entry = entry_res.map_err(|source| CacheError::Io {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|source| CacheError::Io {
            path: path.clone(),
            source,
        })?;
        if file_type.is_symlink() {
            continue;
        }

        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_optional(&name) {
            continue;
        }

        let key = format!("{rel_prefix}/{name}");
        let last_used_secs = match usage.get(&key).copied() {
            Some(ts) => ts,
            None => path_mtime_secs(&path)?,
        };

        if now_secs.saturating_sub(last_used_secs) > max_age_secs {
            let bytes = path_disk_bytes(&path)?;
            if file_type.is_dir() {
                fs::remove_dir_all(&path).map_err(|source| CacheError::Io {
                    path: path.clone(),
                    source,
                })?;
            } else {
                fs::remove_file(&path).map_err(|source| CacheError::Io {
                    path: path.clone(),
                    source,
                })?;
            }
            if usage.remove(&key).is_some() {
                *usage_changed = true;
            }
            report.freed_bytes = report.freed_bytes.saturating_add(bytes);
            report.removed_assets.push(path);
        }
    }

    Ok(())
}

fn is_optional_model_name(name: &str) -> bool {
    name.to_ascii_lowercase().contains("htdemucs")
}

fn is_download_staging_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().ends_with(".download"))
}

fn normalize_relative_asset_key(rel: &Path) -> Result<String, CacheError> {
    if rel.as_os_str().is_empty() || rel.is_absolute() {
        return Err(CacheError::InvalidAssetPath(rel.to_path_buf()));
    }
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(CacheError::InvalidAssetPath(rel.to_path_buf()));
            }
        }
    }
    if parts.is_empty() {
        return Err(CacheError::InvalidAssetPath(rel.to_path_buf()));
    }
    Ok(parts.join("/"))
}

fn load_asset_usage(cache_dir: &Path) -> Result<BTreeMap<String, i64>, CacheError> {
    let manifest_path = cache_dir.join(ASSET_USAGE_MANIFEST);
    if !manifest_path.exists() {
        return Ok(BTreeMap::new());
    }
    let raw = fs::read_to_string(&manifest_path).map_err(|source| CacheError::Io {
        path: manifest_path,
        source,
    })?;
    if raw.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    Ok(serde_json::from_str(&raw)?)
}

fn save_asset_usage(
    cache_dir: &Path,
    usage: &BTreeMap<String, i64>,
) -> Result<(), CacheError> {
    let manifest_path = cache_dir.join(ASSET_USAGE_MANIFEST);
    let json = serde_json::to_string_pretty(usage)?;
    fs::write(&manifest_path, json).map_err(|source| CacheError::Io {
        path: manifest_path,
        source,
    })
}

fn path_mtime_secs(path: &Path) -> Result<i64, CacheError> {
    let meta = fs::symlink_metadata(path).map_err(|source| CacheError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut latest = system_time_to_unix_secs(meta.modified().unwrap_or(UNIX_EPOCH));
    if meta.is_dir() {
        let entries = fs::read_dir(path).map_err(|source| CacheError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|source| CacheError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let ft = entry.file_type().map_err(|source| CacheError::Io {
                path: entry.path(),
                source,
            })?;
            if ft.is_symlink() {
                continue;
            }
            let child_mtime = path_mtime_secs(&entry.path())?;
            if child_mtime > latest {
                latest = child_mtime;
            }
        }
    }
    Ok(latest)
}

fn path_disk_bytes(path: &Path) -> Result<u64, CacheError> {
    let meta = fs::symlink_metadata(path).map_err(|source| CacheError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    if meta.is_file() {
        return Ok(meta.len());
    }
    if meta.is_dir() {
        let mut total = 0u64;
        let entries = fs::read_dir(path).map_err(|source| CacheError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|source| CacheError::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let ft = entry.file_type().map_err(|source| CacheError::Io {
                path: entry.path(),
                source,
            })?;
            if ft.is_symlink() {
                continue;
            }
            total = total.saturating_add(path_disk_bytes(&entry.path())?);
        }
        return Ok(total);
    }
    Ok(0)
}

fn unix_now_secs() -> i64 {
    system_time_to_unix_secs(SystemTime::now())
}

fn system_time_to_unix_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(uri: &str, payload_len: usize) -> NewLyricsCacheEntry {
        NewLyricsCacheEntry {
            spotify_uri: uri.to_owned(),
            lyricsfile_yaml: "y".repeat(payload_len),
            lrc_text: "[00:01.00]hello".to_owned(),
            sync_mode: SyncMode::WordSynced,
            published_to_lrclib: false,
            published_at: None,
        }
    }

    #[test]
    fn sqlite_pragmas_no_wal_sidecars_and_physical_incremental_vacuum_shrink() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("cache.sqlite");

        // Use a small quota to trigger eviction cleanly after inserting ~1.5 MB of data.
        let mut db = CacheDb::open_with_quota(&db_path, 4 * 1024).unwrap();
        assert_eq!(db.auto_vacuum_mode().unwrap(), 2); // INCREMENTAL
        assert_eq!(db.journal_mode().unwrap().to_ascii_lowercase(), "truncate");

        // Insert ~1.2 MB across 12 tracks so the SQLite file grows substantially on disk.
        let t0 = 1_700_000_000i64;
        for i in 0..12 {
            let uri = format!("spotify:track:bulk{i:02}");
            let entry = sample_entry(&uri, 100 * 1024);
            db.put_lyrics_at(&entry, t0 + i).unwrap();
        }

        // Verify zero -wal or -shm sidecar files exist.
        assert!(!tmp.path().join("cache.sqlite-wal").exists());
        assert!(!tmp.path().join("cache.sqlite-shm").exists());

        let size_before = fs::metadata(&db_path).unwrap().len();
        assert!(
            size_before > 1_000_000,
            "expected >1MB file before cleanup, got {size_before}"
        );

        // Run cleanup: evicts all entries above the 4 KB quota and runs PRAGMA incremental_vacuum.
        let report = db.run_cleanup_at(t0 + 100, None::<fn(&str) -> bool>).unwrap();
        assert_eq!(report.evicted_lru_count, 12);
        assert!(report.reclaimed_pages > 0);
        assert_eq!(db.freelist_count().unwrap(), 0);

        let size_after = fs::metadata(&db_path).unwrap().len();
        assert!(
            size_after < size_before / 4,
            "expected physical shrink via incremental_vacuum: before={size_before}, after={size_after}"
        );

        // Still zero -wal or -shm sidecar files after cleanup.
        assert!(!tmp.path().join("cache.sqlite-wal").exists());
        assert!(!tmp.path().join("cache.sqlite-shm").exists());
    }

    #[test]
    fn post_publish_48h_purge_respects_callback_and_preserves_track_offsets() {
        let mut db = CacheDb::open_in_memory().unwrap();
        let base_t = 1_700_000_000i64;

        let uri_confirmed = "spotify:track:pub_confirmed";
        let uri_unconfirmed = "spotify:track:pub_unconfirmed";
        let uri_recent = "spotify:track:pub_recent";
        let uri_exact_48h = "spotify:track:pub_exact_48h";
        let uri_unpublished = "spotify:track:unpublished";

        for uri in [
            uri_confirmed,
            uri_unconfirmed,
            uri_recent,
            uri_exact_48h,
            uri_unpublished,
        ] {
            db.put_lyrics_at(&sample_entry(uri, 512), base_t).unwrap();
            db.set_track_offset(uri, -250).unwrap();
        }

        // Mark published timestamps relative to cleanup_t.
        let cleanup_t = base_t + POST_PUBLISH_PURGE_SECS + 3600;
        db.mark_published_at(uri_confirmed, cleanup_t - POST_PUBLISH_PURGE_SECS - 1)
            .unwrap();
        db.mark_published_at(uri_unconfirmed, cleanup_t - POST_PUBLISH_PURGE_SECS - 10)
            .unwrap();
        db.mark_published_at(uri_exact_48h, cleanup_t - POST_PUBLISH_PURGE_SECS)
            .unwrap();
        db.mark_published_at(uri_recent, cleanup_t - 3600).unwrap();

        let report = db
            .run_cleanup_at(
                cleanup_t,
                Some(|uri: &str| uri == uri_confirmed),
            )
            .unwrap();

        assert_eq!(report.purged_published_count, 1);
        assert!(db.get_lyrics_at(uri_confirmed, cleanup_t).unwrap().is_none());
        assert!(db.get_lyrics_at(uri_unconfirmed, cleanup_t).unwrap().is_some());
        assert!(db.get_lyrics_at(uri_exact_48h, cleanup_t).unwrap().is_some());
        assert!(db.get_lyrics_at(uri_recent, cleanup_t).unwrap().is_some());
        assert!(db.get_lyrics_at(uri_unpublished, cleanup_t).unwrap().is_some());

        // CRITICAL: track_offsets MUST survive 48h post-publish purge!
        for uri in [
            uri_confirmed,
            uri_unconfirmed,
            uri_recent,
            uri_exact_48h,
            uri_unpublished,
        ] {
            assert_eq!(
                db.get_track_offset(uri).unwrap(),
                Some(-250),
                "track_offsets must never be deleted for {uri}"
            );
        }
    }

    #[test]
    fn lru_eviction_enforces_strict_quota_and_respects_last_accessed_order() {
        // Each entry is ~1040 bytes; quota of 2500 bytes fits at most 2 entries.
        let mut db = CacheDb::open_in_memory_with_quota(2500).unwrap();

        db.put_lyrics_at(&sample_entry("spotify:track:A", 1000), 100)
            .unwrap();
        db.put_lyrics_at(&sample_entry("spotify:track:B", 1000), 200)
            .unwrap();
        db.put_lyrics_at(&sample_entry("spotify:track:C", 1000), 300)
            .unwrap();
        db.set_track_offset("spotify:track:B", 180).unwrap();

        // Touch A at t=400 so B becomes the least-recently-used entry!
        let hit = db.get_lyrics_at("spotify:track:A", 400).unwrap().unwrap();
        assert_eq!(hit.last_accessed_at, 400);

        let report = db.run_cleanup_at(500, None::<fn(&str) -> bool>).unwrap();
        assert_eq!(report.evicted_lru_count, 1);
        assert!(report.remaining_bytes <= 2500);
        assert!(db.get_lyrics_at("spotify:track:B", 500).unwrap().is_none());
        assert!(db.get_lyrics_at("spotify:track:A", 500).unwrap().is_some());
        assert!(db.get_lyrics_at("spotify:track:C", 500).unwrap().is_some());
        // Track offset for evicted B MUST remain intact.
        assert_eq!(db.get_track_offset("spotify:track:B").unwrap(), Some(180));
    }

    #[test]
    fn default_15mb_quota_evicts_oldest_entries_above_15_mib() {
        let mut db = CacheDb::open_in_memory().unwrap();
        assert_eq!(db.max_cache_bytes(), 15 * 1024 * 1024);

        // Insert 16 x 1 MiB entries (~16 MiB total > 15 MiB strict quota).
        let t0 = 1_700_000_000i64;
        for i in 0..16 {
            let uri = format!("spotify:track:big{i:02}");
            db.put_lyrics_at(&sample_entry(&uri, 1024 * 1024), t0 + i)
                .unwrap();
        }

        let report = db.run_cleanup_at(t0 + 100, None::<fn(&str) -> bool>).unwrap();
        assert!(report.evicted_lru_count >= 2);
        assert!(report.remaining_bytes <= DEFAULT_MAX_CACHE_BYTES);
        assert!(db.total_lyrics_cache_bytes().unwrap() <= DEFAULT_MAX_CACHE_BYTES);
        // Oldest entry evicted; newest entry preserved.
        assert!(db.get_lyrics_at("spotify:track:big00", t0 + 200).unwrap().is_none());
        assert!(db.get_lyrics_at("spotify:track:big15", t0 + 200).unwrap().is_some());
    }

    #[test]
    fn cleanup_stale_assets_and_sweep_orphan_downloads() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join("cache");
        let models_dir = cache_dir.join("models");
        let dicts_dir = cache_dir.join("dicts");
        fs::create_dir_all(&models_dir).unwrap();
        fs::create_dir_all(dicts_dir.join("ja-ipadic")).unwrap();
        fs::create_dir_all(dicts_dir.join("zh-jieba")).unwrap();

        // Core aligner model (must NEVER be deleted even if old).
        let core_model = models_dir.join("mms-300m-1130-forced-aligner.onnx");
        fs::write(&core_model, b"core-aligner-weights").unwrap();

        // Optional htdemucs model (stale -> deleted).
        let stale_demucs = models_dir.join("htdemucs-ft-vocals.onnx");
        fs::write(&stale_demucs, vec![0xAB; 4096]).unwrap();

        // Lazy CJK dicts: ja-ipadic stale, zh-jieba fresh.
        fs::write(dicts_dir.join("ja-ipadic").join("sys.dic"), vec![0xCD; 2048]).unwrap();
        fs::write(dicts_dir.join("zh-jieba").join("dict.txt"), b"fresh-dict").unwrap();

        // Orphan *.download files at multiple depths.
        let orphan_top = cache_dir.join("partial.download");
        let orphan_model = models_dir.join("htdemucs.onnx.download");
        let orphan_dict = dicts_dir.join("ko-mecab.tar.DOWNLOAD");
        fs::write(&orphan_top, b"12345").unwrap();
        fs::write(&orphan_model, b"1234567890").unwrap();
        fs::write(&orphan_dict, b"123").unwrap();

        let now = 1_700_000_000i64;
        let old = now - (31 * 86_400);
        let recent = now - (5 * 86_400);

        record_asset_use_at(&cache_dir, "models/htdemucs-ft-vocals.onnx", old).unwrap();
        record_asset_use_at(&cache_dir, "dicts/ja-ipadic", old).unwrap();
        record_asset_use_at(&cache_dir, "dicts/zh-jieba", recent).unwrap();

        let asset_report =
            cleanup_stale_assets_at(&cache_dir, DEFAULT_STALE_ASSET_MAX_AGE_DAYS, now).unwrap();
        assert_eq!(asset_report.removed_assets.len(), 2);
        assert_eq!(asset_report.freed_bytes, 4096 + 2048);
        assert!(!stale_demucs.exists());
        assert!(!dicts_dir.join("ja-ipadic").exists());
        assert!(dicts_dir.join("zh-jieba").exists());
        assert!(core_model.exists());

        let sweep_report = sweep_orphan_downloads(&cache_dir).unwrap();
        assert_eq!(sweep_report.removed_files.len(), 3);
        assert_eq!(sweep_report.freed_bytes, 5 + 10 + 3);
        assert!(!orphan_top.exists());
        assert!(!orphan_model.exists());
        assert!(!orphan_dict.exists());
        assert!(core_model.exists());
    }

    fn sample_translation(
        uri: &str,
        lang: &str,
        hash: &str,
        payload_len: usize,
    ) -> NewTranslationCacheEntry {
        NewTranslationCacheEntry {
            spotify_uri: uri.to_owned(),
            target_lang: lang.to_owned(),
            lines_hash: hash.to_owned(),
            translated_lines_json: format!("[\"{}\"]", "п".repeat(payload_len)),
            model_used: "openai/gpt-oss-120b".to_owned(),
        }
    }

    #[test]
    fn translations_cache_lru_eviction_respects_last_accessed_and_5mb_default_cap() {
        // Lines hash must be deterministic and avoid newline boundary collisions.
        let h1 = compute_lines_hash(&["a\nb".to_owned()]);
        let h2 = compute_lines_hash(&["a".to_owned(), "b".to_owned()]);
        assert_eq!(h1.len(), 64);
        assert_ne!(h1, h2);
        assert_eq!(h1, compute_lines_hash(&["a\nb".to_owned()]));

        // Default quota is strictly 5 MiB.
        let default_db = CacheDb::open_in_memory().unwrap();
        assert_eq!(default_db.max_translations_cache_bytes(), 5 * 1024 * 1024);

        // Tight translations quota (~2500 bytes fits at most 2 entries of ~1100 bytes each).
        let mut db =
            CacheDb::open_in_memory_with_quotas(DEFAULT_MAX_CACHE_BYTES, 2500).unwrap();

        let e_a = sample_translation("spotify:track:T1", "ru", "hashA", 500);
        let e_b = sample_translation("spotify:track:T2", "ru", "hashB", 500);
        let e_c = sample_translation("spotify:track:T3", "es", "hashC", 500);

        db.put_translation_at(&e_a, 100).unwrap();
        db.put_translation_at(&e_b, 200).unwrap();
        db.put_translation_at(&e_c, 300).unwrap();
        assert_eq!(db.translations_cache_count().unwrap(), 3);

        // Touch T1 at t=400 so T2 becomes the least-recently-used translation!
        let hit = db
            .get_translation_at("spotify:track:T1", "ru", "hashA", 400)
            .unwrap()
            .unwrap();
        assert_eq!(hit.last_accessed_at, 400);
        assert_eq!(hit.model_used, "openai/gpt-oss-120b");

        let report = db.run_cleanup_at(500, None::<fn(&str) -> bool>).unwrap();
        assert_eq!(report.evicted_translations_lru_count, 1);
        assert!(report.evicted_translations_lru_bytes > 0);
        assert!(report.remaining_translations_bytes <= 2500);
        assert_eq!(db.translations_cache_count().unwrap(), 2);

        // T2 evicted, T1 and T3 retained.
        assert!(
            db.get_translation_at("spotify:track:T2", "ru", "hashB", 500)
                .unwrap()
                .is_none()
        );
        assert!(
            db.get_translation_at("spotify:track:T1", "ru", "hashA", 500)
                .unwrap()
                .is_some()
        );
        assert!(
            db.get_translation_at("spotify:track:T3", "es", "hashC", 500)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn translations_cache_cleanup_triggers_physical_incremental_vacuum_shrink() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("cache.sqlite");

        let mut db = CacheDb::open_with_quotas(&db_path, DEFAULT_MAX_CACHE_BYTES, 4 * 1024)
            .unwrap();
        assert_eq!(db.auto_vacuum_mode().unwrap(), 2);
        assert_eq!(db.journal_mode().unwrap().to_ascii_lowercase(), "truncate");

        let t0 = 1_700_000_000i64;
        for i in 0..10 {
            let uri = format!("spotify:track:tr{i:02}");
            let entry = NewTranslationCacheEntry {
                spotify_uri: uri,
                target_lang: "ru".to_owned(),
                lines_hash: format!("h{i:02}"),
                translated_lines_json: "x".repeat(120 * 1024),
                model_used: "openai/gpt-oss-120b".to_owned(),
            };
            db.put_translation_at(&entry, t0 + i).unwrap();
        }

        let size_before = fs::metadata(&db_path).unwrap().len();
        assert!(size_before > 1_000_000);

        let report = db.run_cleanup_at(t0 + 100, None::<fn(&str) -> bool>).unwrap();
        assert_eq!(report.evicted_translations_lru_count, 10);
        assert!(report.reclaimed_pages > 0);
        assert_eq!(db.freelist_count().unwrap(), 0);

        let size_after = fs::metadata(&db_path).unwrap().len();
        assert!(
            size_after < size_before / 4,
            "expected incremental_vacuum to shrink DB after translations eviction: before={size_before}, after={size_after}"
        );
        assert!(!tmp.path().join("cache.sqlite-wal").exists());
        assert!(!tmp.path().join("cache.sqlite-shm").exists());
    }
}
