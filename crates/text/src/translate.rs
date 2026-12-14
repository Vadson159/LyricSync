//! Real-time line-by-line song lyrics translation via Groq / OpenAI-compatible Chat Completions.
//!
//! Design invariants:
//! - Strict 1-to-1 line alignment (`translations.len() == lines.len()`) so karaoke timestamps
//!   never desynchronize.
//! - Smart language pre-check (`is_already_target_language`) skips redundant API calls when the
//!   song is already predominantly in the target language (`status: "same_language"`).
//! - Automatic model fallback chain (`openai/gpt-oss-120b` -> `qwen/qwen3.8-27b` ->
//!   `openai/gpt-oss-20b`) on HTTP `404` or `429`, immediate fail on `401`, and bounded 12s timeout.

use std::time::Duration;

use reqwest::{Client, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default translation target language code.
pub const DEFAULT_TRANSLATE_TARGET_LANG: &str = "ru";

/// Default OpenAI-compatible API base URL (Groq).
pub const DEFAULT_GROQ_API_BASE: &str = "https://api.groq.com/openai/v1";

/// Default primary translation model on Groq.
pub const DEFAULT_GROQ_MODEL: &str = "openai/gpt-oss-120b";

/// Ordered fallback chain attempted when a model returns `404` or `429`.
pub const FALLBACK_GROQ_MODELS: &[&str] = &[
    "openai/gpt-oss-120b",
    "qwen/qwen3.8-27b",
    "openai/gpt-oss-20b",
];

/// Default per-request HTTP timeout for translation API calls.
pub const DEFAULT_TRANSLATE_TIMEOUT: Duration = Duration::from_secs(12);

/// Configuration for [`GroqTranslator`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslateConfig {
    /// OpenAI-compatible API base URL (e.g. `https://api.groq.com/openai/v1`).
    pub api_base: String,
    /// Bearer API key supplied by the user (BYOK, stored only in local SQLite `settings`).
    pub api_key: String,
    /// Primary model identifier (default: `openai/gpt-oss-120b`).
    pub primary_model: String,
    /// Optional explicit fallback models; when empty, defaults to [`FALLBACK_GROQ_MODELS`].
    pub fallback_models: Vec<String>,
    /// Per-request network timeout (default: 12 seconds).
    pub timeout: Duration,
}

impl Default for TranslateConfig {
    fn default() -> Self {
        Self {
            api_base: DEFAULT_GROQ_API_BASE.to_owned(),
            api_key: String::new(),
            primary_model: DEFAULT_GROQ_MODEL.to_owned(),
            fallback_models: FALLBACK_GROQ_MODELS
                .iter()
                .map(|m| (*m).to_owned())
                .collect(),
            timeout: DEFAULT_TRANSLATE_TIMEOUT,
        }
    }
}

impl TranslateConfig {
    /// Builds the ordered, deduplicated list of models to try for this request.
    #[must_use]
    pub fn resolved_model_chain(&self) -> Vec<String> {
        let mut chain = Vec::new();
        let primary = self.primary_model.trim();
        if !primary.is_empty() {
            chain.push(primary.to_owned());
        } else {
            chain.push(DEFAULT_GROQ_MODEL.to_owned());
        }

        if self.fallback_models.is_empty() {
            for &m in FALLBACK_GROQ_MODELS {
                if !chain.iter().any(|existing| existing == m) {
                    chain.push(m.to_owned());
                }
            }
        } else {
            for m in &self.fallback_models {
                let trimmed = m.trim();
                if !trimmed.is_empty() && !chain.iter().any(|existing| existing == trimmed) {
                    chain.push(trimmed.to_owned());
                }
            }
        }

        chain
    }

    /// Returns the full `/chat/completions` URL derived from `api_base`.
    #[must_use]
    pub fn chat_completions_url(&self) -> String {
        let base = self.api_base.trim().trim_end_matches('/');
        let effective = if base.is_empty() {
            DEFAULT_GROQ_API_BASE
        } else {
            base
        };
        if effective.ends_with("/chat/completions") {
            effective.to_owned()
        } else {
            format!("{effective}/chat/completions")
        }
    }
}

/// Outcome returned by [`GroqTranslator::translate_lines`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranslateOutcome {
    /// Translation succeeded with an exact 1-to-1 line array (`translations.len() == lines.len()`).
    Ok {
        translations: Vec<String>,
        model_used: String,
    },
    /// Lyrics are already predominantly in `target_lang` (or contain no translatable text).
    SameLanguage,
    /// No API key has been configured yet (BYOK).
    NoApiKey,
    /// API returned HTTP 429 across all tried models.
    RateLimited { message: String },
    /// Authentication, network, timeout, or parsing error.
    Error { message: String },
}

/// Async OpenAI-compatible line-by-line lyric translator.
#[derive(Debug, Clone)]
pub struct GroqTranslator {
    client: Client,
    config: TranslateConfig,
}

