//! Unified SQLite storage (`cache.sqlite`): wraps `lyricsync_core::CacheDb` and adds a tiny
//! `settings` key-value table inside the same database file (zero Spotify `localStorage` usage,
//! zero `-wal`/`-shm` sidecar files).

use std::path::Path;
use std::str::FromStr;

use lyricsync_core::{
    CacheDb, CacheError, CachedLyrics, CachedTranslation, CleanupReport, DEFAULT_MAX_CACHE_BYTES,
    NewLyricsCacheEntry, NewTranslationCacheEntry, RuntimePaths,
};
use lyricsync_text::{
    DEFAULT_GROQ_API_BASE, DEFAULT_GROQ_MODEL, DEFAULT_TRANSLATE_TARGET_LANG,
    normalize_target_lang,
};
use lyricsync_worker::aligner::AlignerModelVariant;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Setting key for automatic syncing toggle (default `"true"`).
pub const KEY_AUTO_SYNC_ENABLED: &str = "auto_sync_enabled";

/// Setting key for aligner model precision preference (`"auto"`, `"q4"`, `"fp32"`).
pub const KEY_MODEL_VARIANT: &str = "model_variant";

/// Setting key for automatic LRCLIB publishing when the 5-factor confidence gate passes.
pub const KEY_AUTO_PUBLISH_ENABLED: &str = "auto_publish_enabled";

/// Setting key recording the last Unix timestamp when `yt-dlp_win.zip` was checked for updates.
pub const KEY_YT_DLP_LAST_CHECK_UNIX: &str = "yt_dlp_last_check_unix";

/// Setting key recording the installed `yt-dlp` release tag (e.g. `"2026.01.01"`).
pub const KEY_YT_DLP_VERSION: &str = "yt_dlp_version";

/// Setting key for real-time lyrics translation toggle (default `"false"`).
pub const KEY_TRANSLATE_ENABLED: &str = "translate_enabled";

/// Setting key for target translation language code (default `"ru"`).
pub const KEY_TRANSLATE_TARGET_LANG: &str = "translate_target_lang";

/// Setting key for BYOK Groq / OpenAI-compatible API key (empty by default).
pub const KEY_GROQ_API_KEY: &str = "groq_api_key";

/// Setting key for OpenAI-compatible API base URL (default `"https://api.groq.com/openai/v1"`).
pub const KEY_GROQ_API_BASE: &str = "groq_api_base";

/// Setting key for preferred translation model (default `"openai/gpt-oss-120b"`).
pub const KEY_GROQ_MODEL: &str = "groq_model";

/// Setting key for JSON-serialized lyrics & translation typography/style preferences.
pub const KEY_LYRICS_STYLE: &str = "lyrics_style";

/// Persisted typography & visual styling preferences applied across all lyrics views
/// (main `/lyricsync` view, right-sidebar mini card, and native fullscreen/cinema lyrics).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsStyleSettings {
    /// Font preset key (`"default"`, `"segoe"`, `"geometric"`, `"humanist"`, `"serif"`, `"mono"`, `"custom"`).
    #[serde(default = "default_lyrics_font_family")]
    pub lyrics_font_family: String,
    /// Optional sanitized local font family name used when `lyrics_font_family == "custom"`.
    #[serde(default)]
    pub lyrics_custom_font: String,
    /// Main lyrics view font scale in percent (`70..=180`, default `100`).
    #[serde(default = "default_percent_100")]
    pub lyrics_font_size: u16,
    /// Right-sidebar mini-window font scale in percent (`70..=160`, default `100`).
    #[serde(default = "default_percent_100")]
    pub sidebar_font_size: u16,
    /// Lyrics font weight (`400`, `500`, `600`, `700`, `800`; default `700`).
    #[serde(default = "default_lyrics_font_weight")]
    pub lyrics_font_weight: u16,
    /// Lyrics line-height in hundredths (`115..=200`, default `142` => `1.42`).
    #[serde(default = "default_lyrics_line_height")]
    pub lyrics_line_height: u16,
    /// Lyrics letter-spacing in thousandths of `em` (`-40..=120`, default `-15` => `-0.015em`).
    #[serde(default = "default_lyrics_letter_spacing")]
    pub lyrics_letter_spacing: i16,
    /// Horizontal text alignment (`"left"`, `"center"`, `"right"`; default `"left"`).
    #[serde(default = "default_lyrics_align")]
    pub lyrics_align: String,
    /// Optional custom hex color (`#rrggbb`) for active lyrics; empty string uses theme default.
    #[serde(default)]
    pub lyrics_active_color: String,
    /// Inactive lyrics opacity in percent (`15..=85`, default `38`).
    #[serde(default = "default_lyrics_inactive_opacity")]
    pub lyrics_inactive_opacity: u8,
    /// Translation font preset key (`"same"`, `"default"`, `"segoe"`, `"geometric"`, `"humanist"`, `"serif"`, `"mono"`, `"custom"`).
    #[serde(default = "default_translation_font_family")]
    pub translation_font_family: String,
    /// Optional sanitized local font family name used when `translation_font_family == "custom"`.
    #[serde(default)]
    pub translation_custom_font: String,
    /// Translation size relative to lyrics font size in percent (`50..=120`, default `72` => `0.72em`).
    #[serde(default = "default_translation_font_size")]
    pub translation_font_size: u16,
    /// Translation font weight (`400`, `500`, `600`, `700`; default `500`).
    #[serde(default = "default_translation_font_weight")]
    pub translation_font_weight: u16,
    /// Render translation lines in italic style (default `false`).
    #[serde(default)]
    pub translation_italic: bool,
    /// Optional custom hex color (`#rrggbb`) for translation lines; empty string uses theme default.
    #[serde(default)]
    pub translation_color: String,
    /// Translation text opacity in percent (`30..=100`, default `78`).
    #[serde(default = "default_translation_opacity")]
    pub translation_opacity: u8,
    /// Vertical spacing in pixels between original line and translation (`0..=16`, default `3`).
    #[serde(default = "default_translation_spacing")]
    pub translation_spacing: u8,
}

