//! All-languages per-token script detector, tokenizer, and CTC romanizer targeting the
//! 31-character `mms-300m-1130-forced-aligner` alphabet (`[a-z']` plus `<star>`).
//!
//! Design invariants:
//! - Script detection is strictly **per token** (never per whole song) so mixed-language
//!   lines (RU+EN, JP+EN, KO+EN, AR+EN, ZH+EN, TH+EN) work seamlessly.
//! - Bidirectional mapping between original display tokens (with punctuation, capitalization,
//!   original digits, BiDi marks, and trailing spaces) and CTC spans is lossless: concatenating
//!   `line.tokens[i].display` always equals `line.text` verbatim.
//! - Spaceless scripts (Japanese, Chinese, Thai, Lao, Khmer, Myanmar) NEVER receive artificial
//!   inter-token spaces in `display` / `Lyricsfile` output.
//! - External Japanese (`ipadic-v{SCHEMA}`) and Korean (`ko-dic-v{SCHEMA}`) dictionaries are
//!   lazily `mmap`-loaded via `lindera`; when absent in strict mode, `MissingDictionary` is
//!   signaled so `lyricsync-agent` can download them on-demand.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::BufReader;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use icu_segmenter::WordSegmenter;
use jieba_rs::Jieba;
use lindera::dictionary::load_fs_dictionary_with_options;
use lindera::mode::Mode;
use lindera::segmenter::Segmenter;
use pinyin::ToPinyin;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uroman::{Uroman, rom_format};

use crate::clean::{NumberAlignment, STAR_TOKEN, classify_number_for_alignment, clean_lyrics};

/// Built dictionary schema version required by the linked `lindera` crate.
pub const LINDERA_DICT_SCHEMA_VERSION: u32 =
    lindera::dictionary::core::metadata::DICTIONARY_FORMAT_VERSION;

/// Schema version for optional external Chinese phrase/heteronym dictionaries (`cache/dicts/zh-v{SCHEMA}/`).
pub const ZH_DICT_SCHEMA_VERSION: u32 = 1;

/// Returns the versioned directory name for the lazy external Japanese IPADIC dictionary
/// (e.g. `"ipadic-v3"`).
#[must_use]
pub fn ipadic_dict_id() -> String {
    format!("ipadic-v{LINDERA_DICT_SCHEMA_VERSION}")
}

/// Returns the versioned directory name for the lazy external Korean `ko-dic` dictionary
/// (e.g. `"ko-dic-v3"`).
#[must_use]
pub fn ko_dic_dict_id() -> String {
    format!("ko-dic-v{LINDERA_DICT_SCHEMA_VERSION}")
}

/// Returns the versioned directory name for the optional external Chinese phrase dictionary
/// (e.g. `"zh-v1"`).
#[must_use]
pub fn zh_dict_id() -> String {
    format!("zh-v{ZH_DICT_SCHEMA_VERSION}")
}

/// Errors returned during tokenization and romanization.
#[derive(Debug, Error)]
pub enum RomanizeError {
    /// A lazy external dictionary under `cache/dicts/<dict_id>/` has not been downloaded yet.
    /// The local agent catches this signal and downloads the versioned dictionary on demand.
    #[error("missing external dictionary: {0}")]
    MissingDictionary(String),

    /// An external dictionary directory exists on disk but failed to `mmap`-load or execute.
    #[error("failed to load or run dictionary {dict_id} at {path}: {message}")]
    DictionaryLoad {
        dict_id: String,
        path: PathBuf,
        message: String,
    },
}

/// Behavior when a lazy external dictionary (`ipadic-v{SCHEMA}` or `ko-dic-v{SCHEMA}`) is missing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingDictionaryPolicy {
    /// Return `Err(RomanizeError::MissingDictionary("ipadic-v{SCHEMA}"))` (or `"ko-dic-v{SCHEMA}"`)
    /// so `lyricsync-agent` downloads it on-demand.
    SignalMissing,
    /// Fall back to pure-Rust built-in handling when external dictionaries are not present on disk.
    Fallback,
}

/// Configuration for [`Romanizer`].
#[derive(Debug, Clone)]
pub struct RomanizerConfig {
    /// Directory containing versioned lazy dictionaries (typically `RuntimePaths::dicts_dir()`,
    /// i.e. `%LOCALAPPDATA%\LyricSync\cache\dicts`).
    pub dicts_dir: Option<PathBuf>,
    /// Policy when `ipadic-v{SCHEMA}` or `ko-dic-v{SCHEMA}` is not yet present on disk.
    pub missing_dictionary_policy: MissingDictionaryPolicy,
    /// Optional BCP-47 / ISO-639 language hint (e.g. `"en"`, `"ja"`, `"zh"`, `"ru"`, `"es"`).
    pub lang_hint: Option<String>,
    /// Allow internal `<star>` transitions for unwritten vowels in unvocalized abjads
    /// (Arabic, Hebrew, Urdu, Persian). Enabled by default.
    pub abjad_internal_star_vowels: bool,
}

impl Default for RomanizerConfig {
    fn default() -> Self {
        Self {
            dicts_dir: None,
            missing_dictionary_policy: MissingDictionaryPolicy::SignalMissing,
            lang_hint: None,
            abjad_internal_star_vowels: true,
        }
    }
}

/// Primary Unicode script detected for a single token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenScript {
    Latin,
    Cyrillic,
    Greek,
    Arabic,
    Hebrew,
    Indic,
    Thai,
    Lao,
    Khmer,
    Myanmar,
    Japanese,
    Korean,
    Chinese,
    Numeric,
    Punctuation,
    Other,
}

impl TokenScript {
    /// Returns `true` for unvocalized abjad scripts (Arabic/Persian/Urdu and Hebrew).
    #[must_use]
    pub const fn is_abjad(self) -> bool {
        matches!(self, Self::Arabic | Self::Hebrew)
    }

    /// Returns `true` for Southeast Asian scripts segmented via `icu_segmenter`.
    #[must_use]
    pub const fn is_sea_spaceless(self) -> bool {
        matches!(self, Self::Thai | Self::Lao | Self::Khmer | Self::Myanmar)
    }

    /// Returns the ISO 639-3 language code passed to `uroman` when applicable.
    #[must_use]
    pub const fn uroman_lcode(self) -> Option<&'static str> {
        match self {
            Self::Arabic => Some("ara"),
            Self::Hebrew => Some("heb"),
            Self::Greek => Some("ell"),
            Self::Thai => Some("tha"),
            Self::Lao => Some("lao"),
            Self::Khmer => Some("khm"),
            Self::Myanmar => Some("mya"),
            Self::Japanese => Some("jpn"),
            Self::Chinese => Some("zho"),
            _ => None,
        }
    }
}

/// One symbol from the 31-character `mms-300m-1130` CTC alphabet (`[a-z']` plus `<star>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CtcSymbol {
    /// Strictly lowercase ASCII `'a'..='z'` or `'\''`.
    Char(char),
    /// `<star>` wildcard transition token.
    Star,
}

/// A single display token paired with its aligned CTC representation and span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlignedToken {
    /// Zero-based line index in [`TokenizedLyrics::lines`].
    pub line_index: usize,
    /// Zero-based token index inside [`TokenizedLine::tokens`].
    pub token_index: usize,
    /// Exact display text preserving punctuation, capitalization, original digits, BiDi controls,
    /// and original trailing whitespace for spaced scripts (zero invented spaces for CJK/SEA).
    pub display: String,
    /// Byte offset range `[start, end)` of `display` inside `line.text`.
    pub line_byte_range: Range<usize>,
    /// Detected script for this specific token.
    pub script: TokenScript,
    /// Sanitized CTC string strictly built from `[a-z']` and `<star>`.
    pub ctc_text: String,
    /// Parsed sequence of `mms-300m-1130` CTC alphabet symbols (always non-empty).
    pub ctc_symbols: Vec<CtcSymbol>,
    /// Range `[start, end)` into [`TokenizedLyrics::ctc_tokens`].
    pub ctc_span: Range<usize>,
}

/// One tokenized lyric line with lossless display tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenizedLine {
    pub line_index: usize,
    pub text: String,
    pub tokens: Vec<AlignedToken>,
}

impl TokenizedLine {
    /// Reconstructs the line by concatenating all display tokens verbatim.
    #[must_use]
    pub fn reconstructed_text(&self) -> String {
        self.tokens.iter().map(|t| t.display.as_str()).collect()
    }
}

/// Complete tokenization & romanization output ready for CTC forced alignment and `Lyricsfile` reconstruction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenizedLyrics {
    /// Cleaned text with structural tags stripped and typographic Unicode normalized.
    pub cleaned_text: String,
    /// `true` when unexpanded repeat markers (`x2`, `×2`, `x4`, `(2x)`, etc.) were found.
    pub has_unexpanded_repeats: bool,
    /// List of detected repeat markers.
    pub unexpanded_repeat_markers: Vec<String>,
    /// Tokenized lines preserving exact display tokens and bidirectional spans.
    pub lines: Vec<TokenizedLine>,
    /// Flattened CTC token sequence fed to `mms-300m-1130-forced-aligner`.
    pub ctc_tokens: Vec<String>,
    /// Exact reverse lookup from each index in `ctc_tokens` back to `(line_index, token_index)`.
    pub ctc_to_display: Vec<(usize, usize)>,
}

impl TokenizedLyrics {
    /// Looks up the display [`AlignedToken`] corresponding to a flattened CTC token index.
    #[must_use]
    pub fn display_token_for_ctc(&self, ctc_index: usize) -> Option<&AlignedToken> {
        let &(line_idx, tok_idx) = self.ctc_to_display.get(ctc_index)?;
        self.lines.get(line_idx)?.tokens.get(tok_idx)
    }

    /// Returns the flattened CTC token slice belonging to a given display token.
    #[must_use]
    pub fn ctc_slice_for_display(&self, token: &AlignedToken) -> &[String] {
        &self.ctc_tokens[token.ctc_span.clone()]
    }
}

struct ZhEngine {
    jieba: Jieba,
    phrase_pinyin: HashMap<String, String>,
}

/// Byte range relative to a script run core paired with its sanitized CTC symbol sequence.
type SubTokenPiece = (Range<usize>, Vec<CtcSymbol>);

/// Multilingual tokenizer & romanizer holding lazily `mmap`-loaded dictionaries.
pub struct Romanizer {
    config: RomanizerConfig,
    uroman: Uroman,
    ipadic: RwLock<Option<Arc<Segmenter>>>,
    ko_dic: RwLock<Option<Arc<Segmenter>>>,
    zh_engine: RwLock<Option<Arc<ZhEngine>>>,
}

impl Romanizer {
    /// Creates a new [`Romanizer`] with the given configuration.
    #[must_use]
    pub fn new(config: RomanizerConfig) -> Self {
        Self {
            config,
            uroman: Uroman::new(),
            ipadic: RwLock::new(None),
            ko_dic: RwLock::new(None),
            zh_engine: RwLock::new(None),
        }
    }

    /// Creates a production [`Romanizer`] backed by `dicts_dir` (e.g. `RuntimePaths::dicts_dir()`)
    /// with `MissingDictionaryPolicy::SignalMissing`.
    #[must_use]
    pub fn with_dicts_dir(dicts_dir: impl Into<PathBuf>) -> Self {
        Self::new(RomanizerConfig {
            dicts_dir: Some(dicts_dir.into()),
            missing_dictionary_policy: MissingDictionaryPolicy::SignalMissing,
            ..RomanizerConfig::default()
        })
    }

    /// Creates a [`Romanizer`] configured with `MissingDictionaryPolicy::Fallback` and an optional
    /// language hint (convenient when external CJK dictionaries are not installed).
    #[must_use]
    pub fn with_fallback(lang_hint: Option<&str>) -> Self {
        Self::new(RomanizerConfig {
            dicts_dir: None,
            missing_dictionary_policy: MissingDictionaryPolicy::Fallback,
            lang_hint: lang_hint.map(ToOwned::to_owned),
            abjad_internal_star_vowels: true,
        })
    }

    /// Returns the active [`RomanizerConfig`].
    #[must_use]
    pub fn config(&self) -> &RomanizerConfig {
        &self.config
    }

    /// Cleans, tokenizes, detects scripts per token, and romanizes `raw_lyrics` into a
    /// bidirectional display <-> CTC structure.
    pub fn tokenize_lyrics(
        &self,
        raw_lyrics: &str,
        lang_hint_override: Option<&str>,
    ) -> Result<TokenizedLyrics, RomanizeError> {
        let cleaned = clean_lyrics(raw_lyrics);
        let effective_lang = lang_hint_override.or(self.config.lang_hint.as_deref());

        let mut tokenized_lines = Vec::with_capacity(cleaned.lines.len());
        let mut ctc_tokens = Vec::new();
        let mut ctc_to_display = Vec::new();

        for (line_index, line) in cleaned.lines.iter().enumerate() {
            let line_tokens = self.tokenize_line(
                line_index,
                line,
                effective_lang,
                &mut ctc_tokens,
                &mut ctc_to_display,
            )?;
            tokenized_lines.push(TokenizedLine {
                line_index,
                text: line.clone(),
                tokens: line_tokens,
            });
        }

        Ok(TokenizedLyrics {
            cleaned_text: cleaned.text,
            has_unexpanded_repeats: cleaned.has_unexpanded_repeats,
            unexpanded_repeat_markers: cleaned.unexpanded_repeat_markers,
            lines: tokenized_lines,
            ctc_tokens,
            ctc_to_display,
        })
    }

    fn tokenize_line(
        &self,
        line_index: usize,
        line: &str,
        lang_hint: Option<&str>,
        ctc_tokens: &mut Vec<String>,
        ctc_to_display: &mut Vec<(usize, usize)>,
    ) -> Result<Vec<AlignedToken>, RomanizeError> {
        let line_has_kana = line.chars().any(is_kana);
        let hint_is_ja = lang_hint.is_some_and(|l| {
            let low = l.to_ascii_lowercase();
            low == "ja" || low == "jp" || low == "jpn" || low.starts_with("ja-")
        });
        let han_is_japanese = line_has_kana || hint_is_ja;
        let line_digit_lang = infer_line_digit_lang(line, lang_hint, han_is_japanese);

        let raw_runs = split_line_into_script_runs(line, han_is_japanese);
        let mut tokens: Vec<AlignedToken> = Vec::new();

        for run in raw_runs {
            let display_full = &line[run.byte_range.clone()];
            let core = &line[run.core_range.clone()];

            match run.script {
                TokenScript::Numeric => {
                    let ctc_symbols = match classify_number_for_alignment(
                        core,
                        line_digit_lang.as_deref(),
                    ) {
                        NumberAlignment::SpokenWord(word) => sanitize_to_ctc_symbols(&word),
                        NumberAlignment::WildcardStar | NumberAlignment::NotNumeric => {
                            vec![CtcSymbol::Star]
                        }
                    };
                    push_aligned_token(
                        &mut tokens,
                        ctc_tokens,
                        ctc_to_display,
                        line_index,
                        display_full.to_owned(),
                        run.byte_range,
                        TokenScript::Numeric,
                        ctc_symbols,
                    );
                }
                TokenScript::Punctuation => {
                    // Isolated punctuation without any preceding token emits `<star>`;
                    // otherwise raw run builder already merges standalone punctuation cleanly.
                    push_aligned_token(
                        &mut tokens,
                        ctc_tokens,
                        ctc_to_display,
                        line_index,
                        display_full.to_owned(),
                        run.byte_range,
                        TokenScript::Punctuation,
                        vec![CtcSymbol::Star],
                    );
                }
                TokenScript::Thai | TokenScript::Lao | TokenScript::Khmer | TokenScript::Myanmar => {
                    let sub_spans = segment_sea_with_icu(core);
                    emit_sub_ranges_from_line(
                        line,
                        &mut tokens,
                        ctc_tokens,
                        ctc_to_display,
                        line_index,
                        run.byte_range,
                        run.core_range,
                        run.script,
                        sub_spans,
                        |sub| {
                            let rom = self.uroman_word(sub, run.script.uroman_lcode());
                            sanitize_to_ctc_symbols(&rom)
                        },
                    );
                }
                TokenScript::Japanese => {
                    let pieces = self.segment_and_romanize_japanese(core)?;
                    emit_pieces_from_line(
                        line,
                        &mut tokens,
                        ctc_tokens,
                        ctc_to_display,
                        line_index,
                        run.byte_range,
                        run.core_range,
                        TokenScript::Japanese,
                        pieces,
                    );
                }
                TokenScript::Korean => {
                    let pieces = self.segment_and_romanize_korean(core)?;
                    emit_pieces_from_line(
                        line,
                        &mut tokens,
                        ctc_tokens,
                        ctc_to_display,
                        line_index,
                        run.byte_range,
                        run.core_range,
                        TokenScript::Korean,
                        pieces,
                    );
                }
                TokenScript::Chinese => {
                    let pieces = self.segment_and_romanize_chinese(core)?;
                    emit_pieces_from_line(
                        line,
                        &mut tokens,
                        ctc_tokens,
                        ctc_to_display,
                        line_index,
                        run.byte_range,
                        run.core_range,
                        TokenScript::Chinese,
                        pieces,
                    );
                }
                TokenScript::Arabic | TokenScript::Hebrew => {
                    let ctc_symbols = self.romanize_abjad_word(core, run.script);
                    push_aligned_token(
                        &mut tokens,
                        ctc_tokens,
                        ctc_to_display,
                        line_index,
                        display_full.to_owned(),
                        run.byte_range,
                        run.script,
                        ctc_symbols,
                    );
                }
                TokenScript::Latin
                | TokenScript::Cyrillic
                | TokenScript::Greek
                | TokenScript::Indic
                | TokenScript::Other => {
                    let lcode = uroman_lcode_for_token(run.script, lang_hint);
                    let rom = self.uroman_word(core, lcode);
                    let ctc_symbols = sanitize_to_ctc_symbols(&rom);
                    push_aligned_token(
                        &mut tokens,
                        ctc_tokens,
                        ctc_to_display,
                        line_index,
                        display_full.to_owned(),
                        run.byte_range,
                        run.script,
                        ctc_symbols,
                    );
                }
            }
        }

        Ok(tokens)
    }