impl GroqTranslator {
    /// Creates a new translator configured with `config`.
    pub fn new(config: TranslateConfig) -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .timeout(config.timeout)
            .connect_timeout(Duration::from_secs(6).min(config.timeout))
            .build()?;
        Ok(Self { client, config })
    }

    /// Translates `lines` into `target_lang`, enforcing strict 1-to-1 line alignment and model
    /// fallback on HTTP `404` / `429`.
    pub async fn translate_lines(&self, lines: &[String], target_lang: &str) -> TranslateOutcome {
        let normalized_lang = normalize_target_lang(target_lang);

        if lines.is_empty() {
            return TranslateOutcome::SameLanguage;
        }

        if is_already_target_language(lines, &normalized_lang) {
            return TranslateOutcome::SameLanguage;
        }

        let api_key = self.config.api_key.trim();
        if api_key.is_empty() {
            return TranslateOutcome::NoApiKey;
        }

        let models = self.config.resolved_model_chain();
        let url = self.config.chat_completions_url();
        let system_prompt = build_system_prompt(&normalized_lang, lines.len());
        let user_prompt = build_user_payload_json(lines);

        let mut saw_rate_limit = false;
        let mut last_error: Option<String> = None;

        for model in &models {
            match self
                .request_model_once(&url, api_key, model, &system_prompt, &user_prompt, None)
                .await
            {
                ModelCallResult::Parsed(raw_translations) => {
                    match validate_exact_line_count(lines, raw_translations.clone()) {
                        Ok(aligned) => {
                            return TranslateOutcome::Ok {
                                translations: aligned,
                                model_used: model.clone(),
                            };
                        }
                        Err((expected, got)) => {
                            // Retry once on the same model with an explicit length correction.
                            let correction = format!(
                                "Your previous JSON had {got} items in \"translations\", but there are exactly {expected} input lines. Return ONLY valid JSON {{\"translations\": [...]}} with EXACTLY {expected} strings in the exact same order."
                            );
                            match self
                                .request_model_once(
                                    &url,
                                    api_key,
                                    model,
                                    &system_prompt,
                                    &user_prompt,
                                    Some(&correction),
                                )
                                .await
                            {
                                ModelCallResult::Parsed(retry_raw) => {
                                    if let Ok(aligned) =
                                        validate_exact_line_count(lines, retry_raw.clone())
                                    {
                                        return TranslateOutcome::Ok {
                                            translations: aligned,
                                            model_used: model.clone(),
                                        };
                                    }
                                    if !retry_raw.is_empty() {
                                        return TranslateOutcome::Ok {
                                            translations: align_translations_safely(
                                                lines, retry_raw,
                                            ),
                                            model_used: model.clone(),
                                        };
                                    }
                                    if !raw_translations.is_empty() {
                                        return TranslateOutcome::Ok {
                                            translations: align_translations_safely(
                                                lines,
                                                raw_translations,
                                            ),
                                            model_used: model.clone(),
                                        };
                                    }
                                    last_error = Some(format!(
                                        "Model {model} returned empty translations array"
                                    ));
                                }
                                ModelCallResult::Unauthorized(msg) => {
                                    return TranslateOutcome::Error { message: msg };
                                }
                                ModelCallResult::RateLimited(msg) => {
                                    saw_rate_limit = true;
                                    last_error = Some(msg);
                                }
                                ModelCallResult::ModelNotFound(msg) => {
                                    last_error = Some(msg);
                                }
                                ModelCallResult::TimeoutOrNetwork(msg) => {
                                    // Preserve partial attempt if non-empty rather than discarding work.
                                    if !raw_translations.is_empty() {
                                        return TranslateOutcome::Ok {
                                            translations: align_translations_safely(
                                                lines,
                                                raw_translations,
                                            ),
                                            model_used: model.clone(),
                                        };
                                    }
                                    return TranslateOutcome::Error { message: msg };
                                }
                                ModelCallResult::OtherError(msg) => {
                                    if !raw_translations.is_empty() {
                                        return TranslateOutcome::Ok {
                                            translations: align_translations_safely(
                                                lines,
                                                raw_translations,
                                            ),
                                            model_used: model.clone(),
                                        };
                                    }
                                    last_error = Some(msg);
                                }
                            }
                        }
                    }
                }
                ModelCallResult::Unauthorized(msg) => {
                    return TranslateOutcome::Error { message: msg };
                }
                ModelCallResult::RateLimited(msg) => {
                    saw_rate_limit = true;
                    last_error = Some(msg);
                }
                ModelCallResult::ModelNotFound(msg) => {
                    last_error = Some(msg);
                }
                ModelCallResult::TimeoutOrNetwork(msg) => {
                    return TranslateOutcome::Error { message: msg };
                }
                ModelCallResult::OtherError(msg) => {
                    last_error = Some(msg);
                }
            }
        }

        if saw_rate_limit {
            TranslateOutcome::RateLimited {
                message: last_error
                    .unwrap_or_else(|| "Translation API rate-limited (HTTP 429)".to_owned()),
            }
        } else {
            TranslateOutcome::Error {
                message: last_error
                    .unwrap_or_else(|| "Translation failed across all configured models".to_owned()),
            }
        }
    }

    async fn request_model_once(
        &self,
        url: &str,
        api_key: &str,
        model: &str,
        system_prompt: &str,
        user_prompt: &str,
        correction_hint: Option<&str>,
    ) -> ModelCallResult {
        let mut messages = vec![
            ChatMessage {
                role: "system",
                content: system_prompt.to_owned(),
            },
            ChatMessage {
                role: "user",
                content: user_prompt.to_owned(),
            },
        ];
        if let Some(hint) = correction_hint {
            messages.push(ChatMessage {
                role: "user",
                content: hint.to_owned(),
            });
        }

        let payload = ChatCompletionRequest {
            model,
            messages,
            temperature: 0.2,
            response_format: ResponseFormat {
                kind: "json_object",
            },
        };

        let resp = match self
            .client
            .post(url)
            .bearer_auth(api_key)
            .json(&payload)
            .send()
            .await
        {
            Ok(r) => r,
            Err(err) => {
                if err.is_timeout() {
                    return ModelCallResult::TimeoutOrNetwork(format!(
                        "Translation request timed out after {}s",
                        self.config.timeout.as_secs()
                    ));
                }
                return ModelCallResult::TimeoutOrNetwork(format!(
                    "Translation network error: {err}"
                ));
            }
        };

        let status = resp.status();
        let body_text = match resp.text().await {
            Ok(t) => t,
            Err(err) => {
                return ModelCallResult::TimeoutOrNetwork(format!(
                    "Failed reading translation response body: {err}"
                ));
            }
        };

        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return ModelCallResult::Unauthorized(format!(
                "Invalid API key (HTTP {})",
                status.as_u16()
            ));
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            return ModelCallResult::RateLimited(format!(
                "Rate limited on model {model} (HTTP 429)"
            ));
        }
        if status == StatusCode::NOT_FOUND {
            return ModelCallResult::ModelNotFound(format!(
                "Model {model} not available (HTTP 404)"
            ));
        }
        if !status.is_success() {
            let detail = extract_api_error_message(&body_text)
                .unwrap_or_else(|| format!("HTTP {}", status.as_u16()));
            return ModelCallResult::OtherError(format!(
                "Translation API error on {model}: {detail}"
            ));
        }

        let completion: ChatCompletionResponse = match serde_json::from_str(&body_text) {
            Ok(c) => c,
            Err(err) => {
                return ModelCallResult::OtherError(format!(
                    "Invalid Chat Completions JSON response: {err}"
                ));
            }
        };

        let Some(content) = completion
            .choices
            .into_iter()
            .next()
            .and_then(|c| c.message.content)
        else {
            return ModelCallResult::OtherError(
                "Translation API returned empty completion content".to_owned(),
            );
        };

        match parse_translations_json(&content) {
            Ok(parsed) => ModelCallResult::Parsed(parsed),
            Err(err) => ModelCallResult::OtherError(format!(
                "Failed to parse JSON translations from {model}: {err}"
            )),
        }
    }
}