fn default_lyrics_font_family() -> String {
    "default".to_owned()
}
const fn default_percent_100() -> u16 {
    100
}
const fn default_lyrics_font_weight() -> u16 {
    700
}
const fn default_lyrics_line_height() -> u16 {
    142
}
const fn default_lyrics_letter_spacing() -> i16 {
    -15
}
fn default_lyrics_align() -> String {
    "left".to_owned()
}
const fn default_lyrics_inactive_opacity() -> u8 {
    38
}
fn default_translation_font_family() -> String {
    "same".to_owned()
}
const fn default_translation_font_size() -> u16 {
    72
}
const fn default_translation_font_weight() -> u16 {
    500
}
const fn default_translation_opacity() -> u8 {
    78
}
const fn default_translation_spacing() -> u8 {
    3
}

impl Default for LyricsStyleSettings {
    fn default() -> Self {
        Self {
            lyrics_font_family: default_lyrics_font_family(),
            lyrics_custom_font: String::new(),
            lyrics_font_size: default_percent_100(),
            sidebar_font_size: default_percent_100(),
            lyrics_font_weight: default_lyrics_font_weight(),
            lyrics_line_height: default_lyrics_line_height(),
            lyrics_letter_spacing: default_lyrics_letter_spacing(),
            lyrics_align: default_lyrics_align(),
            lyrics_active_color: String::new(),
            lyrics_inactive_opacity: default_lyrics_inactive_opacity(),
            translation_font_family: default_translation_font_family(),
            translation_custom_font: String::new(),
            translation_font_size: default_translation_font_size(),
            translation_font_weight: default_translation_font_weight(),
            translation_italic: false,
            translation_color: String::new(),
            translation_opacity: default_translation_opacity(),
            translation_spacing: default_translation_spacing(),
        }
    }
}

impl LyricsStyleSettings {
    /// Clamps numeric bounds and sanitizes font/color strings so invalid or unsafe CSS values
    /// can never be persisted or emitted to Spotify.
    #[must_use]
    pub fn sanitized(mut self) -> Self {
        self.lyrics_font_family = normalize_font_preset(&self.lyrics_font_family, false);
        self.lyrics_custom_font = sanitize_custom_font_name(&self.lyrics_custom_font);
        self.lyrics_font_size = self.lyrics_font_size.clamp(70, 180);
        self.sidebar_font_size = self.sidebar_font_size.clamp(70, 160);
        self.lyrics_font_weight = normalize_font_weight(self.lyrics_font_weight, 400, 800, 700);
        self.lyrics_line_height = self.lyrics_line_height.clamp(115, 200);
        self.lyrics_letter_spacing = self.lyrics_letter_spacing.clamp(-40, 120);
        self.lyrics_align = normalize_text_align(&self.lyrics_align);
        self.lyrics_active_color = sanitize_hex_color(&self.lyrics_active_color);
        self.lyrics_inactive_opacity = self.lyrics_inactive_opacity.clamp(15, 85);

        self.translation_font_family = normalize_font_preset(&self.translation_font_family, true);
        self.translation_custom_font = sanitize_custom_font_name(&self.translation_custom_font);
        self.translation_font_size = self.translation_font_size.clamp(50, 120);
        self.translation_font_weight =
            normalize_font_weight(self.translation_font_weight, 400, 700, 500);
        self.translation_color = sanitize_hex_color(&self.translation_color);
        self.translation_opacity = self.translation_opacity.clamp(30, 100);
        self.translation_spacing = self.translation_spacing.clamp(0, 16);
        self
    }

    /// Applies a partial [`LyricsStylePatch`] and returns the sanitized result.
    #[must_use]
    pub fn apply_patch(mut self, patch: &LyricsStylePatch) -> Self {
        if let Some(ref v) = patch.lyrics_font_family {
            self.lyrics_font_family = v.clone();
        }
        if let Some(ref v) = patch.lyrics_custom_font {
            self.lyrics_custom_font = v.clone();
        }
        if let Some(v) = patch.lyrics_font_size {
            self.lyrics_font_size = v;
        }
        if let Some(v) = patch.sidebar_font_size {
            self.sidebar_font_size = v;
        }
        if let Some(v) = patch.lyrics_font_weight {
            self.lyrics_font_weight = v;
        }
        if let Some(v) = patch.lyrics_line_height {
            self.lyrics_line_height = v;
        }
        if let Some(v) = patch.lyrics_letter_spacing {
            self.lyrics_letter_spacing = v;
        }
        if let Some(ref v) = patch.lyrics_align {
            self.lyrics_align = v.clone();
        }
        if let Some(ref v) = patch.lyrics_active_color {
            self.lyrics_active_color = v.clone();
        }
        if let Some(v) = patch.lyrics_inactive_opacity {
            self.lyrics_inactive_opacity = v;
        }
        if let Some(ref v) = patch.translation_font_family {
            self.translation_font_family = v.clone();
        }
        if let Some(ref v) = patch.translation_custom_font {
            self.translation_custom_font = v.clone();
        }
        if let Some(v) = patch.translation_font_size {
            self.translation_font_size = v;
        }
        if let Some(v) = patch.translation_font_weight {
            self.translation_font_weight = v;
        }
        if let Some(v) = patch.translation_italic {
            self.translation_italic = v;
        }
        if let Some(ref v) = patch.translation_color {
            self.translation_color = v.clone();
        }
        if let Some(v) = patch.translation_opacity {
            self.translation_opacity = v;
        }
        if let Some(v) = patch.translation_spacing {
            self.translation_spacing = v;
        }
        self.sanitized()
    }
}

