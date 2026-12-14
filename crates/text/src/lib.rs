//! Multilingual lyric text cleaning, pre-validation, per-token script detection,
//! CTC romanization (`mms-300m-1130`), pure-Rust TTML/LRC/ELRC/YRC parsers, and
//! concurrent multi-provider lyrics resolution cascade.

pub mod clean;
pub mod fetcher;
pub mod parsers;
pub mod providers;
pub mod romanize;
pub mod translate;

pub use clean::{
    CleanedLyrics, NumberAlignment, STAR_TOKEN, classify_number_for_alignment, clean_lyrics,
    detect_repeat_markers_in_line, has_unexpanded_repeats, is_structural_tag_line,
    normalize_typographic_unicode, single_digit_spoken_word,
};
pub use fetcher::{
    CONFIRMATION_PREVIEW_LINE_COUNT, CandidateRejection, DEFAULT_FETCH_TIMEOUT,
    DEFAULT_NETEASE_BASE_URL, DEFAULT_QQ_BASE_URL, DetailedFetchResult,
    ExtractedDescriptionLyrics, FetchError, FetchProvider, FetchRequest, FetchResult,
    LyricsFetcher, LyricsFetcherConfig, build_preview_lines, check_candidate_guard,
    extract_lyrics_from_bandcamp_html, extract_lyrics_from_track_description,
    is_ambiguous_or_short_title, strip_lrc_to_plain,
};
pub use parsers::{
    LyricsQualityTier, ParsedLyrics, decode_base64_utf8_lenient, finalize_synced_lines,
    parse_any_lyrics_payload, parse_kugou_base64_lrc, parse_lrc_or_elrc,
    parse_lyricsfile_to_parsed, parse_netease_yrc, parse_paxsenix_apple_music, parse_ttml,
    parse_ttml_timestamp,
};
pub use providers::{
    DEFAULT_BETTER_LYRICS_FALLBACK_URL, DEFAULT_BETTER_LYRICS_PRIMARY_URL,
    DEFAULT_DURATION_TOLERANCE_MS, DEFAULT_ITUNES_SEARCH_BASE_URL, DEFAULT_KUGOU_LYRICS_BASE_URL,
    DEFAULT_KUGOU_SEARCH_BASE_URL, DEFAULT_LRC_RED_BASE_URL, DEFAULT_NETEASE_PROVIDER_BASE_URL,
    DEFAULT_PAXSENIX_BASE_URL, DEFAULT_PER_PROVIDER_TIMEOUT, DEFAULT_TOTAL_RESOLVE_TIMEOUT,
    DEFAULT_UNISON_BASE_URL, ITUNES_DURATION_TOLERANCE_MS, MultiProviderConfig,
    MultiProviderResolver, OnlineProvider, ProviderCandidate, ResolvedOnlineLyrics, ResolverError,
    SpotifyLyricsInput, itunes_fallback_countries, parse_spotify_input, score_metadata_match,
    select_best_candidate,
};
pub use romanize::{
    AlignedToken, CtcSymbol, LINDERA_DICT_SCHEMA_VERSION, MissingDictionaryPolicy, RomanizeError,
    Romanizer, RomanizerConfig, TokenScript, TokenizedLine, TokenizedLyrics,
    ZH_DICT_SCHEMA_VERSION, classify_char_script, detect_primary_script, format_ctc_symbols,
    ipadic_dict_id, is_valid_ctc_string, kana_to_romaji, ko_dic_dict_id, romanize_korean_word,
    sanitize_to_ctc_symbols, zh_dict_id,
};
pub use translate::{
    DEFAULT_GROQ_API_BASE, DEFAULT_GROQ_MODEL, DEFAULT_TRANSLATE_TARGET_LANG,
    DEFAULT_TRANSLATE_TIMEOUT, FALLBACK_GROQ_MODELS, GroqTranslator, TranslateConfig,
    TranslateOutcome, align_translations_safely, is_already_target_language,
    is_non_translatable_line, normalize_target_lang, parse_translations_json, primary_lang_subtag,
    strip_line_number_prefix, target_lang_display_name, validate_exact_line_count,
};