enum ModelCallResult {
    Parsed(Vec<String>),
    Unauthorized(String),
    RateLimited(String),
    ModelNotFound(String),
    TimeoutOrNetwork(String),
    OtherError(String),
}

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: Vec<ChatMessage>,
    temperature: f32,
    response_format: ResponseFormat,
}

#[derive(Serialize)]
struct ChatMessage {
    role: &'static str,
    content: String,
}

#[derive(Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Deserialize)]
struct ChatCompletionResponse {
    #[serde(default)]
    choices: Vec<ChatChoice>,
}

#[derive(Deserialize)]
struct ChatChoice {
    message: ChatChoiceMessage,
}

#[derive(Deserialize)]
struct ChatChoiceMessage {
    #[serde(default)]
    content: Option<String>,
}

fn extract_api_error_message(body: &str) -> Option<String> {
    let val: Value = serde_json::from_str(body).ok()?;
    val.get("error")
        .and_then(|e| e.get("message").or(Some(e)))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(180).collect())
}

// ============================================================================
// Language Normalization & Smart Same-Language Skip Detection
// ============================================================================

/// Normalizes a target language code (trimmed lowercase, defaulting to `"ru"` when empty).
#[must_use]
pub fn normalize_target_lang(raw: &str) -> String {
    let cleaned = raw.trim().to_ascii_lowercase().replace('_', "-");
    if cleaned.is_empty() {
        DEFAULT_TRANSLATE_TARGET_LANG.to_owned()
    } else {
        cleaned
    }
}

/// Extracts the primary language subtag (e.g. `"ru-RU"` -> `"ru"`, `"zh-hans"` -> `"zh"`).
#[must_use]
pub fn primary_lang_subtag(lang: &str) -> &str {
    lang.split(['-', '_']).next().unwrap_or(lang)
}

/// Human-readable display name for common ISO-639 language codes.
#[must_use]
pub fn target_lang_display_name(lang: &str) -> &str {
    match primary_lang_subtag(lang) {
        "ru" => "Russian",
        "en" => "English",
        "pl" => "Polish",
        "es" => "Spanish",
        "uk" => "Ukrainian",
        "de" => "German",
        "fr" => "French",
        "ja" => "Japanese",
        "ko" => "Korean",
        "zh" => "Chinese",
        "pt" => "Portuguese",
        "it" => "Italian",
        "tr" => "Turkish",
        "ar" => "Arabic",
        "he" => "Hebrew",
        "el" => "Greek",
        "th" => "Thai",
        "hi" => "Hindi",
        "vi" => "Vietnamese",
        "nl" => "Dutch",
        "sv" => "Swedish",
        other => other,
    }
}

/// Returns `true` when a lyric line is empty or purely musical symbols/punctuation (no letters or
/// digits to translate).
#[must_use]
pub fn is_non_translatable_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    !trimmed.chars().any(char::is_alphanumeric)
}