/// Partial JSON patch for [`LyricsStyleSettings`] accepted inside `POST /settings`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LyricsStylePatch {
    #[serde(default)]
    pub lyrics_font_family: Option<String>,
    #[serde(default)]
    pub lyrics_custom_font: Option<String>,
    #[serde(default)]
    pub lyrics_font_size: Option<u16>,
    #[serde(default)]
    pub sidebar_font_size: Option<u16>,
    #[serde(default)]
    pub lyrics_font_weight: Option<u16>,
    #[serde(default)]
    pub lyrics_line_height: Option<u16>,
    #[serde(default)]
    pub lyrics_letter_spacing: Option<i16>,
    #[serde(default)]
    pub lyrics_align: Option<String>,
    #[serde(default)]
    pub lyrics_active_color: Option<String>,
    #[serde(default)]
    pub lyrics_inactive_opacity: Option<u8>,
    #[serde(default)]
    pub translation_font_family: Option<String>,
    #[serde(default)]
    pub translation_custom_font: Option<String>,
    #[serde(default)]
    pub translation_font_size: Option<u16>,
    #[serde(default)]
    pub translation_font_weight: Option<u16>,
    #[serde(default)]
    pub translation_italic: Option<bool>,
    #[serde(default)]
    pub translation_color: Option<String>,
    #[serde(default)]
    pub translation_opacity: Option<u8>,
    #[serde(default)]
    pub translation_spacing: Option<u8>,
}

fn normalize_font_preset(raw: &str, allow_same: bool) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "same" if allow_same => "same".to_owned(),
        "default" => "default".to_owned(),
        "segoe" | "system" => "segoe".to_owned(),
        "geometric" => "geometric".to_owned(),
        "humanist" => "humanist".to_owned(),
        "serif" => "serif".to_owned(),
        "mono" | "monospace" => "mono".to_owned(),
        "custom" => "custom".to_owned(),
        _ => {
            if allow_same {
                "same".to_owned()
            } else {
                "default".to_owned()
            }
        }
    }
}

fn normalize_font_weight(raw: u16, min: u16, max: u16, fallback: u16) -> u16 {
    let clamped = raw.clamp(min, max);
    let rounded = ((clamped + 50) / 100) * 100;
    if rounded >= min && rounded <= max {
        rounded
    } else {
        fallback
    }
}

fn normalize_text_align(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "center" => "center".to_owned(),
        "right" => "right".to_owned(),
        _ => "left".to_owned(),
    }
}

fn sanitize_custom_font_name(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .take(80)
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn sanitize_hex_color(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let hex = trimmed.strip_prefix('#').unwrap_or(trimmed);
    if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("#{}", hex.to_ascii_lowercase())
    } else if hex.len() == 3 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut expanded = String::with_capacity(7);
        expanded.push('#');
        for ch in hex.chars() {
            let lower = ch.to_ascii_lowercase();
            expanded.push(lower);
            expanded.push(lower);
        }
        expanded
    } else {
        String::new()
    }
}

/// Configurable aligner model variant selection policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelVariantPreference {
    /// Auto-select `model_q4.onnx` (~241 MB) on `<= 8 GB` / `< 16 GB` RAM systems and `model.onnx`
    /// (`fp32`) on `>= 16 GB` RAM systems.
    #[default]
    Auto,
    /// Always use 4-bit quantized `model_q4.onnx`.
    Q4,
    /// Always use full-precision `model.onnx` (`fp32`).
    Fp32,
}

impl ModelVariantPreference {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Q4 => "q4",
            Self::Fp32 => "fp32",
        }
    }

    /// Resolves this preference into a concrete [`AlignerModelVariant`] given host physical RAM.
    #[must_use]
    pub const fn resolve_for_ram_bytes(self, total_ram_bytes: u64) -> AlignerModelVariant {
        match self {
            Self::Auto => AlignerModelVariant::recommended_for_ram_bytes(total_ram_bytes),
            Self::Q4 => AlignerModelVariant::Q4,
            Self::Fp32 => AlignerModelVariant::Fp32,
        }
    }
}

impl FromStr for ModelVariantPreference {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "q4" | "model_q4" | "model_q4.onnx" => Ok(Self::Q4),
            "fp32" | "model" | "model.onnx" => Ok(Self::Fp32),
            _ => Err(()),
        }
    }
}