    fn uroman_word(&self, word: &str, lcode: Option<&str>) -> String {
        // Strip BiDi control characters before passing to uroman (they remain intact in `display`).
        let clean: String = word.chars().filter(|&c| !is_bidi_control(c)).collect();
        if clean.is_empty() {
            return String::new();
        }
        self.uroman
            .romanize_string::<rom_format::Str>(&clean, lcode)
            .to_string()
    }

    fn romanize_abjad_word(&self, core: &str, script: TokenScript) -> Vec<CtcSymbol> {
        let unvocalized = is_unvocalized_abjad(core, script);
        let lcode = match script {
            TokenScript::Arabic => Some(detect_perso_arabic_lcode(core)),
            TokenScript::Hebrew => Some("heb"),
            _ => script.uroman_lcode(),
        };
        let raw_rom = self.uroman_word(core, lcode);
        let base = sanitize_to_ctc_symbols(&raw_rom);

        if !self.config.abjad_internal_star_vowels || !unvocalized {
            return base;
        }

        inject_abjad_internal_stars(&base)
    }

    /// Lazily `mmap`-loads an external Lindera dictionary from `cache/dicts/<dict_id>/`.
    fn get_or_load_lindera(
        &self,
        slot: &RwLock<Option<Arc<Segmenter>>>,
        dict_id: String,
    ) -> Result<Option<Arc<Segmenter>>, RomanizeError> {
        if let Ok(guard) = slot.read()
            && let Some(seg) = guard.as_ref()
        {
            return Ok(Some(Arc::clone(seg)));
        }

        let Some(dicts_dir) = self.config.dicts_dir.as_ref() else {
            return match self.config.missing_dictionary_policy {
                MissingDictionaryPolicy::SignalMissing => {
                    Err(RomanizeError::MissingDictionary(dict_id))
                }
                MissingDictionaryPolicy::Fallback => Ok(None),
            };
        };

        let dir_path = dicts_dir.join(&dict_id);
        let metadata_path = dir_path.join("metadata.json");
        if !dir_path.is_dir() || !metadata_path.is_file() {
            return match self.config.missing_dictionary_policy {
                MissingDictionaryPolicy::SignalMissing => {
                    Err(RomanizeError::MissingDictionary(dict_id))
                }
                MissingDictionaryPolicy::Fallback => Ok(None),
            };
        }

        // Load external dictionary using `mmap` (`use_mmap = true`).
        let dictionary = load_fs_dictionary_with_options(&dir_path, true).map_err(|err| {
            RomanizeError::DictionaryLoad {
                dict_id: dict_id.clone(),
                path: dir_path.clone(),
                message: err.to_string(),
            }
        })?;
        let segmenter = Arc::new(Segmenter::new(Mode::Normal, dictionary, None));

        if let Ok(mut guard) = slot.write() {
            *guard = Some(Arc::clone(&segmenter));
        }

        Ok(Some(segmenter))
    }

    fn segment_and_romanize_japanese(
        &self,
        core: &str,
    ) -> Result<Vec<SubTokenPiece>, RomanizeError> {
        let dict_id = ipadic_dict_id();
        if let Some(segmenter) = self.get_or_load_lindera(&self.ipadic, dict_id.clone())? {
            let mut tokens = segmenter.segment(Cow::Borrowed(core)).map_err(|err| {
                RomanizeError::DictionaryLoad {
                    dict_id,
                    path: self
                        .config
                        .dicts_dir
                        .as_deref()
                        .unwrap_or_else(|| Path::new(""))
                        .join(ipadic_dict_id()),
                    message: err.to_string(),
                }
            })?;

            let mut out = Vec::with_capacity(tokens.len());
            let mut cursor = 0usize;

            for tok in &mut tokens {
                // Preserve any gap bytes verbatim (e.g. symbols skipped by segmenter) on next/prev.
                let start = tok.byte_start.min(core.len());
                let end = tok.byte_end.min(core.len());
                let range_start = if start > cursor { cursor } else { start };
                cursor = end;

                let surface = tok.surface.as_ref().to_owned();
                let pos = tok.get_detail(0).map(ToOwned::to_owned);
                let reading = tok.get_detail(7).map(ToOwned::to_owned);
                let pronunciation = tok.get_detail(8).map(ToOwned::to_owned);

                let romaji = romanize_japanese_morpheme(
                    &surface,
                    pos.as_deref(),
                    reading.as_deref(),
                    pronunciation.as_deref(),
                    &self.uroman,
                );
                let symbols = sanitize_to_ctc_symbols(&romaji);
                out.push((range_start..end, symbols));
            }

            if cursor < core.len() {
                if let Some((last_range, _)) = out.last_mut() {
                    last_range.end = core.len();
                } else {
                    let rom = self.uroman_word(core, Some("jpn"));
                    out.push((0..core.len(), sanitize_to_ctc_symbols(&rom)));
                }
            }

            if !out.is_empty() {
                return Ok(out);
            }
        }

        // Fallback (pure Kana + sung particle segmentation without external IPADIC).
        Ok(fallback_segment_and_romanize_japanese(core, &self.uroman))
    }

    fn segment_and_romanize_korean(
        &self,
        core: &str,
    ) -> Result<Vec<SubTokenPiece>, RomanizeError> {
        // Pre-compute Korean phonological assimilation across the entire contiguous Hangul eojeol
        // so cross-morpheme rules (e.g. `같이` = `같`+`이` -> `gachi`, `합니다` -> `hamnida`,
        // `신라` -> `silla`) are always exact even when `ko-dic` splits stem + particle.
        let per_char_rom = korean_eojeol_char_romanizations(core, &self.uroman);

        let dict_id = ko_dic_dict_id();
        if let Some(segmenter) = self.get_or_load_lindera(&self.ko_dic, dict_id.clone())? {
            let tokens = segmenter.segment(Cow::Borrowed(core)).map_err(|err| {
                RomanizeError::DictionaryLoad {
                    dict_id,
                    path: self
                        .config
                        .dicts_dir
                        .as_deref()
                        .unwrap_or_else(|| Path::new(""))
                        .join(ko_dic_dict_id()),
                    message: err.to_string(),
                }
            })?;

            if !tokens.is_empty() {
                let mut out = Vec::with_capacity(tokens.len());
                let mut cursor = 0usize;

                for tok in &tokens {
                    let start = tok.byte_start.min(core.len());
                    let end = tok.byte_end.min(core.len());
                    let range_start = if start > cursor { cursor } else { start };
                    cursor = end;

                    let mut buf = String::new();
                    for &(byte_pos, ref rom) in &per_char_rom {
                        if byte_pos >= range_start && byte_pos < end {
                            buf.push_str(rom);
                        }
                    }
                    let symbols = sanitize_to_ctc_symbols(&buf);
                    out.push((range_start..end, symbols));
                }

                if cursor < core.len()
                    && let Some((last_range, last_syms)) = out.last_mut()
                {
                    let mut extra = String::new();
                    for &(byte_pos, ref rom) in &per_char_rom {
                        if byte_pos >= cursor {
                            extra.push_str(rom);
                        }
                    }
                    last_range.end = core.len();
                    if !extra.is_empty() {
                        let extra_syms = sanitize_to_ctc_symbols(&extra);
                        if extra_syms != [CtcSymbol::Star] {
                            if *last_syms == [CtcSymbol::Star] {
                                *last_syms = extra_syms;
                            } else {
                                last_syms.extend(extra_syms);
                            }
                        }
                    }
                }

                return Ok(out);
            }
        }

        // Single eojeol fallback with full phonological assimilation.
        let joined: String = per_char_rom.iter().map(|(_, s)| s.as_str()).collect();
        Ok(vec![(0..core.len(), sanitize_to_ctc_symbols(&joined))])
    }

    fn get_or_init_zh_engine(&self) -> Result<Arc<ZhEngine>, RomanizeError> {
        if let Ok(guard) = self.zh_engine.read()
            && let Some(engine) = guard.as_ref()
        {
            return Ok(Arc::clone(engine));
        }

        let mut jieba = Jieba::empty();
        let mut phrase_pinyin: HashMap<String, String> = HashMap::new();

        // Seed curated high-frequency Mandarin lyric phrases & heteronyms.
        for &(phrase, py) in BUILTIN_ZH_PHRASES {
            jieba.add_word(phrase, Some(10_000), None);
            if !py.is_empty() {
                phrase_pinyin.insert(phrase.to_owned(), py.to_owned());
            }
        }

        // Optional lazy external dictionary override under `cache/dicts/zh-v{SCHEMA}/`.
        if let Some(dicts_dir) = self.config.dicts_dir.as_ref() {
            let zh_dir = dicts_dir.join(zh_dict_id());
            if zh_dir.is_dir() {
                let dict_txt = zh_dir.join("dict.txt");
                if dict_txt.is_file() {
                    let file = File::open(&dict_txt).map_err(|e| RomanizeError::DictionaryLoad {
                        dict_id: zh_dict_id(),
                        path: dict_txt.clone(),
                        message: e.to_string(),
                    })?;
                    let mut reader = BufReader::new(file);
                    jieba
                        .load_dict(&mut reader)
                        .map_err(|e| RomanizeError::DictionaryLoad {
                            dict_id: zh_dict_id(),
                            path: dict_txt,
                            message: e.to_string(),
                        })?;
                }

                let het_tsv = zh_dir.join("heteronyms.tsv");
                if het_tsv.is_file() {
                    let content =
                        fs::read_to_string(&het_tsv).map_err(|e| RomanizeError::DictionaryLoad {
                            dict_id: zh_dict_id(),
                            path: het_tsv,
                            message: e.to_string(),
                        })?;
                    for line in content.lines() {
                        let trimmed = line.trim();
                        if trimmed.is_empty() || trimmed.starts_with('#') {
                            continue;
                        }
                        if let Some((phrase, py)) = trimmed.split_once('\t') {
                            let phrase = phrase.trim();
                            let py = py.trim();
                            if !phrase.is_empty() && !py.is_empty() {
                                jieba.add_word(phrase, Some(20_000), None);
                                phrase_pinyin.insert(phrase.to_owned(), py.to_owned());
                            }
                        }
                    }
                }
            }
        }

        let engine = Arc::new(ZhEngine {
            jieba,
            phrase_pinyin,
        });
        if let Ok(mut guard) = self.zh_engine.write() {
            *guard = Some(Arc::clone(&engine));
        }
        Ok(engine)
    }

    fn segment_and_romanize_chinese(
        &self,
        core: &str,
    ) -> Result<Vec<SubTokenPiece>, RomanizeError> {
        let engine = self.get_or_init_zh_engine()?;
        let cut_tokens = engine.jieba.cut(core, true);

        let mut out = Vec::with_capacity(cut_tokens.len());
        for tok in cut_tokens {
            let word = tok.word;
            let rom = chinese_phrase_to_pinyin(word, &engine.phrase_pinyin, &self.uroman);
            let symbols = sanitize_to_ctc_symbols(&rom);
            out.push((tok.byte_start..tok.byte_end, symbols));
        }

        if out.is_empty() {
            let rom = chinese_phrase_to_pinyin(core, &engine.phrase_pinyin, &self.uroman);
            out.push((0..core.len(), sanitize_to_ctc_symbols(&rom)));
        }

        Ok(out)
    }
}

// ============================================================================
// CTC Alphabet Sanitization & Abjad Internal `<star>` Insertion
// ============================================================================

/// Sanitizes an arbitrary romanized string strictly to the `mms-300m-1130` alphabet (`[a-z']`),
/// dropping invalid characters and returning `[CtcSymbol::Star]` if no valid letters remain.
#[must_use]
pub fn sanitize_to_ctc_symbols(raw: &str) -> Vec<CtcSymbol> {
    let mut chars: Vec<char> = Vec::with_capacity(raw.len());
    for ch in raw.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower == '\'' {
            chars.push(lower);
        } else {
            // Best-effort fold for residual Latin diacritics (e.g. `ü` -> `u`, `ñ` -> `n`).
            for &folded in fold_residual_latin(ch) {
                chars.push(folded);
            }
        }
    }

    // Trim leading/trailing standalone quote apostrophes (`'hello'` -> `hello`),
    // while preserving internal contraction apostrophes (`don't`, `i'm`, `l'amour`).
    while chars.first() == Some(&'\'') {
        chars.remove(0);
    }
    while chars.last() == Some(&'\'') {
        chars.pop();
    }

    // Collapse repeated consecutive apostrophes.
    let mut cleaned: Vec<CtcSymbol> = Vec::with_capacity(chars.len());
    for ch in chars {
        if ch == '\'' && cleaned.last() == Some(&CtcSymbol::Char('\'')) {
            continue;
        }
        cleaned.push(CtcSymbol::Char(ch));
    }

    // Must contain at least one `[a-z]` letter (pure apostrophe collapses to `<star>`).
    if cleaned
        .iter()
        .any(|s| matches!(s, CtcSymbol::Char(c) if c.is_ascii_lowercase()))
    {
        cleaned
    } else {
        vec![CtcSymbol::Star]
    }
}

/// Formats a sequence of [`CtcSymbol`] into its canonical CTC string (`[a-z']` and `<star>`).
#[must_use]
pub fn format_ctc_symbols(symbols: &[CtcSymbol]) -> String {
    if symbols.is_empty() {
        return STAR_TOKEN.to_owned();
    }
    let mut out = String::with_capacity(symbols.len() + 4);
    for &sym in symbols {
        match sym {
            CtcSymbol::Char(c) => out.push(c),
            CtcSymbol::Star => out.push_str(STAR_TOKEN),
        }
    }
    out
}

/// Verifies that every symbol in `ctc_text` strictly belongs to the 31-char `mms-300m-1130`
/// alphabet (`[a-z']` and `<star>` tokens).
#[must_use]
pub fn is_valid_ctc_string(ctc_text: &str) -> bool {
    if ctc_text.is_empty() {
        return false;
    }
    let mut rest = ctc_text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix(STAR_TOKEN) {
            rest = after;
        } else if let Some(ch) = rest.chars().next()
            && (ch.is_ascii_lowercase() || ch == '\'')
        {
            rest = &rest[ch.len_utf8()..];
        } else {
            return false;
        }
    }
    true
}