/// Fast local heuristic determining whether `lines` are already predominantly written in
/// `target_lang` (e.g. Russian Cyrillic lyrics when `target_lang == "ru"`), so we skip calling
/// Groq and return `status: "same_language"` to preserve API quota.
#[must_use]
pub fn is_already_target_language(lines: &[String], target_lang: &str) -> bool {
    let norm = normalize_target_lang(target_lang);
    let primary = primary_lang_subtag(&norm);

    let mut alpha_total: usize = 0;
    let mut latin_count: usize = 0;
    let mut cyrillic_count: usize = 0;
    let mut uk_specific_cyrillic: usize = 0;
    let mut ru_specific_cyrillic: usize = 0;
    let mut kana_count: usize = 0;
    let mut han_count: usize = 0;
    let mut hangul_count: usize = 0;
    let mut arabic_count: usize = 0;
    let mut hebrew_count: usize = 0;
    let mut greek_count: usize = 0;
    let mut thai_count: usize = 0;

    for line in lines {
        for ch in line.chars() {
            if !ch.is_alphabetic() {
                continue;
            }
            alpha_total += 1;
            let code = ch as u32;
            if is_cyrillic_char(ch) {
                cyrillic_count += 1;
                if matches!(ch, 'і' | 'І' | 'ї' | 'Ї' | 'є' | 'Є' | 'ґ' | 'Ґ') {
                    uk_specific_cyrillic += 1;
                } else if matches!(ch, 'ы' | 'Ы' | 'ъ' | 'Ъ' | 'ё' | 'Ё' | 'э' | 'Э') {
                    ru_specific_cyrillic += 1;
                }
            } else if is_kana_char(code) {
                kana_count += 1;
            } else if is_han_char(code) {
                han_count += 1;
            } else if is_hangul_char(code) {
                hangul_count += 1;
            } else if (0x0600..=0x06FF).contains(&code) || (0x0750..=0x077F).contains(&code) {
                arabic_count += 1;
            } else if (0x0590..=0x05FF).contains(&code) {
                hebrew_count += 1;
            } else if (0x0370..=0x03FF).contains(&code) || (0x1F00..=0x1FFF).contains(&code) {
                greek_count += 1;
            } else if (0x0E00..=0x0E7F).contains(&code) {
                thai_count += 1;
            } else if is_latin_char(ch) {
                latin_count += 1;
            }
        }
    }

    // Nothing alphabetic at all (empty or purely instrumental symbols like `♪`) -> skip API call.
    if alpha_total == 0 {
        return true;
    }

    let ratio = |n: usize| n as f64 / alpha_total as f64;

    match primary {
        "ru" => {
            if ratio(cyrillic_count) < 0.65 {
                return false;
            }
            let uk_ratio = uk_specific_cyrillic as f64 / cyrillic_count.max(1) as f64;
            uk_ratio < 0.03
        }
        "uk" => {
            if ratio(cyrillic_count) < 0.65 {
                return false;
            }
            let uk_ratio = uk_specific_cyrillic as f64 / cyrillic_count.max(1) as f64;
            let ru_ratio = ru_specific_cyrillic as f64 / cyrillic_count.max(1) as f64;
            uk_ratio >= 0.02 && ru_ratio < 0.03
        }
        "ja" => ratio(kana_count + han_count) >= 0.60 && ratio(kana_count) >= 0.10,
        "ko" => ratio(hangul_count) >= 0.55,
        "zh" => ratio(han_count) >= 0.60 && ratio(kana_count) < 0.05,
        "ar" => ratio(arabic_count) >= 0.65,
        "he" => ratio(hebrew_count) >= 0.65,
        "el" => ratio(greek_count) >= 0.65,
        "th" => ratio(thai_count) >= 0.65,
        "en" | "pl" | "es" | "de" | "fr" => {
            if ratio(latin_count) < 0.75 {
                return false;
            }
            detect_latin_language_match(lines, primary)
        }
        _ => false,
    }
}