/// Persisted lightweight user preferences stored strictly in `cache.sqlite`'s `settings` table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSettings {
    pub auto_sync_enabled: bool,
    pub model_variant: ModelVariantPreference,
    pub auto_publish_enabled: bool,
    #[serde(default)]
    pub translate_enabled: bool,
    #[serde(default = "default_translate_target_lang")]
    pub translate_target_lang: String,
    #[serde(default = "default_groq_api_base")]
    pub groq_api_base: String,
    #[serde(default = "default_groq_model")]
    pub groq_model: String,
    /// BYOK Groq / OpenAI-compatible API key stored strictly in local SQLite (`settings` table).
    /// Never serialized back in full over HTTP `GET /settings`.
    #[serde(skip_serializing, default)]
    pub groq_api_key: String,
    /// Typography & visual style settings for lyrics and translations across all views.
    #[serde(default)]
    pub style: LyricsStyleSettings,
}

fn default_translate_target_lang() -> String {
    DEFAULT_TRANSLATE_TARGET_LANG.to_owned()
}

fn default_groq_api_base() -> String {
    DEFAULT_GROQ_API_BASE.to_owned()
}

fn default_groq_model() -> String {
    DEFAULT_GROQ_MODEL.to_owned()
}

impl Default for AgentSettings {
    fn default() -> Self {
        Self {
            auto_sync_enabled: true,
            model_variant: ModelVariantPreference::Auto,
            auto_publish_enabled: true,
            translate_enabled: false,
            translate_target_lang: default_translate_target_lang(),
            groq_api_base: default_groq_api_base(),
            groq_model: default_groq_model(),
            groq_api_key: String::new(),
            style: LyricsStyleSettings::default(),
        }
    }
}

/// Public HTTP response view returned by `GET /settings` and `POST /settings`.
///
/// Exposes `has_groq_key` and a masked preview (e.g. `"key_...OiPC"`) instead of echoing the full
/// raw secret back to the browser renderer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingsResponse {
    pub auto_sync_enabled: bool,
    pub model_variant: ModelVariantPreference,
    pub auto_publish_enabled: bool,
    pub translate_enabled: bool,
    pub translate_target_lang: String,
    pub groq_api_base: String,
    pub groq_model: String,
    pub has_groq_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groq_key_preview: Option<String>,
    #[serde(default)]
    pub style: LyricsStyleSettings,
}

impl From<&AgentSettings> for SettingsResponse {
    fn from(s: &AgentSettings) -> Self {
        let trimmed_key = s.groq_api_key.trim();
        let has_groq_key = !trimmed_key.is_empty();
        Self {
            auto_sync_enabled: s.auto_sync_enabled,
            model_variant: s.model_variant,
            auto_publish_enabled: s.auto_publish_enabled,
            translate_enabled: s.translate_enabled,
            translate_target_lang: s.translate_target_lang.clone(),
            groq_api_base: s.groq_api_base.clone(),
            groq_model: s.groq_model.clone(),
            has_groq_key,
            groq_key_preview: mask_api_key(trimmed_key),
            style: s.style.clone(),
        }
    }
}

/// Formats a safe masked preview of an API key (e.g. `"key_...OiPC"`), returning `None` when empty.
#[must_use]
pub fn mask_api_key(key: &str) -> Option<String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() >= 10 {
        let prefix: String = chars[..4].iter().collect();
        let suffix: String = chars[chars.len() - 4..].iter().collect();
        Some(format!("{prefix}...{suffix}"))
    } else if chars.len() >= 4 {
        let suffix: String = chars[chars.len() - 2..].iter().collect();
        Some(format!("***{suffix}"))
    } else {
        Some("***".to_owned())
    }
}

/// CLI action parsed from `lyricsync-agent` command-line arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentCliAction {
    RunDaemon,
    SetGroqKey(String),
}

/// Parses `lyricsync-agent` CLI arguments (supporting `--set-groq-key <KEY>` and
/// `--set-groq-key=<KEY>`).
pub fn parse_agent_cli_args<I, S>(args: I) -> Result<AgentCliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    while let Some(raw) = iter.next() {
        let arg = raw.as_ref();
        if arg == "--set-groq-key" {
            let value = iter
                .next()
                .ok_or_else(|| "missing value after --set-groq-key".to_owned())?;
            return Ok(AgentCliAction::SetGroqKey(value.as_ref().trim().to_owned()));
        }
        if let Some(value) = arg.strip_prefix("--set-groq-key=") {
            return Ok(AgentCliAction::SetGroqKey(value.trim().to_owned()));
        }
    }
    Ok(AgentCliAction::RunDaemon)
}

/// Partial JSON patch accepted by `POST /settings`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SettingsPatch {
    #[serde(default)]
    pub auto_sync_enabled: Option<bool>,
    #[serde(default)]
    pub model_variant: Option<ModelVariantPreference>,
    #[serde(default)]
    pub auto_publish_enabled: Option<bool>,
    #[serde(default)]
    pub translate_enabled: Option<bool>,
    #[serde(default)]
    pub translate_target_lang: Option<String>,
    #[serde(default)]
    pub groq_api_key: Option<String>,
    #[serde(default)]
    pub groq_api_base: Option<String>,
    #[serde(default)]
    pub groq_model: Option<String>,
    #[serde(default)]
    pub style: Option<LyricsStylePatch>,
}