fn fold_residual_latin(ch: char) -> &'static [char] {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å'
        | 'Ā' | 'Ă' | 'Ą' => &['a'],
        'æ' | 'Æ' => &['a', 'e'],
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' | 'Ç' | 'Ć' | 'Ĉ' | 'Ċ' | 'Č' => &['c'],
        'ď' | 'đ' | 'ð' | 'Ď' | 'Đ' | 'Ð' => &['d'],
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'È' | 'É' | 'Ê' | 'Ë' | 'Ē' | 'Ĕ'
        | 'Ė' | 'Ę' | 'Ě' => &['e'],
        'ĝ' | 'ğ' | 'ġ' | 'ģ' | 'Ĝ' | 'Ğ' | 'Ġ' | 'Ģ' => &['g'],
        'ĥ' | 'ħ' | 'Ĥ' | 'Ħ' => &['h'],
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'Ì' | 'Í' | 'Î' | 'Ï' | 'Ĩ' | 'Ī'
        | 'Ĭ' | 'Į' | 'İ' => &['i'],
        'ĵ' | 'Ĵ' => &['j'],
        'ķ' | 'Ķ' => &['k'],
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' | 'Ĺ' | 'Ļ' | 'Ľ' | 'Ŀ' | 'Ł' => &['l'],
        'ñ' | 'ń' | 'ņ' | 'ň' | 'Ñ' | 'Ń' | 'Ņ' | 'Ň' => &['n'],
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø'
        | 'Ō' | 'Ŏ' | 'Ő' => &['o'],
        'œ' | 'Œ' => &['o', 'e'],
        'ŕ' | 'ŗ' | 'ř' | 'Ŕ' | 'Ŗ' | 'Ř' => &['r'],
        'ś' | 'ŝ' | 'ş' | 'š' | 'Ś' | 'Ŝ' | 'Ş' | 'Š' => &['s'],
        'ß' => &['s', 's'],
        'ţ' | 'ť' | 'ŧ' | 'Ţ' | 'Ť' | 'Ŧ' => &['t'],
        'þ' | 'Þ' => &['t', 'h'],
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'Ù' | 'Ú' | 'Û' | 'Ü' | 'Ũ'
        | 'Ū' | 'Ŭ' | 'Ů' | 'Ű' | 'Ų' => &['u'],
        'ŵ' | 'Ŵ' => &['w'],
        'ý' | 'ÿ' | 'ŷ' | 'Ý' | 'Ÿ' | 'Ŷ' => &['y'],
        'ź' | 'ż' | 'ž' | 'Ź' | 'Ż' | 'Ž' => &['z'],
        _ => &[],
    }
}

fn is_unvocalized_abjad(word: &str, script: TokenScript) -> bool {
    let mut letter_count = 0usize;
    let mut has_vowel_diacritic = false;

    for ch in word.chars() {
        match script {
            TokenScript::Arabic => {
                if matches!(ch, '\u{064B}'..='\u{0652}' | '\u{0670}') {
                    has_vowel_diacritic = true;
                } else if is_arabic_letter(ch) {
                    letter_count += 1;
                }
            }
            TokenScript::Hebrew => {
                if matches!(ch, '\u{05B0}'..='\u{05BD}' | '\u{05BF}' | '\u{05C1}'..='\u{05C2}') {
                    has_vowel_diacritic = true;
                } else if is_hebrew_letter(ch) {
                    letter_count += 1;
                }
            }
            _ => {}
        }
    }

    letter_count >= 2 && !has_vowel_diacritic
}

fn detect_perso_arabic_lcode(word: &str) -> &'static str {
    for ch in word.chars() {
        // Urdu-specific characters (`ٹ`, `ڈ`, `ڑ`, `ں`, `ے`, `ھ`, `ہ`)
        if matches!(ch, 'ٹ' | 'ڈ' | 'ڑ' | 'ں' | 'ے' | 'ھ' | 'ہ') {
            return "urd";
        }
        // Persian-specific characters (`پ`, `چ`, `ژ`, `گ`, `ی`, `ک`)
        if matches!(ch, 'پ' | 'چ' | 'ژ' | 'گ' | 'ی' | 'ک') {
            return "fas";
        }
    }
    "ara"
}

/// Inserts internal `<star>` transitions between adjacent non-digraph consonants in unvocalized
/// abjad romanizations so `mms-300m-1130` can freely absorb sung unwritten short vowels.
fn inject_abjad_internal_stars(symbols: &[CtcSymbol]) -> Vec<CtcSymbol> {
    if symbols.len() <= 1 || symbols == [CtcSymbol::Star] {
        return symbols.to_vec();
    }

    let mut out = Vec::with_capacity(symbols.len() * 2);
    for i in 0..symbols.len() {
        out.push(symbols[i]);
        if i + 1 < symbols.len()
            && let (CtcSymbol::Char(c1), CtcSymbol::Char(c2)) = (symbols[i], symbols[i + 1])
            && is_ascii_consonant(c1)
            && is_ascii_consonant(c2)
            && c1 != c2
            && !is_abjad_digraph(c1, c2)
        {
            out.push(CtcSymbol::Star);
        }
    }
    out
}

fn is_ascii_consonant(c: char) -> bool {
    c.is_ascii_lowercase() && !matches!(c, 'a' | 'e' | 'i' | 'o' | 'u' | 'y')
}

fn is_abjad_digraph(c1: char, c2: char) -> bool {
    matches!(
        (c1, c2),
        ('s', 'h')
            | ('k', 'h')
            | ('g', 'h')
            | ('t', 'h')
            | ('d', 'h')
            | ('c', 'h')
            | ('t', 's')
            | ('z', 'h')
            | ('p', 'h')
    )
}

// ============================================================================
// ICU4X Word Segmentation (Thai, Lao, Khmer, Myanmar)
// ============================================================================

fn segment_sea_with_icu(text: &str) -> Vec<Range<usize>> {
    let segmenter = WordSegmenter::new_auto(Default::default());
    let boundaries: Vec<usize> = segmenter.segment_str(text).collect();
    let mut raw_ranges: Vec<Range<usize>> = Vec::new();
    for pair in boundaries.windows(2) {
        let start = pair[0];
        let end = pair[1];
        if start < end {
            raw_ranges.push(start..end);
        }
    }

    if raw_ranges.is_empty() && !text.is_empty() {
        raw_ranges.push(0..text.len());
        return raw_ranges;
    }

    // Merge punctuation-only segments onto the adjacent word so we never create orphan `<star>`
    // tokens or drop punctuation.
    let mut merged: Vec<Range<usize>> = Vec::with_capacity(raw_ranges.len());
    for range in raw_ranges {
        let slice = &text[range.clone()];
        let has_letter = slice.chars().any(char::is_alphanumeric);
        if !has_letter {
            if let Some(prev) = merged.last_mut() {
                prev.end = range.end;
                continue;
            }
        }
        merged.push(range);
    }

    // If the very first segment was punctuation-only and followed by a word, fold it into the word.
    if merged.len() >= 2 && !text[merged[0].clone()].chars().any(char::is_alphanumeric) {
        let start = merged[0].start;
        merged.remove(0);
        merged[0].start = start;
    }

    merged
}

// ============================================================================
// Japanese Kana-to-Romaji & Sung Particle Reading Rules (`は -> wa`, `へ -> e`, `を -> o`)
// ============================================================================

fn romanize_japanese_morpheme(
    surface: &str,
    pos: Option<&str>,
    reading: Option<&str>,
    pronunciation: Option<&str>,
    uroman: &Uroman,
) -> String {
    let is_particle = pos == Some("助詞");

    // Explicit sung particle rules BEFORE kana-to-ASCII conversion.
    if surface == "を" || surface == "ヲ" {
        return "o".to_owned();
    }
    if surface == "は" && (is_particle || pronunciation == Some("ワ")) {
        return "wa".to_owned();
    }
    if surface == "へ" && (is_particle || pronunciation == Some("エ")) {
        return "e".to_owned();
    }
    match surface {
        "では" if is_particle => return "dewa".to_owned(),
        "には" if is_particle => return "niwa".to_owned(),
        "とは" if is_particle => return "towa".to_owned(),
        "こんにちは" => return "konnichiwa".to_owned(),
        "こんばんは" => return "konbanwa".to_owned(),
        _ => {}
    }

    // Prefer IPADIC `pronunciation` (field 8), then `reading` (field 7).
    let kana_source = pronunciation
        .filter(|s| !s.is_empty() && *s != "*")
        .or_else(|| reading.filter(|s| !s.is_empty() && *s != "*"));

    if let Some(kana) = kana_source {
        let rom = kana_to_romaji(kana);
        if !rom.is_empty() {
            return rom;
        }
    }

    // Pure kana surface fallback.
    if surface.chars().any(is_kana) && !surface.chars().any(is_han) {
        return kana_to_romaji(surface);
    }

    // Unknown Kanji fallback via `uroman`.
    uroman
        .romanize_string::<rom_format::Str>(surface, Some("jpn"))
        .to_string()
}

fn fallback_segment_and_romanize_japanese(
    core: &str,
    uroman: &Uroman,
) -> Vec<SubTokenPiece> {
    // Segment cleanly on common particle boundaries (`は`, `へ`, `を`, `の`, `が`, `に`, `で`, `と`, `も`)
    // and Kanji/Hiragana/Katakana transitions when IPADIC is not loaded in Fallback mode.
    let chars: Vec<(usize, char)> = core.char_indices().collect();
    if chars.is_empty() {
        return Vec::new();
    }

    let mut segments: Vec<(Range<usize>, bool)> = Vec::new(); // (byte_range, is_particle)
    let mut i = 0;

    while i < chars.len() {
        let (start_byte, ch) = chars[i];

        // Check special greetings containing topic `は` (`こんにちは`, `こんばんは`).
        let rest = &core[start_byte..];
        if rest.starts_with("こんにちは") {
            let end_byte = start_byte + "こんにちは".len();
            segments.push((start_byte..end_byte, false));
            while i < chars.len() && chars[i].0 < end_byte {
                i += 1;
            }
            continue;
        }
        if rest.starts_with("こんばんは") {
            let end_byte = start_byte + "こんばんは".len();
            segments.push((start_byte..end_byte, false));
            while i < chars.len() && chars[i].0 < end_byte {
                i += 1;
            }
            continue;
        }

        // Single-char particle `を` is ALWAYS a particle.
        if ch == 'を' || ch == 'ヲ' {
            let end_byte = start_byte + ch.len_utf8();
            segments.push((start_byte..end_byte, true));
            i += 1;
            continue;
        }

        // `は` / `へ` as standalone particle after a preceding Japanese word/kanji segment
        // (and not starting a known word like `はな`, `はる`, `へや` at position 0).
        if (ch == 'は' || ch == 'へ') && i > 0 {
            let prev_ch = chars[i - 1].1;
            let next_ch = chars.get(i + 1).map(|&(_, c)| c);
            let after_content = is_han(prev_ch) || is_katakana(prev_ch) || is_hiragana(prev_ch);
            // Treat `は`/`へ` as particle when preceded by Kanji/Katakana, at end of run,
            // or followed by Kanji/Katakana/common verb-initial kana.
            let likely_particle = is_han(prev_ch)
                || is_katakana(prev_ch)
                || next_ch.is_none()
                || next_ch.is_some_and(|n| is_han(n) || is_katakana(n))
                || (after_content && !is_hiragana_stem_with_ha_he(core, start_byte));
            if likely_particle {
                let end_byte = start_byte + ch.len_utf8();
                segments.push((start_byte..end_byte, true));
                i += 1;
                continue;
            }
        }

        // Group contiguous characters of the same Japanese sub-class (Kanji, Hiragana, Katakana),
        // stopping before particle triggers (`を`, `は`, `へ`).
        let kind = jp_char_class(ch);
        let mut j = i + 1;
        while j < chars.len() {
            let (_, next_c) = chars[j];
            if next_c == 'を' || next_c == 'ヲ' {
                break;
            }
            if (next_c == 'は' || next_c == 'へ')
                && (kind != JpClass::Hiragana
                    || !is_hiragana_stem_with_ha_he(core, chars[j].0))
            {
                break;
            }
            if jp_char_class(next_c) != kind {
                break;
            }
            j += 1;
        }

        let end_byte = if j < chars.len() {
            chars[j].0
        } else {
            core.len()
        };
        segments.push((start_byte..end_byte, false));
        i = j;
    }

    segments
        .into_iter()
        .map(|(range, is_particle)| {
            let sub = &core[range.clone()];
            let pos = if is_particle { Some("助詞") } else { None };
            let rom = romanize_japanese_morpheme(sub, pos, None, None, uroman);
            (range, sanitize_to_ctc_symbols(&rom))
        })
        .collect()
}

fn is_hiragana_stem_with_ha_he(text: &str, byte_pos: usize) -> bool {
    // Avoid splitting common hiragana-only words that contain `は`/`へ` internally (`おはよ`, `あはは`, `やっほ`).
    let prefix = &text[..byte_pos];
    prefix.ends_with('お') && text[byte_pos..].starts_with("はよ")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JpClass {
    Kanji,
    Hiragana,
    Katakana,
    Other,
}

fn jp_char_class(ch: char) -> JpClass {
    if is_han(ch) {
        JpClass::Kanji
    } else if is_hiragana(ch) {
        JpClass::Hiragana
    } else if is_katakana(ch) || ch == 'ー' {
        JpClass::Katakana
    } else {
        JpClass::Other
    }
}

/// Converts Japanese Hiragana and Katakana (including digraphs, sokuon `っ/ッ`, and chōonpu `ー`)
/// into clean phonetic ASCII romaji (`[a-z]+`).
#[must_use]
pub fn kana_to_romaji(input: &str) -> String {
    // Normalize Katakana (U+30A1..=U+30F6) to Hiragana (U+3041..=U+3096) for uniform lookup,
    // keeping `ヴ` (`\u{30F4}`), `ー` (`\u{30FC}`), and small katakana cleanly handled.
    let chars: Vec<char> = input.chars().map(katakana_to_hiragana).collect();
    let mut out = String::with_capacity(chars.len() * 2);
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];

        // Sokuon (geminate consonant `っ` / `ッ`).
        if ch == 'っ' {
            if let Some(&next) = chars.get(i + 1) {
                let next_rom = lookup_kana_pair(next, chars.get(i + 2).copied())
                    .map(|(r, _)| r)
                    .or_else(|| lookup_kana_single(next));
                if let Some(rom) = next_rom
                    && let Some(first_c) = rom.chars().next()
                    && first_c.is_ascii_alphabetic()
                {
                    // Standard Hepburn: `tch` before `ch`, otherwise double the consonant.
                    if rom.starts_with("ch") {
                        out.push('t');
                    } else if !matches!(first_c, 'a' | 'i' | 'u' | 'e' | 'o' | 'n') {
                        out.push(first_c);
                    }
                }
            }
            i += 1;
            continue;
        }

        // Chōonpu (`ー`, U+30FC): lengthen the preceding vowel for sung Japanese CTC alignment.
        if ch == 'ー' {
            if let Some(last_vowel) = out
                .chars()
                .rev()
                .find(|c| matches!(c, 'a' | 'i' | 'u' | 'e' | 'o'))
            {
                out.push(last_vowel);
            }
            i += 1;
            continue;
        }

        // Try 2-kana yōon / extended katakana digraph first.
        if let Some((rom, consumed)) = lookup_kana_pair(ch, chars.get(i + 1).copied()) {
            out.push_str(rom);
            i += consumed;
            continue;
        }

        // Single kana.
        if let Some(rom) = lookup_kana_single(ch) {
            out.push_str(rom);
            i += 1;
            continue;
        }

        // Pass ASCII letters through if mixed inside a reading.
        if ch.is_ascii_alphabetic() {
            out.push(ch.to_ascii_lowercase());
        }
        i += 1;
    }

    out
}

fn katakana_to_hiragana(ch: char) -> char {
    match ch {
        '\u{30A1}'..='\u{30F3}' | '\u{30F5}'..='\u{30F6}' => {
            char::from_u32(ch as u32 - 0x60).unwrap_or(ch)
        }
        // Keep `ヴ` (`\u{30F4}`) as `ゔ` (`\u{3094}`)
        '\u{30F4}' => '\u{3094}',
        other => other,
    }
}