fn detect_latin_language_match(lines: &[String], target: &str) -> bool {
    const EN_STOP: &[&str] = &[
        "the", "and", "you", "that", "with", "for", "this", "have", "from", "they", "what", "when",
        "your", "my", "we", "are", "was", "not", "but", "don't", "i'm", "it's", "can't", "just",
        "like", "know", "all", "out", "will", "there", "been", "into", "never", "gonna", "wanna",
        "yeah", "love", "heart", "night", "away", "feel", "down", "here", "she", "his", "her",
    ];
    const PL_STOP: &[&str] = &[
        "nie", "się", "jest", "jak", "tak", "ale", "czy", "już", "tylko", "mnie", "ciebie",
        "wszystko", "będzie", "może", "gdzie", "kiedy", "wiem", "mam", "teraz", "tutaj", "przez",
        "dla", "jesteś", "chcę", "mój", "twój", "nas", "więc", "bez", "nad", "pod", "gdy",
    ];
    const ES_STOP: &[&str] = &[
        "que", "los", "las", "una", "por", "para", "con", "como", "pero", "más", "todo", "esta",
        "estoy", "eres", "tengo", "quiero", "cuando", "donde", "nada", "nunca", "siempre",
        "corazón", "amor", "vida", "sin", "del", "nos", "mis", "tus", "aquí", "porque", "aunque",
    ];
    const DE_STOP: &[&str] = &[
        "und", "ich", "nicht", "ein", "eine", "das", "der", "die", "ist", "sind", "mit", "für",
        "auf", "dich", "mich", "wir", "ihr", "aber", "wenn", "noch", "nur", "wie", "mein", "dein",
        "kann", "wird", "hast", "bist", "auch", "schon", "alles", "immer", "nacht", "herz",
    ];
    const FR_STOP: &[&str] = &[
        "les", "des", "une", "que", "qui", "dans", "pour", "pas", "plus", "avec", "tout", "mais",
        "suis", "est", "sont", "nous", "vous", "elle", "moi", "toi", "mon", "ton", "mes", "tes",
        "jamais", "toujours", "cœur", "sans", "comme", "c'est", "j'ai", "je", "tu", "sur", "nuit",
    ];

    let mut words: Vec<String> = Vec::new();
    let mut total_letters: usize = 0;
    let mut non_ascii_latin: usize = 0;
    let mut pl_diacritics: usize = 0;
    let mut es_diacritics: usize = 0;
    let mut de_diacritics: usize = 0;
    let mut fr_diacritics: usize = 0;

    for line in lines {
        for ch in line.chars() {
            if is_latin_char(ch) {
                total_letters += 1;
                if !ch.is_ascii() {
                    non_ascii_latin += 1;
                }
                let lower = ch.to_lowercase().next().unwrap_or(ch);
                if matches!(lower, 'ą' | 'ć' | 'ę' | 'ł' | 'ń' | 'ś' | 'ź' | 'ż') {
                    pl_diacritics += 1;
                }
                if matches!(lower, 'ñ' | 'á' | 'í' | 'ó' | 'ú') {
                    es_diacritics += 1;
                }
                if matches!(lower, 'ä' | 'ö' | 'ü' | 'ß') {
                    de_diacritics += 1;
                }
                if matches!(lower, 'é' | 'è' | 'ê' | 'à' | 'ç' | 'ù' | 'ô' | 'î' | 'œ') {
                    fr_diacritics += 1;
                }
            } else if matches!(ch, '¿' | '¡') {
                es_diacritics += 2;
            }
        }

        for token in line.split(|c: char| !c.is_alphabetic() && c != '\'' && c != '\u{2019}') {
            let clean = token
                .replace('\u{2019}', "'")
                .trim_matches('\'')
                .to_lowercase();
            if clean.chars().count() >= 2 {
                words.push(clean);
            }
        }
    }

    // Require enough words to avoid false skips on short hook-only or proper-noun lines.
    if words.len() < 6 || total_letters < 20 {
        return false;
    }

    let word_count = words.len() as f64;
    let letter_count = total_letters as f64;
    let count_hits = |dict: &[&str]| -> f64 {
        words.iter().filter(|w| dict.contains(&w.as_str())).count() as f64 / word_count
    };

    let non_ascii_ratio = non_ascii_latin as f64 / letter_count;
    let en_score = count_hits(EN_STOP) - (non_ascii_ratio * 2.5);
    let pl_score = count_hits(PL_STOP) + (pl_diacritics as f64 / letter_count) * 3.0;
    let es_score = count_hits(ES_STOP) + (es_diacritics as f64 / letter_count) * 2.0;
    let de_score = count_hits(DE_STOP) + (de_diacritics as f64 / letter_count) * 2.5;
    let fr_score = count_hits(FR_STOP) + (fr_diacritics as f64 / letter_count) * 1.8;

    let scores = [
        ("en", en_score),
        ("pl", pl_score),
        ("es", es_score),
        ("de", de_score),
        ("fr", fr_score),
    ];

    let target_score = scores
        .iter()
        .find(|(code, _)| *code == target)
        .map(|(_, s)| *s)
        .unwrap_or(0.0);
    let best_other = scores
        .iter()
        .filter(|(code, _)| *code != target)
        .map(|(_, s)| *s)
        .fold(0.0f64, f64::max);

    let min_threshold = if target == "en" { 0.18 } else { 0.14 };
    target_score >= min_threshold && target_score >= best_other * 1.65
}

fn is_cyrillic_char(ch: char) -> bool {
    let c = ch as u32;
    (0x0400..=0x04FF).contains(&c) || (0x0500..=0x052F).contains(&c)
}

fn is_kana_char(code: u32) -> bool {
    (0x3040..=0x309F).contains(&code)
        || (0x30A0..=0x30FF).contains(&code)
        || (0x31F0..=0x31FF).contains(&code)
}

fn is_han_char(code: u32) -> bool {
    (0x4E00..=0x9FFF).contains(&code) || (0x3400..=0x4DBF).contains(&code)
}

fn is_hangul_char(code: u32) -> bool {
    (0xAC00..=0xD7AF).contains(&code)
        || (0x1100..=0x11FF).contains(&code)
        || (0x3130..=0x318F).contains(&code)
}

fn is_latin_char(ch: char) -> bool {
    let c = ch as u32;
    (0x0041..=0x005A).contains(&c)
        || (0x0061..=0x007A).contains(&c)
        || (0x00C0..=0x024F).contains(&c)
        || (0x1E00..=0x1EFF).contains(&c)
}