/// Errors returned by [`AgentStorage`].
#[derive(Debug, Error)]
pub enum StorageError {
    #[error(transparent)]
    Cache(#[from] CacheError),

    #[error("sqlite settings error: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// Serialized wrapper owning both [`CacheDb`] (`lyrics_cache`, `track_offsets`) and a lightweight
/// `settings` key-value connection on the exact same `cache.sqlite` file.
pub struct AgentStorage {
    cache: CacheDb,
    settings_conn: Connection,
}

impl AgentStorage {
    /// Opens (or initializes) `cache.sqlite` under `paths.cache_db_path()` with the strict 15 MiB
    /// default quota and creates the `settings` table if absent.
    pub fn open_from_paths(paths: &RuntimePaths) -> Result<Self, StorageError> {
        Self::open_with_quota(paths.cache_db_path(), DEFAULT_MAX_CACHE_BYTES)
    }

    /// Opens (or initializes) `cache.sqlite` at `db_path` with a custom byte quota.
    pub fn open_with_quota(
        db_path: impl AsRef<Path>,
        max_cache_bytes: u64,
    ) -> Result<Self, StorageError> {
        let db_path = db_path.as_ref();
        // Open `CacheDb` first so `PRAGMA auto_vacuum = INCREMENTAL` and `journal_mode = TRUNCATE`
        // are configured cleanly before creating `settings`.
        let cache = CacheDb::open_with_quota(db_path, max_cache_bytes)?;

        let settings_conn = Connection::open(db_path)?;
        settings_conn.pragma_update(None, "busy_timeout", 5000i64)?;
        let current_journal_mode: String =
            settings_conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if !current_journal_mode.eq_ignore_ascii_case("truncate") {
            settings_conn.pragma_update(None, "journal_mode", "TRUNCATE")?;
        }
        settings_conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS settings (
                key   TEXT PRIMARY KEY NOT NULL,
                value TEXT NOT NULL
            );",
        )?;

        Ok(Self {
            cache,
            settings_conn,
        })
    }

    // ------------------------------------------------------------------------
    // Settings key-value table
    // ------------------------------------------------------------------------

    /// Reads a raw string value from the `settings` table.
    pub fn get_raw_setting(&self, key: &str) -> Result<Option<String>, StorageError> {
        Ok(self
            .settings_conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Persists a raw string value into the `settings` table.
    pub fn set_raw_setting(&self, key: &str, value: &str) -> Result<(), StorageError> {
        self.settings_conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Loads strongly-typed [`AgentSettings`] with safe defaults (`auto_sync_enabled = true`).
    pub fn load_settings(&self) -> Result<AgentSettings, StorageError> {
        let mut settings = AgentSettings::default();

        if let Some(raw) = self.get_raw_setting(KEY_AUTO_SYNC_ENABLED)? {
            settings.auto_sync_enabled = parse_bool(&raw, true);
        }
        if let Some(raw) = self.get_raw_setting(KEY_MODEL_VARIANT)?
            && let Ok(pref) = ModelVariantPreference::from_str(&raw)
        {
            settings.model_variant = pref;
        }
        if let Some(raw) = self.get_raw_setting(KEY_AUTO_PUBLISH_ENABLED)? {
            settings.auto_publish_enabled = parse_bool(&raw, true);
        }
        if let Some(raw) = self.get_raw_setting(KEY_TRANSLATE_ENABLED)? {
            settings.translate_enabled = parse_bool(&raw, false);
        }
        if let Some(raw) = self.get_raw_setting(KEY_TRANSLATE_TARGET_LANG)? {
            let norm = normalize_target_lang(&raw);
            if !norm.is_empty() {
                settings.translate_target_lang = norm;
            }
        }
        if let Some(raw) = self.get_raw_setting(KEY_GROQ_API_KEY)? {
            settings.groq_api_key = raw.trim().to_owned();
        }
        if let Some(raw) = self.get_raw_setting(KEY_GROQ_API_BASE)? {
            let trimmed = raw.trim().trim_end_matches('/');
            if !trimmed.is_empty() {
                settings.groq_api_base = trimmed.to_owned();
            }
        }
        if let Some(raw) = self.get_raw_setting(KEY_GROQ_MODEL)? {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                settings.groq_model = trimmed.to_owned();
            }
        }
        if let Some(raw) = self.get_raw_setting(KEY_LYRICS_STYLE)?
            && let Ok(parsed) = serde_json::from_str::<LyricsStyleSettings>(&raw)
        {
            settings.style = parsed.sanitized();
        }

        Ok(settings)
    }

    /// Applies a partial [`SettingsPatch`] atomically and returns the updated [`AgentSettings`].
    pub fn apply_settings_patch(
        &self,
        patch: &SettingsPatch,
    ) -> Result<AgentSettings, StorageError> {
        let mut current = self.load_settings()?;

        if let Some(auto_sync) = patch.auto_sync_enabled {
            current.auto_sync_enabled = auto_sync;
            self.set_raw_setting(
                KEY_AUTO_SYNC_ENABLED,
                if auto_sync { "true" } else { "false" },
            )?;
        }
        if let Some(variant) = patch.model_variant {
            current.model_variant = variant;
            self.set_raw_setting(KEY_MODEL_VARIANT, variant.as_str())?;
        }
        if let Some(auto_publish) = patch.auto_publish_enabled {
            current.auto_publish_enabled = auto_publish;
            self.set_raw_setting(
                KEY_AUTO_PUBLISH_ENABLED,
                if auto_publish { "true" } else { "false" },
            )?;
        }
        if let Some(translate_enabled) = patch.translate_enabled {
            current.translate_enabled = translate_enabled;
            self.set_raw_setting(
                KEY_TRANSLATE_ENABLED,
                if translate_enabled { "true" } else { "false" },
            )?;
        }
        if let Some(ref lang) = patch.translate_target_lang {
            let normalized = normalize_target_lang(lang);
            current.translate_target_lang = normalized.clone();
            self.set_raw_setting(KEY_TRANSLATE_TARGET_LANG, &normalized)?;
        }
        if let Some(ref api_key) = patch.groq_api_key {
            let trimmed = api_key.trim().to_owned();
            current.groq_api_key = trimmed.clone();
            self.set_raw_setting(KEY_GROQ_API_KEY, &trimmed)?;
        }
        if let Some(ref api_base) = patch.groq_api_base {
            let trimmed = api_base.trim().trim_end_matches('/');
            let effective = if trimmed.is_empty() {
                DEFAULT_GROQ_API_BASE.to_owned()
            } else {
                trimmed.to_owned()
            };
            current.groq_api_base = effective.clone();
            self.set_raw_setting(KEY_GROQ_API_BASE, &effective)?;
        }
        if let Some(ref model) = patch.groq_model {
            let trimmed = model.trim();
            let effective = if trimmed.is_empty() {
                DEFAULT_GROQ_MODEL.to_owned()
            } else {
                trimmed.to_owned()
            };
            current.groq_model = effective.clone();
            self.set_raw_setting(KEY_GROQ_MODEL, &effective)?;
        }
        if let Some(ref style_patch) = patch.style {
            current.style = current.style.apply_patch(style_patch);
            if let Ok(serialized) = serde_json::to_string(&current.style) {
                self.set_raw_setting(KEY_LYRICS_STYLE, &serialized)?;
            }
        }

        Ok(current)
    }

    /// Persists the user's BYOK Groq / OpenAI-compatible API key directly into `settings`.
    pub fn set_groq_api_key(&self, key: &str) -> Result<(), StorageError> {
        self.set_raw_setting(KEY_GROQ_API_KEY, key.trim())
    }

    /// Toggles `auto_sync_enabled` in SQLite and returns the new boolean value.
    pub fn toggle_auto_sync(&self) -> Result<bool, StorageError> {
        let current = self.load_settings()?;
        let next = !current.auto_sync_enabled;
        self.set_raw_setting(KEY_AUTO_SYNC_ENABLED, if next { "true" } else { "false" })?;
        Ok(next)
    }

    /// Reads the last `yt-dlp` weekly update check timestamp (Unix seconds).
    pub fn get_yt_dlp_last_check_unix(&self) -> Result<Option<i64>, StorageError> {
        Ok(self
            .get_raw_setting(KEY_YT_DLP_LAST_CHECK_UNIX)?
            .and_then(|s| s.parse::<i64>().ok()))
    }

    /// Persists the `yt-dlp` weekly update check timestamp (Unix seconds).
    pub fn set_yt_dlp_last_check_unix(&self, unix_secs: i64) -> Result<(), StorageError> {
        self.set_raw_setting(KEY_YT_DLP_LAST_CHECK_UNIX, &unix_secs.to_string())
    }

    /// Reads the last installed `yt-dlp` release version tag.
    pub fn get_yt_dlp_version(&self) -> Result<Option<String>, StorageError> {
        self.get_raw_setting(KEY_YT_DLP_VERSION)
    }

    /// Persists the installed `yt-dlp` release version tag.
    pub fn set_yt_dlp_version(&self, version: &str) -> Result<(), StorageError> {
        self.set_raw_setting(KEY_YT_DLP_VERSION, version)
    }

    // ------------------------------------------------------------------------
    // CacheDb delegation (`lyrics_cache` + `track_offsets`)
    // ------------------------------------------------------------------------

    pub fn put_lyrics(&self, entry: &NewLyricsCacheEntry) -> Result<(), StorageError> {
        Ok(self.cache.put_lyrics(entry)?)
    }

    pub fn get_lyrics(&self, spotify_uri: &str) -> Result<Option<CachedLyrics>, StorageError> {
        Ok(self.cache.get_lyrics(spotify_uri)?)
    }

    pub fn mark_published(&self, spotify_uri: &str) -> Result<bool, StorageError> {
        Ok(self.cache.mark_published(spotify_uri)?)
    }

    pub fn delete_lyrics(&self, spotify_uri: &str) -> Result<bool, StorageError> {
        Ok(self.cache.delete_lyrics(spotify_uri)?)
    }

    pub fn total_lyrics_cache_bytes(&self) -> Result<u64, StorageError> {
        Ok(self.cache.total_lyrics_cache_bytes()?)
    }

    pub fn put_translation(&self, entry: &NewTranslationCacheEntry) -> Result<(), StorageError> {
        Ok(self.cache.put_translation(entry)?)
    }

    pub fn get_translation(
        &self,
        spotify_uri: &str,
        target_lang: &str,
        lines_hash: &str,
    ) -> Result<Option<CachedTranslation>, StorageError> {
        Ok(self
            .cache
            .get_translation(spotify_uri, target_lang, lines_hash)?)
    }

    pub fn delete_translation(
        &self,
        spotify_uri: &str,
        target_lang: &str,
        lines_hash: &str,
    ) -> Result<bool, StorageError> {
        Ok(self
            .cache
            .delete_translation(spotify_uri, target_lang, lines_hash)?)
    }

    pub fn total_translations_cache_bytes(&self) -> Result<u64, StorageError> {
        Ok(self.cache.total_translations_cache_bytes()?)
    }

    pub fn translations_cache_count(&self) -> Result<u64, StorageError> {
        Ok(self.cache.translations_cache_count()?)
    }

    pub fn set_track_offset(&self, spotify_uri: &str, offset_ms: i64) -> Result<(), StorageError> {
        Ok(self.cache.set_track_offset(spotify_uri, offset_ms)?)
    }

    pub fn get_track_offset(&self, spotify_uri: &str) -> Result<Option<i64>, StorageError> {
        Ok(self.cache.get_track_offset(spotify_uri)?)
    }

    pub fn run_cleanup<F>(
        &mut self,
        confirm_lrclib_serves: Option<F>,
    ) -> Result<CleanupReport, StorageError>
    where
        F: FnMut(&str) -> bool,
    {
        Ok(self.cache.run_cleanup(confirm_lrclib_serves)?)
    }
}

fn parse_bool(raw: &str, default: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => true,
        "false" | "0" | "no" | "off" => false,
        _ => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_persist_inside_cache_sqlite_without_wal_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("cache.sqlite");

        {
            let storage = AgentStorage::open_with_quota(&db_path, DEFAULT_MAX_CACHE_BYTES).unwrap();
            let defaults = storage.load_settings().unwrap();
            assert!(defaults.auto_sync_enabled);
            assert_eq!(defaults.model_variant, ModelVariantPreference::Auto);
            assert!(defaults.auto_publish_enabled);

            let updated = storage
                .apply_settings_patch(&SettingsPatch {
                    auto_sync_enabled: Some(false),
                    model_variant: Some(ModelVariantPreference::Q4),
                    auto_publish_enabled: None,
                    ..Default::default()
                })
                .unwrap();
            assert!(!updated.auto_sync_enabled);
            assert_eq!(updated.model_variant, ModelVariantPreference::Q4);
            assert!(updated.auto_publish_enabled);
        }

        // Reopen from disk and confirm persistence + zero WAL/SHM clutter.
        let mut reopened =
            AgentStorage::open_with_quota(&db_path, DEFAULT_MAX_CACHE_BYTES).unwrap();
        let loaded = reopened.load_settings().unwrap();
        assert!(!loaded.auto_sync_enabled);
        assert_eq!(loaded.model_variant, ModelVariantPreference::Q4);
        assert!(loaded.auto_publish_enabled);

        assert!(reopened.toggle_auto_sync().unwrap());
        assert!(reopened.load_settings().unwrap().auto_sync_enabled);

        // Cleanup must not drop settings table.
        let _ = reopened.run_cleanup(None::<fn(&str) -> bool>).unwrap();
        assert!(reopened.load_settings().unwrap().auto_sync_enabled);

        assert!(!tmp.path().join("cache.sqlite-wal").exists());
        assert!(!tmp.path().join("cache.sqlite-shm").exists());
    }

    #[test]
    fn model_variant_auto_selects_q4_for_8gb_and_fp32_for_16gb() {
        const GIB: u64 = 1024 * 1024 * 1024;
        assert_eq!(
            ModelVariantPreference::Auto.resolve_for_ram_bytes(8 * GIB),
            AlignerModelVariant::Q4
        );
        assert_eq!(
            ModelVariantPreference::Auto.resolve_for_ram_bytes(4 * GIB),
            AlignerModelVariant::Q4
        );
        assert_eq!(
            ModelVariantPreference::Auto.resolve_for_ram_bytes(16 * GIB),
            AlignerModelVariant::Fp32
        );
        assert_eq!(
            ModelVariantPreference::Auto.resolve_for_ram_bytes(32 * GIB),
            AlignerModelVariant::Fp32
        );
        assert_eq!(
            ModelVariantPreference::Q4.resolve_for_ram_bytes(64 * GIB),
            AlignerModelVariant::Q4
        );
        assert_eq!(
            ModelVariantPreference::Fp32.resolve_for_ram_bytes(8 * GIB),
            AlignerModelVariant::Fp32
        );
    }

    #[test]
    fn translation_settings_masking_and_cli_key_parsing() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("cache.sqlite");
        let storage = AgentStorage::open_with_quota(&db_path, DEFAULT_MAX_CACHE_BYTES).unwrap();

        let defaults = storage.load_settings().unwrap();
        assert!(!defaults.translate_enabled);
        assert_eq!(defaults.translate_target_lang, "ru");
        assert_eq!(defaults.groq_api_base, "https://api.groq.com/openai/v1");
        assert_eq!(defaults.groq_model, "openai/gpt-oss-120b");
        assert!(defaults.groq_api_key.is_empty());

        let pub_default = SettingsResponse::from(&defaults);
        assert!(!pub_default.has_groq_key);
        assert_eq!(pub_default.groq_key_preview, None);

        let updated = storage
            .apply_settings_patch(&SettingsPatch {
                translate_enabled: Some(true),
                translate_target_lang: Some("PL".to_owned()),
                groq_api_key: Some("fake_1234567890ABCD".to_owned()),
                groq_api_base: Some("https://example.invalid/v1/".to_owned()),
                groq_model: Some("qwen/qwen3.8-27b".to_owned()),
                ..Default::default()
            })
            .unwrap();
        assert!(updated.translate_enabled);
        assert_eq!(updated.translate_target_lang, "pl");
        assert_eq!(updated.groq_api_base, "https://example.invalid/v1");
        assert_eq!(updated.groq_model, "qwen/qwen3.8-27b");
        assert_eq!(updated.groq_api_key, "fake_1234567890ABCD");

        let pub_view = SettingsResponse::from(&updated);
        assert!(pub_view.has_groq_key);
        assert_eq!(pub_view.groq_key_preview.as_deref(), Some("fake...ABCD"));
        let serialized = serde_json::to_string(&pub_view).unwrap();
        assert!(!serialized.contains("1234567890"));

        // CLI helper parses both separate and `=` forms cleanly.
        assert_eq!(
            parse_agent_cli_args(["--set-groq-key", "demo-token"]).unwrap(),
            AgentCliAction::SetGroqKey("demo-token".to_owned())
        );
        assert_eq!(
            parse_agent_cli_args(["--set-groq-key=demo-token-2"]).unwrap(),
            AgentCliAction::SetGroqKey("demo-token-2".to_owned())
        );
        assert_eq!(
            parse_agent_cli_args(Vec::<&str>::new()).unwrap(),
            AgentCliAction::RunDaemon
        );
        assert!(parse_agent_cli_args(["--set-groq-key"]).is_err());
    }

    #[test]
    fn lyrics_style_settings_sanitize_and_persist_in_sqlite() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("cache.sqlite");

        {
            let storage = AgentStorage::open_with_quota(&db_path, DEFAULT_MAX_CACHE_BYTES).unwrap();
            let defaults = storage.load_settings().unwrap();
            assert_eq!(defaults.style, LyricsStyleSettings::default());
            assert_eq!(defaults.style.lyrics_font_family, "default");
            assert_eq!(defaults.style.lyrics_font_size, 100);
            assert_eq!(defaults.style.sidebar_font_size, 100);
            assert_eq!(defaults.style.translation_font_size, 72);

            let updated = storage
                .apply_settings_patch(&SettingsPatch {
                    style: Some(LyricsStylePatch {
                        lyrics_font_family: Some("custom".to_owned()),
                        lyrics_custom_font: Some("  Rubik; } body { color:red  ".to_owned()),
                        lyrics_font_size: Some(250), // clamped to 180
                        sidebar_font_size: Some(50), // clamped to 70
                        lyrics_font_weight: Some(740), // rounded to 700
                        lyrics_line_height: Some(165),
                        lyrics_letter_spacing: Some(25),
                        lyrics_align: Some("CENTER".to_owned()),
                        lyrics_active_color: Some("#1DB954".to_owned()),
                        lyrics_inactive_opacity: Some(50),
                        translation_font_family: Some("serif".to_owned()),
                        translation_font_size: Some(85),
                        translation_font_weight: Some(600),
                        translation_italic: Some(true),
                        translation_color: Some("f0a".to_owned()),
                        translation_opacity: Some(90),
                        translation_spacing: Some(6),
                        ..Default::default()
                    }),
                    ..Default::default()
                })
                .unwrap();

            assert_eq!(updated.style.lyrics_font_family, "custom");
            assert_eq!(updated.style.lyrics_custom_font, "Rubik body colorred");
            assert_eq!(updated.style.lyrics_font_size, 180);
            assert_eq!(updated.style.sidebar_font_size, 70);
            assert_eq!(updated.style.lyrics_font_weight, 700);
            assert_eq!(updated.style.lyrics_line_height, 165);
            assert_eq!(updated.style.lyrics_letter_spacing, 25);
            assert_eq!(updated.style.lyrics_align, "center");
            assert_eq!(updated.style.lyrics_active_color, "#1db954");
            assert_eq!(updated.style.lyrics_inactive_opacity, 50);
            assert_eq!(updated.style.translation_font_family, "serif");
            assert_eq!(updated.style.translation_font_size, 85);
            assert_eq!(updated.style.translation_font_weight, 600);
            assert!(updated.style.translation_italic);
            assert_eq!(updated.style.translation_color, "#ff00aa");
            assert_eq!(updated.style.translation_opacity, 90);
            assert_eq!(updated.style.translation_spacing, 6);
        }

        // Reopen and verify persistence + partial patch preservation
        let reopened = AgentStorage::open_with_quota(&db_path, DEFAULT_MAX_CACHE_BYTES).unwrap();
        let loaded = reopened.load_settings().unwrap();
        assert_eq!(loaded.style.lyrics_align, "center");
        assert_eq!(loaded.style.lyrics_active_color, "#1db954");
        assert!(loaded.style.translation_italic);

        let patched = reopened
            .apply_settings_patch(&SettingsPatch {
                style: Some(LyricsStylePatch {
                    lyrics_active_color: Some("not-a-color".to_owned()),
                    sidebar_font_size: Some(125),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(patched.style.lyrics_active_color, "");
        assert_eq!(patched.style.sidebar_font_size, 125);
        assert_eq!(patched.style.lyrics_align, "center");
    }
}