fn lookup_kana_pair(c1: char, c2: Option<char>) -> Option<(&'static str, usize)> {
    let c2 = c2?;
    let rom = match (c1, c2) {
        ('き', 'ゃ') => "kya",
        ('き', 'ゅ') => "kyu",
        ('き', 'ょ') => "kyo",
        ('ぎ', 'ゃ') => "gya",
        ('ぎ', 'ゅ') => "gyu",
        ('ぎ', 'ょ') => "gyo",
        ('し', 'ゃ') => "sha",
        ('し', 'ゅ') => "shu",
        ('し', 'ょ') => "sho",
        ('し', 'ぇ') => "she",
        ('じ', 'ゃ') => "ja",
        ('じ', 'ゅ') => "ju",
        ('じ', 'ょ') => "jo",
        ('じ', 'ぇ') => "je",
        ('ち', 'ゃ') => "cha",
        ('ち', 'ゅ') => "chu",
        ('ち', 'ょ') => "cho",
        ('ち', 'ぇ') => "che",
        ('ぢ', 'ゃ') => "ja",
        ('ぢ', 'ゅ') => "ju",
        ('ぢ', 'ょ') => "jo",
        ('に', 'ゃ') => "nya",
        ('に', 'ゅ') => "nyu",
        ('に', 'ょ') => "nyo",
        ('ひ', 'ゃ') => "hya",
        ('ひ', 'ゅ') => "hyu",
        ('ひ', 'ょ') => "hyo",
        ('び', 'ゃ') => "bya",
        ('び', 'ゅ') => "byu",
        ('び', 'ょ') => "byo",
        ('ぴ', 'ゃ') => "pya",
        ('ぴ', 'ゅ') => "pyu",
        ('ぴ', 'ょ') => "pyo",
        ('み', 'ゃ') => "mya",
        ('み', 'ゅ') => "myu",
        ('み', 'ょ') => "myo",
        ('り', 'ゃ') => "rya",
        ('り', 'ゅ') => "ryu",
        ('り', 'ょ') => "ryo",
        // Loanword / extended katakana digraphs
        ('ふ', 'ぁ') => "fa",
        ('ふ', 'ぃ') => "fi",
        ('ふ', 'ぇ') => "fe",
        ('ふ', 'ぉ') => "fo",
        ('ふ', 'ゅ') => "fyu",
        ('て', 'ぃ') => "ti",
        ('て', 'ゅ') => "tyu",
        ('で', 'ぃ') => "di",
        ('で', 'ゅ') => "dyu",
        ('と', 'ぅ') => "tu",
        ('ど', 'ぅ') => "du",
        ('う', 'ぃ') => "wi",
        ('う', 'ぇ') => "we",
        ('う', 'ぉ') => "wo",
        ('ゔ', 'ぁ') => "va",
        ('ゔ', 'ぃ') => "vi",
        ('ゔ', 'ぇ') => "ve",
        ('ゔ', 'ぉ') => "vo",
        ('ゔ', 'ゅ') => "vyu",
        ('つ', 'ぁ') => "tsa",
        ('つ', 'ぃ') => "tsi",
        ('つ', 'ぇ') => "tse",
        ('つ', 'ぉ') => "tso",
        _ => return None,
    };
    Some((rom, 2))
}

fn lookup_kana_single(ch: char) -> Option<&'static str> {
    let rom = match ch {
        'あ' | 'ぁ' => "a",
        'い' | 'ぃ' => "i",
        'う' | 'ぅ' => "u",
        'え' | 'ぇ' => "e",
        'お' | 'ぉ' => "o",
        'か' | 'ゕ' => "ka",
        'き' => "ki",
        'く' => "ku",
        'け' | 'ゖ' => "ke",
        'こ' => "ko",
        'が' => "ga",
        'ぎ' => "gi",
        'ぐ' => "gu",
        'げ' => "ge",
        'ご' => "go",
        'さ' => "sa",
        'し' => "shi",
        'す' => "su",
        'せ' => "se",
        'そ' => "so",
        'ざ' => "za",
        'じ' => "ji",
        'ず' => "zu",
        'ぜ' => "ze",
        'ぞ' => "zo",
        'た' => "ta",
        'ち' => "chi",
        'つ' => "tsu",
        'て' => "te",
        'と' => "to",
        'だ' => "da",
        'ぢ' => "ji",
        'づ' => "zu",
        'で' => "de",
        'ど' => "do",
        'な' => "na",
        'に' => "ni",
        'ぬ' => "nu",
        'ね' => "ne",
        'の' => "no",
        'は' => "ha",
        'ひ' => "hi",
        'ふ' => "fu",
        'へ' => "he",
        'ほ' => "ho",
        'ば' => "ba",
        'び' => "bi",
        'ぶ' => "bu",
        'べ' => "be",
        'ぼ' => "bo",
        'ぱ' => "pa",
        'ぴ' => "pi",
        'ぷ' => "pu",
        'ぺ' => "pe",
        'ぽ' => "po",
        'ま' => "ma",
        'み' => "mi",
        'む' => "mu",
        'め' => "me",
        'も' => "mo",
        'や' | 'ゃ' => "ya",
        'ゆ' | 'ゅ' => "yu",
        'よ' | 'ょ' => "yo",
        'ら' => "ra",
        'り' => "ri",
        'る' => "ru",
        'れ' => "re",
        'ろ' => "ro",
        'わ' | 'ゎ' => "wa",
        'ゐ' => "i",
        'ゑ' => "e",
        'を' => "o",
        'ん' => "n",
        'ゔ' => "vu",
        _ => return None,
    };
    Some(rom)
}

// ============================================================================
// Korean Hangul Phonological Assimilation + Revised Romanization
// ============================================================================

/// Decomposed Hangul syllable `(L, V, T)` indices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HangulSyllable {
    l: usize, // 0..19 choseong
    v: usize, // 0..21 jungseong
    t: usize, // 0..28 jongseong (0 = none)
}

// Choseong (initial) indices
const L_G: usize = 0; // ㄱ
const L_KK: usize = 1; // ㄲ
const L_N: usize = 2; // ㄴ
const L_D: usize = 3; // ㄷ
const L_R: usize = 5; // ㄹ
const L_M: usize = 6; // ㅁ
const L_B: usize = 7; // ㅂ
const L_S: usize = 9; // ㅅ
const L_SS: usize = 10; // ㅆ
const L_NG: usize = 11; // ㅇ (null onset)
const L_J: usize = 12; // ㅈ
const L_CH: usize = 14; // ㅊ
const L_K: usize = 15; // ㅋ
const L_T: usize = 16; // ㅌ
const L_P: usize = 17; // ㅍ
const L_H: usize = 18; // ㅎ

// Jungseong (medial) indices relevant for palatalization (`ㅣ`, `ㅕ`)
const V_YEO: usize = 6; // ㅕ
const V_I: usize = 20; // ㅣ

// Jongseong (final) indices
const T_NONE: usize = 0;
const T_G: usize = 1; // ㄱ
const T_KK: usize = 2; // ㄲ
const T_GS: usize = 3; // ㄳ
const T_N: usize = 4; // ㄴ
const T_NJ: usize = 5; // ㄵ
const T_NH: usize = 6; // ㄶ
const T_D: usize = 7; // ㄷ
const T_L: usize = 8; // ㄹ
const T_LG: usize = 9; // ㄺ
const T_LM: usize = 10; // ㄻ
const T_LB: usize = 11; // ㄼ
const T_LS: usize = 12; // ㄽ
const T_LT: usize = 13; // ㄾ
const T_LP: usize = 14; // ㄿ
const T_LH: usize = 15; // ㅀ
const T_M: usize = 16; // ㅁ
const T_B: usize = 17; // ㅂ
const T_BS: usize = 18; // ㅄ
const T_S: usize = 19; // ㅅ
const T_SS: usize = 20; // ㅆ
const T_NG: usize = 21; // ㅇ
const T_J: usize = 22; // ㅈ
const T_CH: usize = 23; // ㅊ
const T_K: usize = 24; // ㅋ
const T_T: usize = 25; // ㅌ
const T_P: usize = 26; // ㅍ
const T_H: usize = 27; // ㅎ

fn decompose_hangul(ch: char) -> Option<HangulSyllable> {
    let code = ch as u32;
    if !(0xAC00..=0xD7A3).contains(&code) {
        return None;
    }
    let idx = (code - 0xAC00) as usize;
    Some(HangulSyllable {
        l: idx / 588,
        v: (idx % 588) / 28,
        t: idx % 28,
    })
}

/// Applies Standard Korean phonological assimilation rules (palatalization, aspiration/ㅎ-deletion,
/// liaison, coda neutralization, lateralization/liquidization, and nasalization) across a sequence
/// of Hangul syllables, then romanizes to ASCII `[a-z]+`.
#[must_use]
pub fn romanize_korean_word(word: &str) -> String {
    let uroman = Uroman::new();
    korean_eojeol_char_romanizations(word, &uroman)
        .into_iter()
        .map(|(_, s)| s)
        .collect()
}

fn korean_eojeol_char_romanizations(eojeol: &str, uroman: &Uroman) -> Vec<(usize, String)> {
    let chars: Vec<(usize, char)> = eojeol.char_indices().collect();
    let mut result: Vec<(usize, String)> = Vec::with_capacity(chars.len());

    let mut i = 0;
    while i < chars.len() {
        if decompose_hangul(chars[i].1).is_some() {
            let run_start = i;
            let mut syls = Vec::new();
            while i < chars.len()
                && let Some(s) = decompose_hangul(chars[i].1)
            {
                syls.push(s);
                i += 1;
            }
            apply_korean_phonological_rules(&mut syls);
            let roms = romanize_assimilated_syllables(&syls);
            for (offset, rom) in roms.into_iter().enumerate() {
                result.push((chars[run_start + offset].0, rom));
            }
        } else {
            let (byte_pos, ch) = chars[i];
            let mut tmp = [0u8; 4];
            let s = ch.encode_utf8(&mut tmp);
            let rom = uroman
                .romanize_string::<rom_format::Str>(s, Some("kor"))
                .to_string();
            result.push((byte_pos, rom));
            i += 1;
        }
    }

    result
}

fn apply_korean_phonological_rules(syls: &mut [HangulSyllable]) {
    let len = syls.len();
    if len == 0 {
        return;
    }

    // Pass 1: Cross-syllable palatalization, ㅎ-coalescence/deletion, and liaison.
    for i in 0..len.saturating_sub(1) {
        let t = syls[i].t;
        let next_l = syls[i + 1].l;
        let next_v = syls[i + 1].v;

        // 1a. Palatalization (구개음화): `ㄷ/ㅌ/ㄾ` + `이/여` (or `ㄷ` + `히`).
        if matches!(next_v, V_I | V_YEO) {
            if next_l == L_NG {
                match t {
                    T_D => {
                        syls[i].t = T_NONE;
                        syls[i + 1].l = L_J;
                        continue;
                    }
                    T_T => {
                        // e.g. `같이` -> `가치` (`gachi`)
                        syls[i].t = T_NONE;
                        syls[i + 1].l = L_CH;
                        continue;
                    }
                    T_LT => {
                        syls[i].t = T_L;
                        syls[i + 1].l = L_CH;
                        continue;
                    }
                    _ => {}
                }
            } else if next_l == L_H && t == T_D && next_v == V_I {
                // e.g. `닫히다` -> `다치다` (`dachida`)
                syls[i].t = T_NONE;
                syls[i + 1].l = L_CH;
                continue;
            }
        }

        // 1b. ㅎ-deletion and aspiration (거센소리되기).
        if matches!(t, T_H | T_NH | T_LH) {
            let residual_t = match t {
                T_NH => T_N,
                T_LH => T_L,
                _ => T_NONE,
            };
            match next_l {
                L_NG => {
                    // `좋아` -> `조아`, `많아` -> `마나` (with liaison below)
                    syls[i].t = residual_t;
                }
                L_G => {
                    syls[i].t = residual_t;
                    syls[i + 1].l = L_K;
                    continue;
                }
                L_D => {
                    syls[i].t = residual_t;
                    syls[i + 1].l = L_T;
                    continue;
                }
                L_J => {
                    syls[i].t = residual_t;
                    syls[i + 1].l = L_CH;
                    continue;
                }
                L_S => {
                    syls[i].t = residual_t;
                    syls[i + 1].l = L_SS;
                    continue;
                }
                _ => {}
            }
        } else if next_l == L_H {
            match t {
                T_G | T_KK | T_K => {
                    syls[i].t = T_NONE;
                    syls[i + 1].l = L_K;
                    continue;
                }
                T_LG => {
                    syls[i].t = T_L;
                    syls[i + 1].l = L_K;
                    continue;
                }
                T_D | T_S | T_SS | T_J | T_CH | T_T => {
                    syls[i].t = T_NONE;
                    syls[i + 1].l = L_T;
                    continue;
                }
                T_B | T_P => {
                    syls[i].t = T_NONE;
                    syls[i + 1].l = L_P;
                    continue;
                }
                T_LB => {
                    syls[i].t = T_L;
                    syls[i + 1].l = L_P;
                    continue;
                }
                T_NJ => {
                    syls[i].t = T_N;
                    syls[i + 1].l = L_CH;
                    continue;
                }
                _ => {}
            }
        }

        // 1c. Liaison / Resyllabification (연음): non-`ㅇ` coda before vowel-initial `ㅇ`.
        let cur_t = syls[i].t;
        if cur_t != T_NONE && cur_t != T_NG && syls[i + 1].l == L_NG {
            let (new_t, new_l) = match cur_t {
                T_G => (T_NONE, L_G),
                T_KK => (T_NONE, L_KK),
                T_GS => (T_G, L_SS),
                T_N => (T_NONE, L_N),
                T_NJ => (T_N, L_J),
                T_D => (T_NONE, L_D),
                T_L => (T_NONE, L_R),
                T_LG => (T_L, L_G),
                T_LM => (T_L, L_M),
                T_LB => (T_L, L_B),
                T_LS => (T_L, L_SS),
                T_LT => (T_L, L_T),
                T_LP => (T_L, L_P),
                T_M => (T_NONE, L_M),
                T_B => (T_NONE, L_B),
                T_BS => (T_B, L_SS),
                T_S => (T_NONE, L_S),
                T_SS => (T_NONE, L_SS),
                T_J => (T_NONE, L_J),
                T_CH => (T_NONE, L_CH),
                T_K => (T_NONE, L_K),
                T_T => (T_NONE, L_T),
                T_P => (T_NONE, L_P),
                _ => (cur_t, L_NG),
            };
            syls[i].t = new_t;
            syls[i + 1].l = new_l;
        }
    }

    // Pass 2: Coda neutralization (음절의 끝소리 규칙) -> 7 canonical codas {ㄱ, ㄴ, ㄷ, ㄹ, ㅁ, ㅂ, ㅇ}.
    for s in syls.iter_mut() {
        s.t = match s.t {
            T_NONE => T_NONE,
            T_G | T_KK | T_K | T_GS | T_LG => T_G,
            T_N | T_NJ | T_NH => T_N,
            T_D | T_S | T_SS | T_J | T_CH | T_T | T_H => T_D,
            T_L | T_LB | T_LS | T_LT | T_LH => T_L,
            T_M | T_LM => T_M,
            T_B | T_P | T_BS | T_LP => T_B,
            T_NG => T_NG,
            other => other,
        };
    }

    // Pass 3: Lateralization / Liquidization (유음화) and Nasalization (비음화).
    for i in 0..len.saturating_sub(1) {
        let t = syls[i].t;
        let next_l = syls[i + 1].l;

        // 3a. Lateralization (`ㄴ+ㄹ` -> `ㄹ+ㄹ` e.g. `신라 -> 실라 -> silla`; `ㄹ+ㄴ` -> `ㄹ+ㄹ` e.g. `칼날 -> 칼랄 -> kallal`).
        if (t == T_N && next_l == L_R) || (t == T_L && next_l == L_N) {
            syls[i].t = T_L;
            syls[i + 1].l = L_R;
            continue;
        }

        // 3b. Nasalization of `ㄹ` after non-`ㄹ`/non-`ㄴ` codas (`ㅁ/ㅇ/ㄱ/ㄷ/ㅂ` + `ㄹ` -> `... + ㄴ`).
        if next_l == L_R && matches!(t, T_M | T_NG | T_G | T_D | T_B) {
            syls[i + 1].l = L_N;
        }

        // 3c. Obstruent nasalization before `ㄴ`/`ㅁ` (`국물 -> 궁물`, `합니다 -> 함니다`, `있는 -> 인는`, `독립 -> 동닙`).
        let updated_next_l = syls[i + 1].l;
        if matches!(updated_next_l, L_N | L_M) {
            syls[i].t = match syls[i].t {
                T_G => T_NG,
                T_D => T_N,
                T_B => T_M,
                other => other,
            };
        }
    }
}