// ============================================================================
// Prompt Construction, JSON Parsing & Strict 1-to-1 Alignment
// ============================================================================

fn build_system_prompt(target_lang: &str, line_count: usize) -> String {
    let lang_name = target_lang_display_name(target_lang);
    format!(
        "You are a skilled song lyric translator. Translate each numbered lyric line naturally into {lang_name} ({target_lang}), preserving emotion, tone, rhythm, and slang.\n\
         Rules:\n\
         - Input is JSON {{\"lines\": [\"[1] ...\", \"[2] ...\", ...]}} containing exactly {line_count} items.\n\
         - Output ONLY valid JSON {{\"translations\": [\"...\", ...]}} with the EXACT same length ({line_count}) in the exact same order.\n\
         - Never include the [1], [2] numbering prefix in your translated strings.\n\
         - Never merge, split, skip, or reorder lines.\n\
         - Keep empty or instrumental lines (e.g. \"\" or \"♪\") as \"\".\n\
         - Do not add explanations, markdown, or extra keys."
    )
}

fn build_user_payload_json(lines: &[String]) -> String {
    let numbered: Vec<String> = lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            if is_non_translatable_line(line) {
                format!("[{}]", i + 1)
            } else {
                format!("[{}] {}", i + 1, line.trim())
            }
        })
        .collect();

    serde_json::json!({ "lines": numbered }).to_string()
}

/// Parses model JSON output into a `Vec<String>`, handling optional `<think>...</think>` blocks,
/// markdown code fences, and `{ "translations": [...] }` (or fallback `{ "lines": [...] }` /
/// bare `[...]`).
pub fn parse_translations_json(raw: &str) -> Result<Vec<String>, String> {
    let cleaned = strip_think_and_fences(raw);

    if let Ok(parsed) = parse_json_value_to_vec(&cleaned) {
        return Ok(parsed);
    }

    // Fallback: extract the outermost `{ ... }` JSON object if surrounded by extra prose.
    if let (Some(start), Some(end)) = (cleaned.find('{'), cleaned.rfind('}'))
        && start < end
        && let Ok(parsed) = parse_json_value_to_vec(&cleaned[start..=end])
    {
        return Ok(parsed);
    }

    // Fallback: extract outermost `[ ... ]` JSON array.
    if let (Some(start), Some(end)) = (cleaned.find('['), cleaned.rfind(']'))
        && start < end
        && let Ok(parsed) = parse_json_value_to_vec(&cleaned[start..=end])
    {
        return Ok(parsed);
    }

    Err("response did not contain a valid JSON {\"translations\": [...]} payload".to_owned())
}

fn strip_think_and_fences(raw: &str) -> String {
    let mut s = raw.trim().to_owned();
    while let (Some(start), Some(end)) = (s.find("<think>"), s.find("</think>")) {
        if end >= start {
            s.replace_range(start..(end + "</think>".len()), "");
        } else {
            break;
        }
    }
    let trimmed = s.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let after_lang = rest.find('\n').map(|idx| &rest[idx + 1..]).unwrap_or(rest);
        if let Some(closing) = after_lang.rfind("```") {
            return after_lang[..closing].trim().to_owned();
        }
        return after_lang.trim().to_owned();
    }
    trimmed.to_owned()
}

fn parse_json_value_to_vec(text: &str) -> Result<Vec<String>, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let arr = match &value {
        Value::Object(map) => map
            .get("translations")
            .or_else(|| map.get("lines"))
            .and_then(Value::as_array)
            .ok_or_else(|| "missing `translations` array".to_owned())?,
        Value::Array(items) => items,
        _ => return Err("unexpected JSON root type".to_owned()),
    };

    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        match item {
            Value::String(s) => out.push(s.clone()),
            Value::Null => out.push(String::new()),
            Value::Number(n) => out.push(n.to_string()),
            Value::Bool(b) => out.push(b.to_string()),
            _ => return Err("non-scalar element inside `translations` array".to_owned()),
        }
    }
    Ok(out)
}

/// Removes an accidental echoed `[12] ` prefix if the original line did not begin with `[`.
#[must_use]
pub fn strip_line_number_prefix(original: &str, translated: &str) -> String {
    let t = translated.trim();
    if original.trim_start().starts_with('[') {
        return t.to_owned();
    }
    if let Some(after_open) = t.strip_prefix('[')
        && let Some(close_idx) = after_open.find(']')
    {
        let inside = &after_open[..close_idx];
        if !inside.is_empty() && inside.bytes().all(|b| b.is_ascii_digit()) {
            return after_open[close_idx + 1..].trim_start().to_owned();
        }
    }
    t.to_owned()
}

/// Validates strict 1-to-1 line count (`raw.len() == input_lines.len()`), cleans echoed numbering
/// prefixes, and forces empty/instrumental input lines to `""`.
///
/// Returns `Err((expected_len, actual_len))` on any length mismatch.
pub fn validate_exact_line_count(
    input_lines: &[String],
    raw_translations: Vec<String>,
) -> Result<Vec<String>, (usize, usize)> {
    if raw_translations.len() != input_lines.len() {
        return Err((input_lines.len(), raw_translations.len()));
    }
    Ok(input_lines
        .iter()
        .zip(raw_translations)
        .map(|(orig, tr)| {
            if is_non_translatable_line(orig) {
                String::new()
            } else {
                strip_line_number_prefix(orig, &tr)
            }
        })
        .collect())
}

/// Index-safe fallback alignment guaranteeing `out.len() == input_lines.len()` even if an LLM
/// returned slightly too many or too few lines after retry, preventing karaoke desync.
#[must_use]
pub fn align_translations_safely(
    input_lines: &[String],
    raw_translations: Vec<String>,
) -> Vec<String> {
    let mut out = Vec::with_capacity(input_lines.len());
    for (idx, orig) in input_lines.iter().enumerate() {
        if is_non_translatable_line(orig) {
            out.push(String::new());
        } else if let Some(tr) = raw_translations.get(idx) {
            out.push(strip_line_number_prefix(orig, tr));
        } else {
            out.push(String::new());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn to_strings(slice: &[&str]) -> Vec<String> {
        slice.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn same_language_skip_detects_matching_languages_and_allows_cross_language() {
        let russian = to_strings(&[
            "Мы выходим из дома в ночную тишину",
            "Город спит под холодным дождём",
            "И огни отражаются в лужах на пути",
        ]);
        assert!(is_already_target_language(&russian, "ru"));
        assert!(is_already_target_language(&russian, "RU-RU"));
        assert!(!is_already_target_language(&russian, "en"));
        assert!(!is_already_target_language(&russian, "uk"));

        let ukrainian = to_strings(&[
            "Я йду по вулиці і бачу твої очі",
            "Світять зорі в нічному небі, де ти є",
            "І серце б'ється швидше від твоєї любові",
        ]);
        assert!(is_already_target_language(&ukrainian, "uk"));
        assert!(!is_already_target_language(&ukrainian, "ru"));

        let english = to_strings(&[
            "We're no strangers to love, you know the rules and so do I",
            "I just wanna tell you how I'm feeling, gotta make you understand",
            "Never gonna give you up, never gonna let you down",
        ]);
        assert!(is_already_target_language(&english, "en"));
        assert!(!is_already_target_language(&english, "ru"));
        assert!(!is_already_target_language(&english, "es"));
        assert!(!is_already_target_language(&english, "pl"));

        let spanish = to_strings(&[
            "Quiero caminar contigo por la noche sin mirar atrás",
            "Porque tu corazón es todo lo que tengo en esta vida",
            "Siempre estarás conmigo aunque el mundo no nos entienda",
        ]);
        assert!(is_already_target_language(&spanish, "es"));
        assert!(!is_already_target_language(&spanish, "en"));
        assert!(!is_already_target_language(&spanish, "ru"));

        let japanese = to_strings(&[
            "夜空を見上げて君の名前を呼んだ",
            "この想いが届くように歌い続ける",
        ]);
        assert!(is_already_target_language(&japanese, "ja"));
        assert!(!is_already_target_language(&japanese, "zh"));
        assert!(!is_already_target_language(&japanese, "ru"));

        let chinese = to_strings(&[
            "夜空中最亮的星能否听清",
            "那仰望的人心底的孤独和叹息",
        ]);
        assert!(is_already_target_language(&chinese, "zh"));
        assert!(!is_already_target_language(&chinese, "ja"));

        let korean = to_strings(&[
            "오늘 밤에도 별이 바람에 스치운다",
            "너의 이름을 부르며 걸어가고 있어",
        ]);
        assert!(is_already_target_language(&korean, "ko"));
        assert!(!is_already_target_language(&korean, "ru"));

        // Bilingual mixed song (~50% RU, ~50% EN) should NOT skip when target is "ru".
        let bilingual = to_strings(&[
            "I'm walking through the city lights tonight",
            "Ночь укроет наши тайны до утра",
            "Hold me closer until the morning comes",
            "Мы летим сквозь холодный ветер",
        ]);
        assert!(!is_already_target_language(&bilingual, "ru"));
        assert!(!is_already_target_language(&bilingual, "en"));

        // Instrumental / empty only -> skip cleanly.
        let instrumental = to_strings(&["", "♪", "   ", "♫"]);
        assert!(is_already_target_language(&instrumental, "ru"));
    }

    #[test]
    fn line_count_validation_prefix_stripping_and_safe_fallback_alignment() {
        let input = to_strings(&["Hello world", "♪", "[Chorus] Stay here", ""]);

        // Exact match strips accidental `[1]` prefix, preserves `[Chorus]` when original had `[`,
        // and forces empty/instrumental lines to "".
        let exact = validate_exact_line_count(
            &input,
            to_strings(&[
                "[1] Привет, мир",
                "[2] Музыка",
                "[Припев] Останься здесь",
                "unused",
            ]),
        )
        .unwrap();
        assert_eq!(
            exact,
            to_strings(&["Привет, мир", "", "[Припев] Останься здесь", ""])
        );

        // Length mismatch reports (expected, got).
        assert_eq!(
            validate_exact_line_count(&input, to_strings(&["Один", "Два"])),
            Err((4, 2))
        );

        // Safe alignment pads missing entries with "" and truncates extras so length ALWAYS matches.
        let padded = align_translations_safely(&input, to_strings(&["[1] Привет"]));
        assert_eq!(padded.len(), input.len());
        assert_eq!(padded, to_strings(&["Привет", "", "", ""]));

        let truncated = align_translations_safely(
            &input,
            to_strings(&["Привет", "нота", "Останься", "пусто", "лишняя"]),
        );
        assert_eq!(truncated.len(), input.len());
        assert_eq!(truncated, to_strings(&["Привет", "", "Останься", ""]));

        // JSON parser handles think blocks and markdown fences.
        let fenced = "<think>planning</think>\n```json\n{\"translations\": [\"Привет\", \"Мир\"]}\n```";
        assert_eq!(
            parse_translations_json(fenced).unwrap(),
            to_strings(&["Привет", "Мир"])
        );
    }

    async fn spawn_mock_openai(
        responses: Vec<(u16, String)>,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);

        let handle = tokio::spawn(async move {
            for (status_code, body) in responses {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                hits_clone.fetch_add(1, Ordering::SeqCst);

                let mut buf = vec![0u8; 16 * 1024];
                let _ = sock.read(&mut buf).await;

                let reason = match status_code {
                    200 => "OK",
                    401 => "Unauthorized",
                    404 => "Not Found",
                    429 => "Too Many Requests",
                    _ => "Error",
                };
                let resp = format!(
                    "HTTP/1.1 {status_code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        (format!("http://127.0.0.1:{port}/openai/v1"), hits, handle)
    }

    fn chat_ok_body(translations_json: &str) -> String {
        serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": translations_json
                }
            }]
        })
        .to_string()
    }

    #[tokio::test]
    async fn translator_handles_fallback_404_429_retry_401_and_no_key() {
        let english_lines = to_strings(&["Hello from the dark", "♪", "Never fade away"]);

        // 1. Empty API key -> NoApiKey with zero HTTP requests.
        let no_key_translator = GroqTranslator::new(TranslateConfig {
            api_base: "http://127.0.0.1:1/v1".to_owned(),
            api_key: String::new(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            no_key_translator.translate_lines(&english_lines, "ru").await,
            TranslateOutcome::NoApiKey
        );

        // 2. Same language -> SameLanguage with zero HTTP requests.
        let ru_lines = to_strings(&["Привет из темноты", "Никогда не исчезай"]);
        assert_eq!(
            no_key_translator.translate_lines(&ru_lines, "ru").await,
            TranslateOutcome::SameLanguage
        );

        // 3. Model 1 returns 404 -> Model 2 returns mismatched length -> retry on Model 2 succeeds!
        let (base, hits, server_task) = spawn_mock_openai(vec![
            (404, r#"{"error":{"message":"model not found"}}"#.to_owned()),
            (200, chat_ok_body(r#"{"translations":["Привет из тьмы"]}"#)),
            (
                200,
                chat_ok_body(
                    r#"{"translations":["[1] Привет из тьмы","[2] ♪","[3] Никогда не исчезай"]}"#,
                ),
            ),
        ])
        .await;

        let translator = GroqTranslator::new(TranslateConfig {
            api_base: base,
            api_key: "test-key-not-a-real-secret".to_owned(),
            primary_model: "openai/gpt-oss-120b".to_owned(),
            fallback_models: to_strings(&["qwen/qwen3.8-27b", "openai/gpt-oss-20b"]),
            timeout: Duration::from_secs(5),
        })
        .unwrap();

        let outcome = translator.translate_lines(&english_lines, "ru").await;
        assert_eq!(
            outcome,
            TranslateOutcome::Ok {
                translations: to_strings(&["Привет из тьмы", "", "Никогда не исчезай"]),
                model_used: "qwen/qwen3.8-27b".to_owned(),
            }
        );
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        let _ = server_task.await;

        // 4. All models return 429 -> RateLimited without spamming extra retries.
        let (base429, hits429, task429) = spawn_mock_openai(vec![
            (429, r#"{"error":{"message":"rate limit"}}"#.to_owned()),
            (429, r#"{"error":{"message":"rate limit"}}"#.to_owned()),
        ])
        .await;
        let t429 = GroqTranslator::new(TranslateConfig {
            api_base: base429,
            api_key: "test-key-not-a-real-secret".to_owned(),
            primary_model: "model-a".to_owned(),
            fallback_models: to_strings(&["model-b"]),
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        assert!(matches!(
            t429.translate_lines(&english_lines, "ru").await,
            TranslateOutcome::RateLimited { .. }
        ));
        assert_eq!(hits429.load(Ordering::SeqCst), 2);
        let _ = task429.await;

        // 5. 401 Unauthorized -> fails immediately on model 1 without hitting model 2.
        let (base401, hits401, task401) = spawn_mock_openai(vec![
            (401, r#"{"error":{"message":"invalid api key"}}"#.to_owned()),
        ])
        .await;
        let t401 = GroqTranslator::new(TranslateConfig {
            api_base: base401,
            api_key: "bad-key".to_owned(),
            primary_model: "model-a".to_owned(),
            fallback_models: to_strings(&["model-b"]),
            timeout: Duration::from_secs(5),
        })
        .unwrap();
        assert!(matches!(
            t401.translate_lines(&english_lines, "ru").await,
            TranslateOutcome::Error { .. }
        ));
        assert_eq!(hits401.load(Ordering::SeqCst), 1);
        let _ = task401.await;
    }
}