fn romanize_assimilated_syllables(syls: &[HangulSyllable]) -> Vec<String> {
    const INITIALS: [&str; 19] = [
        "g", "kk", "n", "d", "tt", "r", "m", "b", "pp", "s", "ss", "", "j", "jj", "ch", "k", "t",
        "p", "h",
    ];
    const MEDIALS: [&str; 21] = [
        "a", "ae", "ya", "yae", "eo", "e", "yeo", "ye", "o", "wa", "wae", "oe", "yo", "u", "wo",
        "we", "wi", "yu", "eu", "ui", "i",
    ];
    const FINALS: [&str; 28] = [
        "", "k", "k", "k", "n", "n", "n", "t", "l", "k", "m", "l", "l", "l", "p", "l", "m", "p",
        "p", "t", "t", "ng", "t", "t", "k", "t", "p", "t",
    ];

    let mut out = Vec::with_capacity(syls.len());
    for (idx, s) in syls.iter().enumerate() {
        let mut buf = String::with_capacity(6);
        // Revised Romanization: `ㄹ` + `ㄹ` renders as `ll` (e.g. `실라 -> silla`, `칼랄 -> kallal`).
        let init = if s.l == L_R && idx > 0 && syls[idx - 1].t == T_L {
            "l"
        } else {
            INITIALS[s.l]
        };
        buf.push_str(init);
        buf.push_str(MEDIALS[s.v]);
        buf.push_str(FINALS[s.t]);
        out.push(buf);
    }
    out
}

// ============================================================================
// Chinese Phrase-Level Segmentation & Context-Aware Tone-Free Pinyin
// ============================================================================

/// Curated Mandarin lyrics & heteronym phrase lexicon: `(phrase, pinyin_override)`.
/// An empty `pinyin_override` adds the phrase to `Jieba` for accurate segmentation while using
/// standard `pinyin` per-character lookup; non-empty overrides disambiguate heteronyms in context.
const BUILTIN_ZH_PHRASES: &[(&str, &str)] = &[
    // 乐 (yue vs le)
    ("音乐", "yinyue"),
    ("乐队", "yuedui"),
    ("乐器", "yueqi"),
    ("乐章", "yuezhang"),
    ("乐谱", "yuepu"),
    ("乐曲", "yuequ"),
    ("交响乐", "jiaoxiangyue"),
    ("配乐", "peiyue"),
    ("声乐", "shengyue"),
    ("民乐", "minyue"),
    ("摇滚乐", "yaogunyue"),
    ("古典乐", "gudianyue"),
    ("快乐", "kuaile"),
    ("欢乐", "huanle"),
    ("乐园", "leyuan"),
    ("乐观", "leguan"),
    ("乐趣", "lequ"),
    ("可乐", "kele"),
    ("娱乐", "yule"),
    ("极乐", "jile"),
    ("享乐", "xiangle"),
    // 长 (zhang vs chang)
    ("长大", "zhangda"),
    ("成长", "chengzhang"),
    ("生长", "shengzhang"),
    ("家长", "jiazhang"),
    ("校长", "xiaozhang"),
    ("队长", "duizhang"),
    ("长辈", "zhangbei"),
    ("长久", "changjiu"),
    ("漫长", "manchang"),
    ("长夜", "changye"),
    ("长度", "changdu"),
    ("长城", "changcheng"),
    ("长发", "changfa"),
    // 行 (hang vs xing)
    ("银行", "yinhang"),
    ("行业", "hangye"),
    ("排行", "paihang"),
    ("一行", "yihang"),
    ("同行", "tonghang"),
    ("旅行", "lvxing"),
    ("行走", "xingzou"),
    ("流行", "liuxing"),
    ("不行", "buxing"),
    ("行动", "xingdong"),
    ("行为", "xingwei"),
    ("飞行", "feixing"),
    ("前行", "qianxing"),
    // 重 (chong vs zhong)
    ("重新", "chongxin"),
    ("重复", "chongfu"),
    ("重逢", "chongfeng"),
    ("重来", "chonglai"),
    ("重演", "chongyan"),
    ("重现", "chongxian"),
    ("重温", "chongwen"),
    ("重要", "zhongyao"),
    ("沉重", "chenzhong"),
    ("重量", "zhongliang"),
    ("重力", "zhongli"),
    ("珍重", "zhenzhong"),
    ("尊重", "zunzhong"),
    // 觉 (jiao vs jue)
    ("睡觉", "shuijiao"),
    ("午觉", "wujiao"),
    ("觉得", "juede"),
    ("感觉", "ganjue"),
    ("觉醒", "juexing"),
    ("直觉", "zhijue"),
    ("幻觉", "huanjue"),
    ("错觉", "cuojue"),
    ("听觉", "tingjue"),
    ("视觉", "shijue"),
    ("不知不觉", "buzhibujue"),
    // 还 (huan vs hai)
    ("归还", "guihuan"),
    ("偿还", "changhuan"),
    ("退还", "tuihuan"),
    ("还给", "huangei"),
    ("还是", "haishi"),
    ("还有", "haiyou"),
    ("还好", "haihao"),
    ("还在", "haizai"),
    ("还没", "haimei"),
    ("还能", "haineng"),
    ("还要", "haiyao"),
    // 了 (liao vs le)
    ("了解", "liaojie"),
    ("了不起", "liaobuqi"),
    ("明了", "mingliao"),
    ("不了", "buliao"),
    ("受不了", "shoubuliao"),
    ("忘不了", "wangbuliao"),
    ("好了", "haole"),
    ("为了", "weile"),
    ("算了", "suanle"),
    ("忘了", "wangle"),
    ("变了", "bianle"),
    ("走了", "zoule"),
    // 没 (mo vs mei)
    ("淹没", "yanmo"),
    ("沉没", "chenmo"),
    ("没落", "moluo"),
    ("出没", "chumo"),
    ("没有", "meiyou"),
    ("没事", "meishi"),
    ("没关系", "meiguanxi"),
    ("没错", "meicuo"),
    // 朝 (zhao vs chao)
    ("朝阳", "zhaoyang"),
    ("朝霞", "zhaoxia"),
    ("今朝", "jinzhao"),
    ("朝暮", "zhaomu"),
    ("朝着", "chaozhe"),
    ("朝代", "chaodai"),
    ("王朝", "wangchao"),
    // 都 (du vs dou)
    ("首都", "shoudu"),
    ("都市", "dushi"),
    ("成都", "chengdu"),
    ("古都", "gudu"),
    ("都是", "doushi"),
    ("都会", "douhui"),
    ("都有", "douyou"),
    ("都不", "doubu"),
    // 着 (zhao vs zhe)
    ("着迷", "zhaomi"),
    ("着火", "zhaohuo"),
    ("着急", "zhaoji"),
    ("睡着", "shuizhao"),
    ("着凉", "zhaoliang"),
    ("看着", "kanzhe"),
    ("听着", "tingzhe"),
    ("笑着", "xiaozhe"),
    ("等着", "dengzhe"),
    ("爱着", "aizhe"),
    ("想着", "xiangzhe"),
    // 得 (dei vs de)
    ("总得", "zongdei"),
    ("非得", "feidei"),
    ("得到", "dedao"),
    ("记得", "jide"),
    ("懂得", "dongde"),
    ("值得", "zhide"),
    ("舍不得", "shebude"),
    // 藏 (zang vs cang)
    ("宝藏", "baozang"),
    ("西藏", "xizang"),
    ("隐藏", "yincang"),
    ("收藏", "shoucang"),
    ("躲藏", "duocang"),
    ("珍藏", "zhencang"),
    // 调 (diao vs tiao)
    ("音调", "yindiao"),
    ("声调", "shengdiao"),
    ("曲调", "qudiao"),
    ("单调", "dandiao"),
    ("低调", "didiao"),
    ("高调", "gaodiao"),
    ("空调", "kongtiao"),
    ("调整", "tiaozheng"),
    ("调皮", "tiaopi"),
    ("协调", "xietiao"),
    // 弹 (dan vs tan)
    ("子弹", "zidan"),
    ("炸弹", "zhadan"),
    ("导弹", "daodan"),
    ("弹琴", "tanqin"),
    ("弹奏", "tanzou"),
    ("弹唱", "tanchang"),
    // 传 (zhuan vs chuan)
    ("自传", "zizhuan"),
    ("传记", "zhuanji"),
    ("水浒传", "shuihuzhuan"),
    ("传说", "chuanshuo"),
    ("传递", "chuandi"),
    ("传奇", "chuanqi"),
    ("传统", "chuantong"),
    // 降 (xiang vs jiang)
    ("投降", "touxiang"),
    ("降落", "jiangluo"),
    ("下降", "xiajiang"),
    // 露 (lou vs lu)
    ("露出", "louchu"),
    ("露面", "loumian"),
    ("露水", "lushui"),
    ("暴露", "baolu"),
    ("流露", "liulu"),
    // 模 (mu vs mo)
    ("模样", "muyang"),
    ("模具", "muju"),
    ("模仿", "mofang"),
    ("模糊", "mohu"),
    ("模式", "moshi"),
    // 似 (shi vs si)
    ("似的", "shide"),
    ("似乎", "sihu"),
    ("相似", "xiangsi"),
    ("类似", "leisi"),
    // 便 (pian vs bian)
    ("便宜", "pianyi"),
    ("方便", "fangbian"),
    ("随便", "suibian"),
    // 差 (chai vs cha)
    ("出差", "chuchai"),
    ("差不多", "chabuduo"),
    ("差别", "chabie"),
    // 曾 (zeng vs ceng)
    ("曾经", "cengjing"),
    ("曾孙", "zengsun"),
    // 和 (huo vs he)
    ("暖和", "nuanhuo"),
    ("和平", "heping"),
    ("温柔", "wenrou"),
    // 咽 (ye vs yan)
    ("呜咽", "wuye"),
    ("哽咽", "gengye"),
    ("咽喉", "yanhou"),
    // 系 (ji vs xi)
    ("系鞋带", "jixiedai"),
    ("关系", "guanxi"),
    ("联系", "lianxi"),
    ("系列", "xilie"),
    // 角 (jue vs jiao)
    ("角色", "juese"),
    ("主角", "zhujue"),
    ("配角", "peijue"),
    ("角落", "jiaoluo"),
    ("角度", "jiaodu"),
    // 地 (de vs di)
    ("慢慢地", "manmande"),
    ("轻轻地", "qingqingde"),
    ("静静地", "jingjingde"),
    ("悄悄地", "qiaoqiaode"),
    ("大地", "dadi"),
    ("地方", "difang"),
    ("地球", "diqiu"),
    // High-frequency lyric words for clean Jieba phrase boundaries
    ("我们", ""),
    ("你们", ""),
    ("他们", ""),
    ("自己", ""),
    ("什么", "shenme"),
    ("怎么", "zenme"),
    ("那么", "name"),
    ("这么", "zheme"),
    ("因为", "yinwei"),
    ("所以", "suoyi"),
    ("可以", ""),
    ("已经", ""),
    ("世界", ""),
    ("爱情", ""),
    ("梦想", ""),
    ("回忆", ""),
    ("永远", ""),
    ("今天", ""),
    ("明天", ""),
    ("昨天", ""),
    ("未来", ""),
    ("星星", ""),
    ("月亮", ""),
    ("太阳", ""),
    ("阳光", ""),
    ("眼睛", ""),
    ("心跳", ""),
    ("声音", ""),
    ("故事", ""),
    ("生活", ""),
    ("生命", ""),
    ("自由", ""),
    ("幸福", ""),
    ("伤心", ""),
    ("难过", ""),
    ("寂寞", ""),
    ("孤独", ""),
    ("拥抱", ""),
    ("微笑", ""),
    ("眼泪", ""),
    ("再见", ""),
    ("你好", ""),
    ("谢谢", ""),
    ("对不起", ""),
    ("朋友", ""),
    ("恋人", ""),
    ("黑夜", ""),
    ("清晨", ""),
    ("黄昏", ""),
    ("大海", ""),
    ("天空", ""),
    ("城市", ""),
    ("翅膀", ""),
    ("飞翔", ""),
    ("奔跑", ""),
    ("等待", ""),
    ("寻找", ""),
    ("忘记", ""),
    ("相信", ""),
    ("希望", ""),
    ("光芒", ""),
    ("奇迹", ""),
    ("让我", ""),
    ("一起", ""),
    ("一切", ""),
    ("时间", ""),
    ("瞬间", ""),
    ("房间", ""),
    ("空间", ""),
    ("吉他", ""),
    ("钢琴", ""),
    ("旋律", "xuanlv"),
    ("歌曲", "gequ"),
];

fn chinese_phrase_to_pinyin(
    phrase: &str,
    overrides: &HashMap<String, String>,
    uroman: &Uroman,
) -> String {
    if let Some(exact) = overrides.get(phrase) {
        return exact.clone();
    }

    let mut out = String::with_capacity(phrase.len() * 2);
    for ch in phrase.chars() {
        if let Some(py) = ch.to_pinyin() {
            out.push_str(py.plain());
        } else if is_han(ch) {
            let mut tmp = [0u8; 4];
            let s = ch.encode_utf8(&mut tmp);
            let rom = uroman
                .romanize_string::<rom_format::Str>(s, Some("zho"))
                .to_string();
            out.push_str(&rom);
        } else if ch.is_ascii_alphabetic() {
            out.push(ch.to_ascii_lowercase());
        }
    }
    out
}

// ============================================================================
// Line -> Script Runs Splitter (Lossless Byte-Range Partitioning)
// ============================================================================

#[derive(Debug, Clone)]
struct ScriptRun {
    /// Full display byte range in the line (including attached punctuation, BiDi marks, and trailing spaces).
    byte_range: Range<usize>,
    /// Core lexical byte range inside `byte_range` (excluding leading/trailing spaces & outer punctuation).
    core_range: Range<usize>,
    script: TokenScript,
}

fn split_line_into_script_runs(line: &str, han_is_japanese: bool) -> Vec<ScriptRun> {
    let mut runs: Vec<ScriptRun> = Vec::new();
    let mut pos = 0usize;
    let bytes = line.as_bytes();

    // Capture any leading horizontal whitespace to attach onto the very first run.
    let leading_ws_end = scan_whitespace(line, pos);
    let mut pending_prefix_start = if leading_ws_end > pos {
        Some(pos)
    } else {
        None
    };
    pos = leading_ws_end;

    while pos < bytes.len() {
        let chunk_start = pos;
        let chunk_end = scan_non_whitespace(line, pos);
        let ws_end = scan_whitespace(line, chunk_end);
        let chunk = &line[chunk_start..chunk_end];

        let mut chunk_runs = split_chunk_into_runs(line, chunk_start, chunk, han_is_japanese);

        // If this entire chunk is standalone punctuation (e.g. ` - ` or `...`), attach it to the
        // previous token (when one exists) so we don't inject spurious `<star>` tokens between words.
        if chunk_runs.len() == 1
            && chunk_runs[0].script == TokenScript::Punctuation
            && let Some(prev) = runs.last_mut()
        {
            prev.byte_range.end = ws_end;
            pos = ws_end;
            continue;
        }

        // Attach leading prefix whitespace to the very first emitted run.
        if let Some(prefix_start) = pending_prefix_start.take()
            && let Some(first) = chunk_runs.first_mut()
        {
            first.byte_range.start = prefix_start;
        }

        // Attach exact trailing horizontal whitespace from the original line to the last run of this chunk.
        if let Some(last) = chunk_runs.last_mut() {
            last.byte_range.end = ws_end;
        }

        runs.extend(chunk_runs);
        pos = ws_end;
    }

    runs
}

fn split_chunk_into_runs(
    line: &str,
    chunk_start: usize,
    chunk: &str,
    han_is_japanese: bool,
) -> Vec<ScriptRun> {
    if chunk.is_empty() {
        return Vec::new();
    }

    // 1. Check whether the entire non-whitespace chunk is a standalone numeric expression
    //    (e.g. `1999`, `2026.`, `100%`, `7,`, `'99`, `3.14`, `$50`, `1st`).
    let stripped_bidi: String = chunk.chars().filter(|&c| !is_bidi_control(c)).collect();
    if classify_number_for_alignment(&stripped_bidi, Some("en")) != NumberAlignment::NotNumeric {
        let full = chunk_start..(chunk_start + chunk.len());
        return vec![ScriptRun {
            byte_range: full.clone(),
            core_range: full,
            script: TokenScript::Numeric,
        }];
    }

    // 2. Partition into contiguous same-script runs (handling mixed scripts with no spaces,
    //    like `愛してるbaby`, `1999年`, `Hello,世界`, `well-known`, `don't`).
    let chars: Vec<(usize, char)> = chunk.char_indices().collect();
    let mut raw: Vec<(Range<usize>, Range<usize>, TokenScript)> = Vec::new();

    let mut i = 0;
    while i < chars.len() {
        let span_start = chars[i].0;

        // Skip leading punctuation / BiDi marks into the next lexical run.
        while i < chars.len() && is_non_lexical_boundary(chars[i].1, &chars, i) {
            i += 1;
        }

        if i >= chars.len() {
            // Trailing punctuation / BiDi marks only.
            let full = (chunk_start + span_start)..(chunk_start + chunk.len());
            if let Some((prev_full, _, _)) = raw.last_mut() {
                prev_full.end = full.end;
            } else {
                raw.push((full.clone(), full, TokenScript::Punctuation));
            }
            break;
        }

        let core_start = chars[i].0;
        let run_script = classify_char_script(chars[i].1, han_is_japanese);
        i += 1;

        while i < chars.len() {
            let ch = chars[i].1;

            // Keep internal apostrophe inside contractions (`don't`, `l'amour`, `i'm`) when flanked
            // by letters of the same script (or Latin).
            if ch == '\''
                && i + 1 < chars.len()
                && classify_char_script(chars[i + 1].1, han_is_japanese) == run_script
                && matches!(
                    run_script,
                    TokenScript::Latin | TokenScript::Cyrillic | TokenScript::Other
                )
            {
                i += 1;
                continue;
            }

            // Keep `%` / `.` / `:` attached inside numeric runs (`100%`, `3.14`).
            if run_script == TokenScript::Numeric
                && (ch == '%'
                    || ch == '％'
                    || (matches!(ch, '.' | ',' | ':')
                        && chars
                            .get(i + 1)
                            .is_some_and(|&(_, next)| is_any_digit(next))))
            {
                i += 1;
                continue;
            }

            // Combining marks & Perso-Arabic ZWNJ stay with their base script run.
            if is_combining_mark(ch) || ch == '\u{200C}' {
                i += 1;
                continue;
            }

            // Japanese chōonpu `ー` stays inside Japanese runs.
            if run_script == TokenScript::Japanese && ch == 'ー' {
                i += 1;
                continue;
            }

            if is_non_lexical_boundary(ch, &chars, i) {
                break;
            }

            let next_script = classify_char_script(ch, han_is_japanese);
            if next_script != run_script {
                break;
            }
            i += 1;
        }

        let core_end = if i < chars.len() {
            chars[i].0
        } else {
            chunk.len()
        };

        // Attach immediately following closing punctuation / hyphens / BiDi marks up to the next
        // lexical character (if any), keeping opening brackets/quotes attached to the NEXT run!
        let mut attach_end = core_end;
        while i < chars.len() && is_non_lexical_boundary(chars[i].1, &chars, i) {
            let ch = chars[i].1;
            let has_following_lexical = chars[i + 1..]
                .iter()
                .enumerate()
                .any(|(off, &(_, c))| !is_non_lexical_boundary(c, &chars, i + 1 + off));
            if has_following_lexical && is_opening_punctuation(ch) {
                break;
            }
            i += 1;
            attach_end = if i < chars.len() {
                chars[i].0
            } else {
                chunk.len()
            };
        }

        let full_range = (chunk_start + span_start)..(chunk_start + attach_end);
        let core_range = (chunk_start + core_start)..(chunk_start + core_end);
        let _ = line;
        raw.push((full_range, core_range, run_script));
    }

    raw.into_iter()
        .map(|(byte_range, core_range, script)| ScriptRun {
            byte_range,
            core_range,
            script,
        })
        .collect()
}

fn is_non_lexical_boundary(ch: char, chars: &[(usize, char)], idx: usize) -> bool {
    if is_bidi_control(ch) {
        return true;
    }
    if is_combining_mark(ch) || ch == 'ー' {
        return false;
    }
    if ch.is_alphanumeric() {
        return false;
    }
    // Treat `'` as non-lexical at boundaries (internal contractions are handled in the loop).
    if ch == '\'' {
        let prev_alpha = idx > 0 && chars[idx - 1].1.is_alphabetic();
        let next_alpha = chars.get(idx + 1).is_some_and(|&(_, c)| c.is_alphabetic());
        return !(prev_alpha && next_alpha);
    }
    true
}

fn is_opening_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '(' | '[' | '{' | '«' | '„' | '“' | '‘' | '¡' | '¿' | '（' | '【' | '「' | '『' | '《'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
    )
}

fn scan_whitespace(s: &str, start: usize) -> usize {
    let mut pos = start;
    for (rel, ch) in s[start..].char_indices() {
        if !ch.is_whitespace() {
            return start + rel;
        }
        pos = start + rel + ch.len_utf8();
    }
    pos
}

fn scan_non_whitespace(s: &str, start: usize) -> usize {
    let mut pos = start;
    for (rel, ch) in s[start..].char_indices() {
        if ch.is_whitespace() {
            return start + rel;
        }
        pos = start + rel + ch.len_utf8();
    }
    pos
}

// ============================================================================
// Emission Helpers (Maintaining Exact Bidirectional Display <-> CTC Maps)
// ============================================================================

#[allow(clippy::too_many_arguments)]
fn push_aligned_token(
    tokens: &mut Vec<AlignedToken>,
    ctc_tokens: &mut Vec<String>,
    ctc_to_display: &mut Vec<(usize, usize)>,
    line_index: usize,
    display: String,
    line_byte_range: Range<usize>,
    script: TokenScript,
    ctc_symbols: Vec<CtcSymbol>,
) {
    let ctc_symbols = if ctc_symbols.is_empty() {
        vec![CtcSymbol::Star]
    } else {
        ctc_symbols
    };
    let ctc_text = format_ctc_symbols(&ctc_symbols);
    let token_index = tokens.len();
    let ctc_start = ctc_tokens.len();
    ctc_tokens.push(ctc_text.clone());
    ctc_to_display.push((line_index, token_index));
    let ctc_end = ctc_tokens.len();

    tokens.push(AlignedToken {
        line_index,
        token_index,
        display,
        line_byte_range,
        script,
        ctc_text,
        ctc_symbols,
        ctc_span: ctc_start..ctc_end,
    });
}

// Clean single helper taking `line` so zero slices are duplicated or misaligned.
#[allow(clippy::too_many_arguments)]
fn emit_sub_ranges_from_line<F>(
    line: &str,
    tokens: &mut Vec<AlignedToken>,
    ctc_tokens: &mut Vec<String>,
    ctc_to_display: &mut Vec<(usize, usize)>,
    line_index: usize,
    run_range: Range<usize>,
    core_range: Range<usize>,
    script: TokenScript,
    sub_ranges: Vec<Range<usize>>,
    mut romanize_sub: F,
) where
    F: FnMut(&str) -> Vec<CtcSymbol>,
{
    let pieces: Vec<(Range<usize>, Vec<CtcSymbol>)> = sub_ranges
        .into_iter()
        .map(|r| {
            let abs = (core_range.start + r.start)..(core_range.start + r.end);
            let syms = romanize_sub(&line[abs]);
            (r, syms)
        })
        .collect();
    emit_pieces_from_line(
        line,
        tokens,
        ctc_tokens,
        ctc_to_display,
        line_index,
        run_range,
        core_range,
        script,
        pieces,
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_pieces_from_line(
    line: &str,
    tokens: &mut Vec<AlignedToken>,
    ctc_tokens: &mut Vec<String>,
    ctc_to_display: &mut Vec<(usize, usize)>,
    line_index: usize,
    run_range: Range<usize>,
    core_range: Range<usize>,
    script: TokenScript,
    pieces: Vec<SubTokenPiece>,
) {
    let count = pieces.len();
    if count == 0 {
        return;
    }

    for (idx, (rel_range, syms)) in pieces.into_iter().enumerate() {
        let abs_start = if idx == 0 {
            run_range.start
        } else {
            core_range.start + rel_range.start
        };
        let abs_end = if idx + 1 == count {
            run_range.end
        } else {
            core_range.start + rel_range.end
        };
        let display = line[abs_start..abs_end].to_owned();
        push_aligned_token(
            tokens,
            ctc_tokens,
            ctc_to_display,
            line_index,
            display,
            abs_start..abs_end,
            script,
            syms,
        );
    }
}

// ============================================================================
// Unicode Script Classifiers
// ============================================================================

/// Detects the primary script of a standalone text string (used by both tokenizer and fetcher guard).
#[must_use]
pub fn detect_primary_script(text: &str) -> TokenScript {
    let has_kana = text.chars().any(is_kana);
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
    let mut other_count = 0usize;

    for ch in text.chars() {
        if !ch.is_alphabetic() {
            continue;
        }
        let s = classify_char_script(ch, has_kana);
        if let Some(entry) = counts.iter_mut().find(|(k, _)| *k == s) {
            entry.1 += 1;
        } else {
            other_count += 1;
        }
    }

    let (best_script, best_count) = counts
        .into_iter()
        .max_by_key(|&(_, count)| count)
        .unwrap_or((TokenScript::Other, 0));

    if best_count == 0 {
        if other_count > 0 {
            TokenScript::Other
        } else if text.chars().any(is_any_digit) {
            TokenScript::Numeric
        } else {
            TokenScript::Punctuation
        }
    } else if other_count > best_count {
        TokenScript::Other
    } else {
        best_script
    }
}

/// Classifies a single Unicode character into a [`TokenScript`].
#[must_use]
pub fn classify_char_script(ch: char, han_is_japanese: bool) -> TokenScript {
    if is_any_digit(ch) {
        return TokenScript::Numeric;
    }
    if is_kana(ch) {
        return TokenScript::Japanese;
    }
    if is_hangul(ch) {
        return TokenScript::Korean;
    }
    if is_han(ch) {
        return if han_is_japanese {
            TokenScript::Japanese
        } else {
            TokenScript::Chinese
        };
    }
    if is_latin(ch) {
        return TokenScript::Latin;
    }
    if is_cyrillic(ch) {
        return TokenScript::Cyrillic;
    }
    if is_greek(ch) {
        return TokenScript::Greek;
    }
    if is_arabic_letter(ch) {
        return TokenScript::Arabic;
    }
    if is_hebrew_letter(ch) {
        return TokenScript::Hebrew;
    }
    if is_indic(ch) {
        return TokenScript::Indic;
    }
    if is_thai(ch) {
        return TokenScript::Thai;
    }
    if is_lao(ch) {
        return TokenScript::Lao;
    }
    if is_khmer(ch) {
        return TokenScript::Khmer;
    }
    if is_myanmar(ch) {
        return TokenScript::Myanmar;
    }
    if ch.is_alphabetic() {
        return TokenScript::Other;
    }
    TokenScript::Punctuation
}

fn infer_line_digit_lang(line: &str, lang_hint: Option<&str>, han_is_japanese: bool) -> Option<String> {
    if let Some(hint) = lang_hint
        && !hint.trim().is_empty()
    {
        return Some(hint.trim().to_owned());
    }
    match detect_primary_script(line) {
        TokenScript::Latin => Some("en".to_owned()),
        TokenScript::Cyrillic => Some("ru".to_owned()),
        TokenScript::Japanese => Some("ja".to_owned()),
        TokenScript::Korean => Some("ko".to_owned()),
        TokenScript::Chinese => Some(if han_is_japanese { "ja" } else { "zh" }.to_owned()),
        TokenScript::Arabic => Some("ar".to_owned()),
        TokenScript::Thai => Some("th".to_owned()),
        TokenScript::Numeric => Some("en".to_owned()),
        _ => None,
    }
}

fn uroman_lcode_for_token(script: TokenScript, lang_hint: Option<&str>) -> Option<&str> {
    match script {
        TokenScript::Latin => lang_hint.and_then(iso639_1_to_3),
        TokenScript::Cyrillic => lang_hint
            .and_then(iso639_1_to_3)
            .filter(|c| matches!(*c, "rus" | "ukr" | "bul" | "srp" | "bel" | "mkd" | "kaz"))
            .or(Some("rus")),
        other => other.uroman_lcode(),
    }
}

fn iso639_1_to_3(code: &str) -> Option<&'static str> {
    let primary = code.trim().to_ascii_lowercase();
    let primary = primary.split(['-', '_']).next().unwrap_or("");
    match primary {
        "en" | "eng" => Some("eng"),
        "ru" | "rus" => Some("rus"),
        "uk" | "ukr" => Some("ukr"),
        "pl" | "pol" => Some("pol"),
        "es" | "spa" => Some("spa"),
        "fr" | "fra" | "fre" => Some("fra"),
        "de" | "deu" | "ger" => Some("deu"),
        "it" | "ita" => Some("ita"),
        "pt" | "por" => Some("por"),
        "ar" | "ara" => Some("ara"),
        "he" | "heb" => Some("heb"),
        "fa" | "fas" | "per" => Some("fas"),
        "ur" | "urd" => Some("urd"),
        "el" | "ell" | "gre" => Some("ell"),
        "hi" | "hin" => Some("hin"),
        "th" | "tha" => Some("tha"),
        "lo" | "lao" => Some("lao"),
        "km" | "khm" => Some("khm"),
        "my" | "mya" => Some("mya"),
        "ja" | "jp" | "jpn" => Some("jpn"),
        "ko" | "kr" | "kor" => Some("kor"),
        "zh" | "zho" | "chi" => Some("zho"),
        _ => None,
    }
}

#[inline]
fn is_any_digit(ch: char) -> bool {
    ch.is_ascii_digit()
        || matches!(
            ch,
            '\u{FF10}'..='\u{FF19}' | '\u{0660}'..='\u{0669}' | '\u{06F0}'..='\u{06F9}'
        )
}

#[inline]
fn is_latin(ch: char) -> bool {
    matches!(
        ch,
        'A'..='Z'
        | 'a'..='z'
        | '\u{00C0}'..='\u{00D6}'
        | '\u{00D8}'..='\u{00F6}'
        | '\u{00F8}'..='\u{024F}'
        | '\u{1E00}'..='\u{1EFF}'
    )
}

#[inline]
fn is_cyrillic(ch: char) -> bool {
    matches!(ch, '\u{0400}'..='\u{052F}' | '\u{2DE0}'..='\u{2DFF}' | '\u{A640}'..='\u{A69F}')
}

#[inline]
fn is_greek(ch: char) -> bool {
    matches!(ch, '\u{0370}'..='\u{03FF}' | '\u{1F00}'..='\u{1FFF}')
}

#[inline]
fn is_arabic_letter(ch: char) -> bool {
    matches!(
        ch,
        '\u{0600}'..='\u{065F}'
        | '\u{066E}'..='\u{06EF}'
        | '\u{06FA}'..='\u{06FF}'
        | '\u{0750}'..='\u{077F}'
        | '\u{08A0}'..='\u{08FF}'
        | '\u{FB50}'..='\u{FDFF}'
        | '\u{FE70}'..='\u{FEFF}'
    )
}

#[inline]
fn is_hebrew_letter(ch: char) -> bool {
    matches!(ch, '\u{0590}'..='\u{05FF}' | '\u{FB1D}'..='\u{FB4F}')
}

#[inline]
fn is_indic(ch: char) -> bool {
    matches!(ch, '\u{0900}'..='\u{0DFF}')
}

#[inline]
fn is_thai(ch: char) -> bool {
    matches!(ch, '\u{0E00}'..='\u{0E7F}')
}

#[inline]
fn is_lao(ch: char) -> bool {
    matches!(ch, '\u{0E80}'..='\u{0EFF}')
}

#[inline]
fn is_khmer(ch: char) -> bool {
    matches!(ch, '\u{1780}'..='\u{17FF}' | '\u{19E0}'..='\u{19FF}')
}

#[inline]
fn is_myanmar(ch: char) -> bool {
    matches!(
        ch,
        '\u{1000}'..='\u{109F}'
        | '\u{A9E0}'..='\u{A9FF}'
        | '\u{AA60}'..='\u{AA7F}'
        | '\u{116D0}'..='\u{116FF}'
    )
}

#[inline]
pub(crate) fn is_hiragana(ch: char) -> bool {
    matches!(ch, '\u{3040}'..='\u{309F}')
}

#[inline]
pub(crate) fn is_katakana(ch: char) -> bool {
    matches!(
        ch,
        '\u{30A0}'..='\u{30FF}' | '\u{31F0}'..='\u{31FF}' | '\u{FF65}'..='\u{FF9F}'
    )
}

#[inline]
pub(crate) fn is_kana(ch: char) -> bool {
    is_hiragana(ch) || is_katakana(ch)
}

#[inline]
pub(crate) fn is_han(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{F900}'..='\u{FAFF}'
        | '\u{20000}'..='\u{323AF}'
    )
}

#[inline]
pub(crate) fn is_hangul(ch: char) -> bool {
    matches!(
        ch,
        '\u{1100}'..='\u{11FF}'
        | '\u{3130}'..='\u{318F}'
        | '\u{A960}'..='\u{A97F}'
        | '\u{AC00}'..='\u{D7AF}'
        | '\u{D7B0}'..='\u{D7FF}'
    )
}

#[inline]
fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

#[inline]
fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
        | '\u{0483}'..='\u{0489}'
        | '\u{0591}'..='\u{05BD}'
        | '\u{05BF}'
        | '\u{05C1}'..='\u{05C2}'
        | '\u{05C4}'..='\u{05C5}'
        | '\u{05C7}'
        | '\u{0610}'..='\u{061A}'
        | '\u{064B}'..='\u{065F}'
        | '\u{0670}'
        | '\u{0E31}'
        | '\u{0E34}'..='\u{0E3A}'
        | '\u{0E47}'..='\u{0E4E}'
        | '\u{0EB1}'
        | '\u{0EB4}'..='\u{0EBC}'
        | '\u{0EC8}'..='\u{0ECD}'
        | '\u{102B}'..='\u{103E}'
        | '\u{17B4}'..='\u{17D3}'
        | '\u{3099}'..='\u{309A}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use lindera::dictionary::{DictionaryBuilder, Metadata, Schema};
    use lyricsync_core::{
        LyricsDocument, LyricsSource, SyncMode, SyncedLine, SyncedWord, TrackMetadata,
        parse_lyricsfile_yaml, to_lyricsfile_yaml,
    };

    fn assert_bidirectional_and_ctc_invariants(res: &TokenizedLyrics) {
        assert_eq!(res.ctc_tokens.len(), res.ctc_to_display.len());

        for (line_idx, line) in res.lines.iter().enumerate() {
            assert_eq!(line.line_index, line_idx);
            assert_eq!(
                line.reconstructed_text(),
                line.text,
                "lossless display reconstruction failed on line {line_idx}: {:?}",
                line.tokens.iter().map(|t| &t.display).collect::<Vec<_>>()
            );

            for (tok_idx, tok) in line.tokens.iter().enumerate() {
                assert_eq!(tok.line_index, line_idx);
                assert_eq!(tok.token_index, tok_idx);
                assert_eq!(&line.text[tok.line_byte_range.clone()], tok.display);
                assert!(
                    is_valid_ctc_string(&tok.ctc_text),
                    "invalid CTC string {:?} for display {:?}",
                    tok.ctc_text,
                    tok.display
                );
                assert_eq!(format_ctc_symbols(&tok.ctc_symbols), tok.ctc_text);
                assert!(!tok.ctc_span.is_empty());

                for ctc_idx in tok.ctc_span.clone() {
                    assert_eq!(res.ctc_to_display[ctc_idx], (line_idx, tok_idx));
                    assert_eq!(res.display_token_for_ctc(ctc_idx), Some(tok));
                }
            }
        }
    }

    /// Builds a real Lindera v3 IPADIC-schema dictionary in `out_dir` for end-to-end `mmap` tests.
    fn build_mini_ipadic(out_dir: &Path) {
        let src_dir = out_dir.parent().unwrap().join("_src_ipadic");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(out_dir).unwrap();

        fs::write(
            src_dir.join("char.def"),
            "\
DEFAULT 0 1 0
SPACE 0 1 0
KANJI 0 0 2
HIRAGANA 1 1 0
KATAKANA 1 1 0
0x0020 SPACE
0x3041..0x309F HIRAGANA
0x30A1..0x30FF KATAKANA
0x4E00..0x9FFF KANJI
",
        )
        .unwrap();

        fs::write(
            src_dir.join("unk.def"),
            "\
DEFAULT,0,0,5000,名詞,一般,*,*,*,*,*,*,*
SPACE,0,0,5000,記号,空白,*,*,*,*,*,*,*
KANJI,0,0,5000,名詞,一般,*,*,*,*,*,*,*
HIRAGANA,0,0,5000,名詞,一般,*,*,*,*,*,*,*
KATAKANA,0,0,5000,名詞,一般,*,*,*,*,*,*,*
",
        )
        .unwrap();

        fs::write(src_dir.join("matrix.def"), "2 2\n0 0 0\n0 1 0\n1 0 0\n1 1 0\n").unwrap();

        // Standard IPADIC 13-column CSV: surface,left,right,cost,pos,p1,p2,p3,ctype,cform,base,reading,pronunciation
        fs::write(
            src_dir.join("lex.csv"),
            "\
私,1,1,100,名詞,代名詞,一般,*,*,*,私,ワタシ,ワタシ
は,1,1,100,助詞,係助詞,*,*,*,*,は,ハ,ワ
東京,1,1,100,名詞,固有名詞,地域,一般,*,*,東京,トウキョウ,トーキョー
へ,1,1,100,助詞,格助詞,一般,*,*,*,へ,ヘ,エ
行く,1,1,100,動詞,自立,*,*,五段・カ行促音便,基本形,行く,イク,イク
水,1,1,100,名詞,一般,*,*,*,*,水,ミズ,ミズ
を,1,1,100,助詞,格助詞,一般,*,*,*,を,ヲ,オ
飲む,1,1,100,動詞,自立,*,*,五段・マ行,基本形,飲む,ノム,ノム
花,1,1,100,名詞,一般,*,*,*,*,花,ハナ,ハナ
君,1,1,100,名詞,代名詞,一般,*,*,*,君,キミ,キミ
の,1,1,100,助詞,連体化,*,*,*,*,の,ノ,ノ
名,1,1,100,名詞,一般,*,*,*,*,名,ナ,ナ
テスト,1,1,100,名詞,サ変接続,*,*,*,*,テスト,テスト,テスト
",
        )
        .unwrap();

        let ipadic_schema = Schema::new(vec![
            "surface".to_owned(),
            "left_context_id".to_owned(),
            "right_context_id".to_owned(),
            "cost".to_owned(),
            "part_of_speech".to_owned(),
            "part_of_speech_subcategory_1".to_owned(),
            "part_of_speech_subcategory_2".to_owned(),
            "part_of_speech_subcategory_3".to_owned(),
            "conjugation_type".to_owned(),
            "conjugation_form".to_owned(),
            "base_form".to_owned(),
            "reading".to_owned(),
            "pronunciation".to_owned(),
        ]);
        let user_schema = Schema::new(vec![
            "surface".to_owned(),
            "part_of_speech".to_owned(),
            "reading".to_owned(),
        ]);
        let meta = Metadata::new(
            "ipadic".to_owned(),
            "UTF-8".to_owned(),
            -10000,
            1,
            1,
            "*".to_owned(),
            false,
            false,
            ipadic_schema,
            user_schema,
        );
        DictionaryBuilder::new(meta)
            .build_dictionary(&src_dir, out_dir)
            .unwrap();
        let _ = fs::remove_dir_all(&src_dir);
    }

    /// Builds a real Lindera v3 ko-dic-schema dictionary in `out_dir` for end-to-end `mmap` tests.
    fn build_mini_ko_dic(out_dir: &Path) {
        let src_dir = out_dir.parent().unwrap().join("_src_kodic");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(out_dir).unwrap();

        fs::write(
            src_dir.join("char.def"),
            "\
DEFAULT 0 1 0
SPACE 0 1 0
HANGUL 1 1 0
0x0020 SPACE
0xAC00..0xD7A3 HANGUL
",
        )
        .unwrap();

        fs::write(
            src_dir.join("unk.def"),
            "\
DEFAULT,0,0,5000,UNKNOWN,*,*,*,*,*,*,*
SPACE,0,0,5000,SY,*,*,*,*,*,*,*
HANGUL,0,0,5000,NNG,*,*,*,*,*,*,*
",
        )
        .unwrap();

        fs::write(src_dir.join("matrix.def"), "2 2\n0 0 0\n0 1 0\n1 0 0\n1 1 0\n").unwrap();

        // Include BOTH whole-word entries (`신라`, `국물`, `합니다`) and split morphemes (`같`+`이`)
        // to prove cross-morpheme palatalization (`같이 -> ga + chi == gachi`) works seamlessly!
        fs::write(
            src_dir.join("lex.csv"),
            "\
같,1,1,100,VA,*,T,같,*,*,*,*
이,1,1,100,MAG,*,F,이,*,*,*,*
신라,1,1,100,NNP,*,F,신라,*,*,*,*
국물,1,1,100,NNG,*,T,국물,*,*,*,*
합니다,1,1,100,VV,*,F,합니다,*,*,*,*
사랑해,1,1,100,VV,*,F,사랑해,*,*,*,*
",
        )
        .unwrap();

        let ko_schema = Schema::new(vec![
            "surface".to_owned(),
            "left_context_id".to_owned(),
            "right_context_id".to_owned(),
            "cost".to_owned(),
            "pos".to_owned(),
            "semantic_class".to_owned(),
            "has_jongseong".to_owned(),
            "reading".to_owned(),
            "type".to_owned(),
            "start_pos".to_owned(),
            "end_pos".to_owned(),
            "expression".to_owned(),
        ]);
        let user_schema = Schema::new(vec![
            "surface".to_owned(),
            "pos".to_owned(),
            "reading".to_owned(),
        ]);
        let meta = Metadata::new(
            "ko-dic".to_owned(),
            "UTF-8".to_owned(),
            -10000,
            1,
            1,
            "*".to_owned(),
            false,
            false,
            ko_schema,
            user_schema,
        );
        DictionaryBuilder::new(meta)
            .build_dictionary(&src_dir, out_dir)
            .unwrap();
        let _ = fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn english_with_typographic_apostrophes_and_punctuation() {
        let rom = Romanizer::with_fallback(Some("en"));
        let res = rom
            .tokenize_lyrics("[Verse 1]\nI\u{2019}m not gonna stop, don\u{2019}t you know?", None)
            .unwrap();

        assert_bidirectional_and_ctc_invariants(&res);
        assert_eq!(res.lines.len(), 1);
        assert_eq!(res.lines[0].text, "I'm not gonna stop, don't you know?");

        let displays: Vec<&str> = res.lines[0].tokens.iter().map(|t| t.display.as_str()).collect();
        assert_eq!(
            displays,
            vec!["I'm ", "not ", "gonna ", "stop, ", "don't ", "you ", "know?"]
        );
        assert_eq!(
            res.ctc_tokens,
            vec!["i'm", "not", "gonna", "stop", "don't", "you", "know"]
        );
    }

    #[test]
    fn russian_polish_and_spanish_uroman_word_by_word() {
        let rom = Romanizer::with_fallback(None);

        // Russian
        let ru = rom.tokenize_lyrics("Привет, мир! Ночь.", Some("ru")).unwrap();
        assert_bidirectional_and_ctc_invariants(&ru);
        assert_eq!(ru.lines[0].tokens.len(), 3);
        assert_eq!(ru.lines[0].tokens[0].script, TokenScript::Cyrillic);
        assert_eq!(ru.lines[0].tokens[0].display, "Привет, ");
        assert_eq!(ru.lines[0].tokens[0].ctc_text, "privet");
        assert_eq!(ru.lines[0].tokens[1].ctc_text, "mir");
        assert!(ru.lines[0].tokens[2].ctc_text.starts_with("noch"));

        // Polish diacritics (`ł`, `ą`, `ę`, `ś`, `ć`, `ż`, `ó`, `ź`)
        let pl = rom
            .tokenize_lyrics("Żółć, łąka, śpiewać, cześć!", Some("pl"))
            .unwrap();
        assert_bidirectional_and_ctc_invariants(&pl);
        assert_eq!(pl.lines[0].tokens.len(), 4);
        assert_eq!(pl.lines[0].tokens[0].display, "Żółć, ");
        assert_eq!(pl.lines[0].tokens[0].ctc_text, "zolc");
        assert_eq!(pl.lines[0].tokens[1].ctc_text, "laka");
        assert_eq!(pl.lines[0].tokens[2].ctc_text, "spiewac");
        assert_eq!(pl.lines[0].tokens[3].ctc_text, "czesc");

        // Spanish (`ñ`, `á`, `ó`, `¡`, `¿`)
        let es = rom
            .tokenize_lyrics("¡Hola, niño! ¿Dónde estás?", Some("es"))
            .unwrap();
        assert_bidirectional_and_ctc_invariants(&es);
        assert_eq!(es.lines[0].tokens.len(), 4);
        assert_eq!(es.lines[0].tokens[0].display, "¡Hola, ");
        assert_eq!(es.lines[0].tokens[0].ctc_text, "hola");
        assert_eq!(es.lines[0].tokens[1].ctc_text, "nino");
        assert_eq!(es.lines[0].tokens[2].ctc_text, "donde");
        assert_eq!(es.lines[0].tokens[3].ctc_text, "estas");
    }

    #[test]
    fn japanese_missing_dictionary_signal_and_mmap_lindera_with_sung_particles() {
        let tmp = tempfile::tempdir().unwrap();
        let dicts_dir = tmp.path().join("dicts");
        fs::create_dir_all(&dicts_dir).unwrap();

        // 1. Strict mode signals `MissingDictionary("ipadic-v{SCHEMA}")` when dict is absent.
        let strict_rom = Romanizer::with_dicts_dir(&dicts_dir);
        let err = strict_rom
            .tokenize_lyrics("私は東京へ行く", Some("ja"))
            .unwrap_err();
        match err {
            RomanizeError::MissingDictionary(id) => assert_eq!(id, ipadic_dict_id()),
            other => panic!("expected MissingDictionary, got {other:?}"),
        }

        // 2. Build a real Lindera IPADIC dictionary in `cache/dicts/ipadic-v{SCHEMA}/` and mmap-load it.
        build_mini_ipadic(&dicts_dir.join(ipadic_dict_id()));
        let res = strict_rom
            .tokenize_lyrics("私は東京へ行く\n水を飲む\n花", Some("ja"))
            .unwrap();
        assert_bidirectional_and_ctc_invariants(&res);

        // Line 0: `私` `は` `東京` `へ` `行く` -> particles `は -> wa`, `へ -> e`!
        let line0_disp: Vec<&str> = res.lines[0].tokens.iter().map(|t| t.display.as_str()).collect();
        let line0_ctc: Vec<&str> = res.lines[0].tokens.iter().map(|t| t.ctc_text.as_str()).collect();
        assert_eq!(line0_disp, vec!["私", "は", "東京", "へ", "行く"]);
        assert!(
            !line0_disp.iter().any(|d| d.contains(' ')),
            "must NOT insert spaces between JP tokens: {line0_disp:?}"
        );
        assert_eq!(line0_ctc, vec!["watashi", "wa", "tookyoo", "e", "iku"]);

        // Line 1: `水` `を` `飲む` -> particle `を -> o`!
        let line1_disp: Vec<&str> = res.lines[1].tokens.iter().map(|t| t.display.as_str()).collect();
        let line1_ctc: Vec<&str> = res.lines[1].tokens.iter().map(|t| t.ctc_text.as_str()).collect();
        assert_eq!(line1_disp, vec!["水", "を", "飲む"]);
        assert_eq!(line1_ctc, vec!["mizu", "o", "nomu"]);

        // Line 2: non-particle `花` stays `hana` (NOT `wana`).
        assert_eq!(res.lines[2].tokens[0].ctc_text, "hana");

        // 3. Fallback mode (pure Kana) also applies `は -> wa`, `へ -> e`, `を -> o` with zero spaces.
        let fallback_rom = Romanizer::with_fallback(Some("ja"));
        let fb = fallback_rom
            .tokenize_lyrics("わたしはとうきょうへいく\nみずをのむ", Some("ja"))
            .unwrap();
        assert_bidirectional_and_ctc_invariants(&fb);
        let fb0_ctc: Vec<&str> = fb.lines[0].tokens.iter().map(|t| t.ctc_text.as_str()).collect();
        assert!(fb0_ctc.contains(&"wa"), "expected particle wa in {fb0_ctc:?}");
        assert!(fb0_ctc.contains(&"e"), "expected particle e in {fb0_ctc:?}");
        let fb1_ctc: Vec<&str> = fb.lines[1].tokens.iter().map(|t| t.ctc_text.as_str()).collect();
        assert!(fb1_ctc.contains(&"o"), "expected particle o in {fb1_ctc:?}");
        assert!(!fb.lines[0].tokens.iter().any(|t| t.display.contains(' ')));
    }

    #[test]
    fn chinese_phrase_segmentation_and_heteronyms_without_spaces() {
        let rom = Romanizer::with_fallback(None);
        let res = rom
            .tokenize_lyrics(
                "音乐让我快乐\n银行去旅行\n长大以后漫长\n重新很重要\n睡觉还是觉得",
                None,
            )
            .unwrap();
        assert_bidirectional_and_ctc_invariants(&res);

        // No artificial spaces inserted between Chinese tokens in display output!
        for line in &res.lines {
            assert!(
                !line.tokens.iter().any(|t| t.display.contains(' ')),
                "unexpected space in Chinese display tokens: {:?}",
                line.tokens.iter().map(|t| &t.display).collect::<Vec<_>>()
            );
            assert!(line.tokens.iter().all(|t| t.script == TokenScript::Chinese));
        }

        // Line 0: `音乐 -> yinyue` vs `快乐 -> kuaile`!
        let l0: Vec<(&str, &str)> = res.lines[0]
            .tokens
            .iter()
            .map(|t| (t.display.as_str(), t.ctc_text.as_str()))
            .collect();
        assert!(l0.contains(&("音乐", "yinyue")), "got {l0:?}");
        assert!(l0.contains(&("快乐", "kuaile")), "got {l0:?}");

        // Line 1: `银行 -> yinhang` vs `旅行 -> lvxing`
        let l1: Vec<(&str, &str)> = res.lines[1]
            .tokens
            .iter()
            .map(|t| (t.display.as_str(), t.ctc_text.as_str()))
            .collect();
        assert!(l1.contains(&("银行", "yinhang")), "got {l1:?}");
        assert!(l1.contains(&("旅行", "lvxing")), "got {l1:?}");

        // Line 2: `长大 -> zhangda` vs `漫长 -> manchang`
        let l2: Vec<(&str, &str)> = res.lines[2]
            .tokens
            .iter()
            .map(|t| (t.display.as_str(), t.ctc_text.as_str()))
            .collect();
        assert!(l2.contains(&("长大", "zhangda")), "got {l2:?}");
        assert!(l2.contains(&("漫长", "manchang")), "got {l2:?}");

        // Line 3: `重新 -> chongxin` vs `重要 -> zhongyao`
        let l3: Vec<(&str, &str)> = res.lines[3]
            .tokens
            .iter()
            .map(|t| (t.display.as_str(), t.ctc_text.as_str()))
            .collect();
        assert!(l3.contains(&("重新", "chongxin")), "got {l3:?}");
        assert!(l3.contains(&("重要", "zhongyao")), "got {l3:?}");

        // Line 4: `睡觉 -> shuijiao` vs `觉得 -> juede` and `还是 -> haishi`
        let l4: Vec<(&str, &str)> = res.lines[4]
            .tokens
            .iter()
            .map(|t| (t.display.as_str(), t.ctc_text.as_str()))
            .collect();
        assert!(l4.contains(&("睡觉", "shuijiao")), "got {l4:?}");
        assert!(l4.contains(&("还是", "haishi")), "got {l4:?}");
        assert!(l4.contains(&("觉得", "juede")), "got {l4:?}");

        // Optional external `cache/dicts/zh-v1/heteronyms.tsv` override works lazily!
        let tmp = tempfile::tempdir().unwrap();
        let zh_dir = tmp.path().join(zh_dict_id());
        fs::create_dir_all(&zh_dir).unwrap();
        fs::write(zh_dir.join("heteronyms.tsv"), "单于\tchanyu\n").unwrap();
        let custom_rom = Romanizer::new(RomanizerConfig {
            dicts_dir: Some(tmp.path().to_path_buf()),
            missing_dictionary_policy: MissingDictionaryPolicy::Fallback,
            ..RomanizerConfig::default()
        });
        let custom_res = custom_rom.tokenize_lyrics("单于", None).unwrap();
        assert_eq!(custom_res.ctc_tokens, vec!["chanyu"]);
    }

    #[test]
    fn korean_assimilation_rules_and_lazy_ko_dic_mmap() {
        // Direct phonological rule verification:
        // Palatalization: 같이 -> gachi, 굳이 -> guji
        assert_eq!(romanize_korean_word("같이"), "gachi");
        assert_eq!(romanize_korean_word("굳이"), "guji");
        // Lateralization: 신라 -> silla, 칼날 -> kallal
        assert_eq!(romanize_korean_word("신라"), "silla");
        assert_eq!(romanize_korean_word("칼날"), "kallal");
        // Nasalization: 국물 -> gungmul, 합니다 -> hamnida, 독립 -> dongnip, 있는 -> inneun
        assert_eq!(romanize_korean_word("국물"), "gungmul");
        assert_eq!(romanize_korean_word("합니다"), "hamnida");
        assert_eq!(romanize_korean_word("독립"), "dongnip");
        assert_eq!(romanize_korean_word("있는"), "inneun");
        // Aspiration & ㅎ-deletion & liaison: 좋다 -> jota, 좋아 -> joa, 음악 -> eumak
        assert_eq!(romanize_korean_word("좋다"), "jota");
        assert_eq!(romanize_korean_word("좋아"), "joa");
        assert_eq!(romanize_korean_word("음악"), "eumak");

        // Lazy external `ko-dic-v{SCHEMA}` missing signal + mmap loading test.
        let tmp = tempfile::tempdir().unwrap();
        let dicts_dir = tmp.path().join("dicts");
        fs::create_dir_all(&dicts_dir).unwrap();

        let strict_rom = Romanizer::with_dicts_dir(&dicts_dir);
        let err = strict_rom.tokenize_lyrics("같이 신라 국물 합니다", None).unwrap_err();
        match err {
            RomanizeError::MissingDictionary(id) => assert_eq!(id, ko_dic_dict_id()),
            other => panic!("expected MissingDictionary for ko-dic, got {other:?}"),
        }

        build_mini_ko_dic(&dicts_dir.join(ko_dic_dict_id()));
        let res = strict_rom
            .tokenize_lyrics("같이 신라 국물 합니다", None)
            .unwrap();
        assert_bidirectional_and_ctc_invariants(&res);

        // Even though `ko-dic` splits `같이` into `같` + `이`, cross-morpheme assimilation yields `ga` + `chi` == `gachi`!
        assert_eq!(res.lines[0].tokens[0].display, "같");
        assert_eq!(res.lines[0].tokens[1].display, "이 ");
        assert_eq!(
            format!("{}{}", res.lines[0].tokens[0].ctc_text, res.lines[0].tokens[1].ctc_text),
            "gachi"
        );
        assert!(res.ctc_tokens.contains(&"silla".to_owned()));
        assert!(res.ctc_tokens.contains(&"gungmul".to_owned()));
        assert!(res.ctc_tokens.contains(&"hamnida".to_owned()));
    }

    #[test]
    fn arabic_unvocalized_internal_stars_and_bidi_preservation() {
        let rom = Romanizer::with_fallback(None);
        let line = "\u{200F}مرحبا بالعالم قلبي";
        let res = rom.tokenize_lyrics(line, Some("ar")).unwrap();
        assert_bidirectional_and_ctc_invariants(&res);

        assert_eq!(res.lines[0].tokens.len(), 3);
        assert_eq!(res.lines[0].tokens[0].display, "\u{200F}مرحبا ");
        assert_eq!(res.lines[0].tokens[1].display, "بالعالم ");
        assert_eq!(res.lines[0].tokens[2].display, "قلبي");
        assert!(res.lines[0].tokens.iter().all(|t| t.script == TokenScript::Arabic));

        // Unvocalized abjad allows internal `<star>` transitions between unwritten consonant vowels.
        assert!(
            res.lines[0]
                .tokens
                .iter()
                .any(|t| t.ctc_symbols.contains(&CtcSymbol::Star)),
            "expected internal <star> transitions for unvocalized Arabic: {:?}",
            res.ctc_tokens
        );
        // Every symbol strictly obeys the 31-char alphabet + `<star>`.
        assert!(res.ctc_tokens.iter().all(|c| is_valid_ctc_string(c)));
    }

    #[test]
    fn thai_segmented_via_icu_without_artificial_spaces() {
        let rom = Romanizer::with_fallback(None);
        let line = "สวัสดีครับขอบคุณมาก";
        let res = rom.tokenize_lyrics(line, Some("th")).unwrap();
        assert_bidirectional_and_ctc_invariants(&res);

        assert!(
            res.lines[0].tokens.len() >= 3,
            "expected ICU4X to segment Thai run into multiple words, got {:?}",
            res.lines[0].tokens.iter().map(|t| &t.display).collect::<Vec<_>>()
        );
        assert!(
            !res.lines[0].tokens.iter().any(|t| t.display.contains(' ')),
            "must NOT inject spaces between Thai tokens"
        );
        assert!(res.lines[0].tokens.iter().all(|t| t.script == TokenScript::Thai));
        assert!(res.ctc_tokens.iter().all(|c| is_valid_ctc_string(c)));
    }

    #[test]
    fn mixed_language_lines_detect_script_per_token() {
        let rom = Romanizer::with_fallback(None);
        let input = "\
Привет world, I\u{2019}m дома!
君の名は my dream
같이 dance tonight
\u{200F}مرحبا \u{200E}Spotify\u{200F} اليوم
听音乐 feeling 快乐";
        let res = rom.tokenize_lyrics(input, None).unwrap();
        assert_bidirectional_and_ctc_invariants(&res);
        assert_eq!(res.lines.len(), 5);

        // Line 0: RU + EN
        let s0: Vec<TokenScript> = res.lines[0].tokens.iter().map(|t| t.script).collect();
        assert_eq!(
            s0,
            vec![
                TokenScript::Cyrillic,
                TokenScript::Latin,
                TokenScript::Latin,
                TokenScript::Cyrillic,
            ]
        );

        // Line 1: JP + EN (`は` -> `wa`, no space invented inside JP, space before `my` preserved!)
        assert!(res.lines[1].tokens.iter().any(|t| t.script == TokenScript::Japanese));
        assert!(res.lines[1].tokens.iter().any(|t| t.script == TokenScript::Latin));
        assert!(
            res.lines[1]
                .tokens
                .iter()
                .any(|t| t.display.trim() == "は" && t.ctc_text == "wa"),
            "expected particle は -> wa in {:?}",
            res.lines[1].tokens
        );

        // Line 2: KO + EN (`같이` -> `gachi`)
        assert_eq!(res.lines[2].tokens[0].script, TokenScript::Korean);
        assert_eq!(res.lines[2].tokens[0].ctc_text, "gachi");
        assert_eq!(res.lines[2].tokens[1].script, TokenScript::Latin);
        assert_eq!(res.lines[2].tokens[1].ctc_text, "dance");

        // Line 3: AR + EN with BiDi controls preserved verbatim
        assert_eq!(res.lines[3].tokens[0].script, TokenScript::Arabic);
        assert_eq!(res.lines[3].tokens[0].display, "\u{200F}مرحبا ");
        assert_eq!(res.lines[3].tokens[1].script, TokenScript::Latin);
        assert_eq!(res.lines[3].tokens[1].display, "\u{200E}Spotify\u{200F} ");
        assert_eq!(res.lines[3].tokens[1].ctc_text, "spotify");
        assert_eq!(res.lines[3].tokens[2].script, TokenScript::Arabic);

        // Line 4: ZH + EN (`音乐 -> yinyue`, `feeling`, `快乐 -> kuaile`)
        assert!(res.lines[4].tokens.iter().any(|t| t.ctc_text == "yinyue"));
        assert!(res.lines[4].tokens.iter().any(|t| t.ctc_text == "feeling"));
        assert!(res.lines[4].tokens.iter().any(|t| t.ctc_text == "kuaile"));
    }

    #[test]
    fn numbers_1999_2026_100_percent_map_to_star_while_preserving_exact_digits_in_lyricsfile() {
        let rom = Romanizer::with_fallback(Some("en"));
        let res = rom
            .tokenize_lyrics("Party like it\u{2019}s 1999, 2026 is 100% and 1 2 3!", None)
            .unwrap();
        assert_bidirectional_and_ctc_invariants(&res);

        let pairs: Vec<(&str, &str)> = res.lines[0]
            .tokens
            .iter()
            .map(|t| (t.display.as_str(), t.ctc_text.as_str()))
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("Party ", "party"),
                ("like ", "like"),
                ("it's ", "it's"),
                ("1999, ", "<star>"),
                ("2026 ", "<star>"),
                ("is ", "is"),
                ("100% ", "<star>"),
                ("and ", "and"),
                ("1 ", "one"),
                ("2 ", "two"),
                ("3!", "three"),
            ]
        );

        // Round-trip display tokens into `Lyricsfile` Draft 1.0 YAML to verify exact original digits survive.
        let words: Vec<SyncedWord> = res.lines[0]
            .tokens
            .iter()
            .enumerate()
            .map(|(idx, tok)| SyncedWord {
                text: tok.display.clone(),
                start_ms: (idx as u64) * 300,
                end_ms: ((idx as u64) + 1) * 300,
                confidence: 0.96,
            })
            .collect();
        let doc = LyricsDocument {
            track: TrackMetadata {
                spotify_uri: "spotify:track:numtest".to_owned(),
                track_name: "1999".to_owned(),
                artist_name: "Test".to_owned(),
                album_name: String::new(),
                duration_ms: 180_000,
                is_local: false,
            },
            sync_mode: SyncMode::WordSynced,
            source: LyricsSource::SpotifyUnsynced,
            language: Some("en".to_owned()),
            instrumental: false,
            offset_ms: 0,
            lines: vec![SyncedLine {
                start_ms: 0,
                end_ms: 3300,
                words,
                text: res.lines[0].text.clone(),
            }],
            plain: res.cleaned_text.clone(),
            attribution: None,
            source_label: None,
            lrclib_publish_status: lyricsync_core::LrclibPublishStatus::NotApplicable,
        };

        let yaml = to_lyricsfile_yaml(&doc);
        let parsed = parse_lyricsfile_yaml(&yaml).unwrap();
        let word_texts: Vec<&str> = parsed.lines[0].words.iter().map(|w| w.text.as_str()).collect();
        assert!(word_texts.contains(&"1999, "));
        assert!(word_texts.contains(&"2026 "));
        assert!(word_texts.contains(&"100% "));
        assert!(word_texts.contains(&"1 "));
        assert!(word_texts.contains(&"3!"));
        assert_eq!(word_texts.concat(), "Party like it's 1999, 2026 is 100% and 1 2 3!");
    }

    #[test]
    fn additional_scripts_hebrew_greek_indic_lao_khmer_myanmar_and_unspaced_mixed() {
        let rom = Romanizer::with_fallback(None);

        // Hebrew (unvocalized abjad), Greek, Devanagari (Indic), Lao, Khmer, Myanmar
        let res = rom
            .tokenize_lyrics(
                "שלום עולם\nΑθήνα μουσική\nनमस्ते दुनिया\nສະບາຍດີ\nសួស្តីកម្ពុជា\nမင်္ဂလာပါ",
                None,
            )
            .unwrap();
        assert_bidirectional_and_ctc_invariants(&res);
        assert_eq!(res.lines[0].tokens[0].script, TokenScript::Hebrew);
        assert_eq!(res.lines[1].tokens[0].script, TokenScript::Greek);
        assert_eq!(res.lines[2].tokens[0].script, TokenScript::Indic);
        assert_eq!(res.lines[3].tokens[0].script, TokenScript::Lao);
        assert_eq!(res.lines[4].tokens[0].script, TokenScript::Khmer);
        assert_eq!(res.lines[5].tokens[0].script, TokenScript::Myanmar);
        // Zero artificial spaces injected in Lao/Khmer/Myanmar display tokens
        for line in &res.lines[3..=5] {
            assert!(!line.tokens.iter().any(|t| t.display.contains(' ')));
        }

        // Vocalized Arabic (with harakat) should NOT inject extra internal `<star>` transitions.
        let voc = rom.tokenize_lyrics("مَرْحَبًا", Some("ar")).unwrap();
        assert_bidirectional_and_ctc_invariants(&voc);
        assert!(!voc.lines[0].tokens[0].ctc_symbols.contains(&CtcSymbol::Star));

        // Unspaced mixed script (`1999年`, `愛してるbaby`) + repeat marker propagation
        let mixed = rom
            .tokenize_lyrics("1999年 愛してるbaby (2x)", None)
            .unwrap();
        assert_bidirectional_and_ctc_invariants(&mixed);
        assert!(mixed.has_unexpanded_repeats);
        assert_eq!(mixed.lines[0].tokens[0].display, "1999");
        assert_eq!(mixed.lines[0].tokens[0].ctc_text, "<star>");
        assert!(mixed.lines[0].tokens.iter().any(|t| t.ctc_text == "baby"));
    }
}
