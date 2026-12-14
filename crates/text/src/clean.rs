//! Text cleaning, typographic Unicode normalization, structural tag stripping,
//! unexpanded repeat-marker detection, and alignment number policies.

use lyricsync_core::lrclib::find_unexpanded_repetition_marker;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

/// The CTC wildcard token used by `mms-300m-1130-forced-aligner`.
pub const STAR_TOKEN: &str = "<star>";

/// Result of cleaning and pre-validating raw unsynchronized lyrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanedLyrics {
    /// Cleaned lyrics with structural tags stripped, typographic Unicode normalized,
    /// and clean `\n` line breaks preserved.
    pub text: String,
    /// Individual non-empty cleaned lyric lines.
    pub lines: Vec<String>,
    /// `true` if unexpanded repeat markers (such as `x2`, `×2`, `x4`, `(2x)`, `[x3]`)
    /// were detected in the raw lyrics (consumed by the Confidence Gate and UI warning).
    pub has_unexpanded_repeats: bool,
    /// All detected unexpanded repeat markers in encounter order (deduplicated per line).
    pub unexpanded_repeat_markers: Vec<String>,
    /// Number of standalone structural tag lines removed during cleaning.
    pub stripped_tag_lines: usize,
}

/// Alignment treatment produced by the numbers policy for a single token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NumberAlignment {
    /// Token is not a standalone numeric expression.
    NotNumeric,
    /// Single digit (`0`–`9`) safely mapped to a spoken word in the target language.
    SpokenWord(String),
    /// Multi-digit number, year, percentage, or ambiguous numeric expression mapped to `<star>`.
    WildcardStar,
}

/// Cleans and pre-validates raw unsynchronized lyrics before tokenization and alignment:
///
/// 1. Normalizes line endings (`\r\n` / `\r` -> `\n`) and typographic Unicode (`’` -> `'`,
///    smart quotes, em/en dashes, zero-width spaces, exotic spaces, NFC normalization)
///    BEFORE any downstream `uroman` or morphological analysis runs.
/// 2. Detects unexpanded repeat markers (`x2`, `×2`, `x4`, `(2x)`, `[x3]`, `(repeat x2)`, etc.)
///    across all lines and populates `has_unexpanded_repeats`.
/// 3. Strips structural section tags such as `[Verse 1]`, `[Chorus]`, `(Intro)`, `[Bridge]`
///    (both full-line tags and inline leading tags like `[Chorus] Hello`) while preserving
///    clean line breaks and original numeric/BiDi display characters.
#[must_use]
pub fn clean_lyrics(raw: &str) -> CleanedLyrics {
    let normalized = normalize_typographic_unicode(raw);

    let mut unexpanded_repeat_markers = Vec::new();
    let mut cleaned_lines = Vec::new();
    let mut stripped_tag_lines = 0usize;

    for raw_line in normalized.split('\n') {
        let trimmed = trim_horizontal_whitespace(raw_line);
        if trimmed.is_empty() {
            continue;
        }

        // Detect unexpanded repeat markers BEFORE stripping any structural tags so
        // standalone `[x2]` or `(2x)` lines are always caught.
        let line_markers = detect_repeat_markers_in_line(trimmed);
        for marker in line_markers {
            if !unexpanded_repeat_markers.contains(&marker) {
                unexpanded_repeat_markers.push(marker);
            }
        }

        if is_structural_tag_line(trimmed) {
            stripped_tag_lines += 1;
            continue;
        }

        let without_inline = strip_inline_structural_tags(trimmed);
        let final_line = trim_horizontal_whitespace(&without_inline);
        if final_line.is_empty() {
            stripped_tag_lines += 1;
            continue;
        }

        cleaned_lines.push(final_line.to_owned());
    }

    let text = cleaned_lines.join("\n");
    let has_unexpanded_repeats = !unexpanded_repeat_markers.is_empty();

    CleanedLyrics {
        text,
        lines: cleaned_lines,
        has_unexpanded_repeats,
        unexpanded_repeat_markers,
        stripped_tag_lines,
    }
}

/// Normalizes typographic Unicode characters BEFORE romanization so `uroman` never chokes on
/// characters like U+2019 (`’`), smart quotes, dashes, or zero-width spaces.
///
/// Explicit Unicode BiDi formatting controls (`\u{061C}`, `\u{200E}`, `\u{200F}`,
/// `\u{202A}..=\u{202E}`, `\u{2066}..=\u{2069}`) and Japanese chōonpu (`ー`, U+30FC) are
/// preserved verbatim.
#[must_use]
pub fn normalize_typographic_unicode(input: &str) -> String {
    let nfc: String = input.nfc().collect();
    let chars: Vec<char> = nfc.chars().collect();
    let mut out = String::with_capacity(nfc.len());

    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        match ch {
            // Line endings -> '\n'
            '\r' => {
                if chars.get(i + 1) == Some(&'\n') {
                    i += 1;
                }
                out.push('\n');
            }
            '\u{0085}' | '\u{2028}' | '\u{2029}' => out.push('\n'),

            // Typographic apostrophes / single quotes -> ASCII '\''
            '\u{2018}' // ‘ LEFT SINGLE QUOTATION MARK
            | '\u{2019}' // ’ RIGHT SINGLE QUOTATION MARK
            | '\u{201A}' // ‚ SINGLE LOW-9 QUOTATION MARK
            | '\u{201B}' // ‛ SINGLE HIGH-REVERSED-9 QUOTATION MARK
            | '\u{02BC}' // ʼ MODIFIER LETTER APOSTROPHE
            | '\u{02B9}' // ʹ MODIFIER LETTER PRIME
            | '\u{2032}' // ′ PRIME
            | '\u{FF07}' // ＇ FULLWIDTH APOSTROPHE
            => out.push('\''),

            // Acute accent / backtick used as an apostrophe inside contractions (e.g. `don´t`).
            '\u{00B4}' | '`'
                if i > 0
                    && chars[i - 1].is_alphabetic()
                    && chars.get(i + 1).is_some_and(|c| c.is_alphabetic()) =>
            {
                out.push('\'');
            }

            // Smart / angle / fullwidth double quotes -> ASCII '"'
            '\u{201C}' // “ LEFT DOUBLE QUOTATION MARK
            | '\u{201D}' // ” RIGHT DOUBLE QUOTATION MARK
            | '\u{201E}' // „ DOUBLE LOW-9 QUOTATION MARK
            | '\u{201F}' // ‟ DOUBLE HIGH-REVERSED-9 QUOTATION MARK
            | '\u{00AB}' // « LEFT-POINTING DOUBLE ANGLE QUOTATION MARK
            | '\u{00BB}' // » RIGHT-POINTING DOUBLE ANGLE QUOTATION MARK
            | '\u{2033}' // ″ DOUBLE PRIME
            | '\u{FF02}' // ＂ FULLWIDTH QUOTATION MARK
            => out.push('"'),

            // Em/en dashes, figure dashes, non-breaking hyphens, minus -> ASCII '-'
            // (Preserves U+30FC 'ー' katakana prolonged sound mark!)
            '\u{2010}' // ‐ HYPHEN
            | '\u{2011}' // ‑ NON-BREAKING HYPHEN
            | '\u{2012}' // ‒ FIGURE DASH
            | '\u{2013}' // – EN DASH
            | '\u{2014}' // — EM DASH
            | '\u{2015}' // ― HORIZONTAL BAR
            | '\u{2212}' // − MINUS SIGN
            | '\u{FE58}' // ﹘ SMALL EM DASH
            | '\u{FE63}' // ﹣ SMALL HYPHEN-MINUS
            | '\u{FF0D}' // － FULLWIDTH HYPHEN-MINUS
            => out.push('-'),

            // Horizontal ellipsis -> "..."
            '\u{2026}' => out.push_str("..."),

            // Zero-width spaces, BOM, soft hyphen, word joiner -> strip
            // (Explicitly does NOT strip BiDi controls U+061C, U+200E, U+200F, U+202A..=U+202E, U+2066..=U+2069.)
            '\u{200B}' // ZERO WIDTH SPACE
            | '\u{200D}' // ZERO WIDTH JOINER (non-emoji lyric noise)
            | '\u{2060}' // WORD JOINER
            | '\u{FEFF}' // ZERO WIDTH NO-BREAK SPACE / BOM
            | '\u{00AD}' // SOFT HYPHEN
            | '\u{180E}' // MONGOLIAN VOWEL SEPARATOR
            => {}

            // ZWNJ: preserve nothing in Latin/general, or act as clean separator only inside Perso-Arabic
            '\u{200C}' => {
                let prev_ar = i > 0 && is_arabic_block(chars[i - 1]);
                let next_ar = chars.get(i + 1).is_some_and(|&c| is_arabic_block(c));
                if prev_ar && next_ar {
                    out.push('\u{200C}');
                }
            }

            // Exotic horizontal whitespace -> ASCII space
            '\u{00A0}' // NO-BREAK SPACE
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{202F}'
            | '\u{205F}'
            | '\t' => out.push(' '),

            // Preserve everything else verbatim
            other => out.push(other),
        }
        i += 1;
    }

    out
}

/// Detects all unexpanded repeat markers in a single line (e.g. `x2`, `×2`, `x4`, `(2x)`,
/// `[x3]`, `(repeat x2)`, `(2 times)`).
#[must_use]
pub fn detect_repeat_markers_in_line(line: &str) -> Vec<String> {
    let mut found = Vec::new();
    if line.is_empty() {
        return found;
    }

    // 1. Check `lyricsync_core`'s canonical detector first so Confidence Gate parity is exact.
    if let Some(core_hit) = find_unexpanded_repetition_marker(line) {
        found.push(core_hit);
    }

    // 2. Scan bracketed / parenthesized spans for additional markers (`(2 times)`, `(x2)`, `[×4]`).
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut i = 0;
    while i < chars.len() {
        let open = chars[i].1;
        let close = match open {
            '(' => Some(')'),
            '[' => Some(']'),
            '{' => Some('}'),
            '（' => Some('）'),
            '【' => Some('】'),
            _ => None,
        };
        if let Some(close_ch) = close
            && let Some(end_rel) = chars[i + 1..].iter().position(|&(_, c)| c == close_ch)
        {
            let start_byte = chars[i].0 + open.len_utf8();
            let end_byte = chars[i + 1 + end_rel].0;
            let inner = line[start_byte..end_byte].trim();
            if is_extended_repeat_phrase(inner) && !found.iter().any(|m| m.eq_ignore_ascii_case(inner))
            {
                found.push(inner.to_owned());
            }
            i += end_rel + 2;
            continue;
        }
        i += 1;
    }

    // 3. Scan whitespace-delimited tokens for every repeat token on the line (in case there are >1).
    for raw_tok in line.split(|c: char| {
        c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | '/' | '|')
    }) {
        let tok = raw_tok.trim_matches(|c: char| matches!(c, '.' | '!' | '?' | ':' | '"' | '\''));
        if is_repeat_count_token(tok) && !found.iter().any(|m| m.eq_ignore_ascii_case(tok)) {
            found.push(tok.to_owned());
        }
    }

    found
}

/// Returns `true` if `text` contains any unexpanded repeat marker (`x2`, `×2`, `x4`, `(2x)`, etc.).
#[must_use]
pub fn has_unexpanded_repeats(text: &str) -> bool {
    text.lines().any(|line| !detect_repeat_markers_in_line(line).is_empty())
}

fn is_extended_repeat_phrase(inner: &str) -> bool {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return false;
    }
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if is_repeat_count_token(&compact) {
        return true;
    }

    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() == 2 {
        // `(repeat x2)`, `(repeat 3)`, `(2 times)`, `(3x repeat)`
        let a = parts[0].trim_matches(|c: char| !c.is_alphanumeric() && c != '×');
        let b = parts[1].trim_matches(|c: char| !c.is_alphanumeric() && c != '×');
        if a.eq_ignore_ascii_case("repeat")
            && (is_repeat_count_token(b) || b.parse::<u32>().is_ok_and(|n| (2..=99).contains(&n)))
        {
            return true;
        }
        if b.eq_ignore_ascii_case("times") && a.parse::<u32>().is_ok_and(|n| (2..=99).contains(&n))
        {
            return true;
        }
        if b.eq_ignore_ascii_case("repeat") && is_repeat_count_token(a) {
            return true;
        }
    }

    false
}

fn is_repeat_count_token(token: &str) -> bool {
    if token.chars().count() < 2 {
        return false;
    }

    let mut chars = token.chars();
    if let Some(first) = chars.next()
        && matches!(first, 'x' | 'X' | '×' | '*')
    {
        let rest = chars.as_str();
        if !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
            && rest.parse::<u32>().is_ok_and(|n| (2..=99).contains(&n))
        {
            return true;
        }
    }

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

/// Known structural lyric section keywords (case-insensitive ASCII and common multilingual tags).
const STRUCTURAL_KEYWORDS: &[&str] = &[
    "verse",
    "chorus",
    "pre-chorus",
    "pre chorus",
    "prechorus",
    "post-chorus",
    "post chorus",
    "postchorus",
    "bridge",
    "intro",
    "outro",
    "hook",
    "refrain",
    "interlude",
    "instrumental",
    "instrumental break",
    "solo",
    "guitar solo",
    "piano solo",
    "bass solo",
    "drum solo",
    "sax solo",
    "synth solo",
    "violin solo",
    "drop",
    "breakdown",
    "build",
    "buildup",
    "build-up",
    "spoken",
    "spoken word",
    "skit",
    "ad-lib",
    "ad-libs",
    "adlib",
    "adlibs",
    "coda",
    "fade out",
    "fade-out",
    "fadeout",
    "ending",
    "part",
    "act",
    "tag",
    "producer tag",
    "sample",
    "vocalizing",
    "humming",
    "whistling",
    "applause",
    "music",
    "break",
    "silence",
    "non-lyrical vocals",
    // Russian
    "куплет",
    "припев",
    "предприпев",
    "постприпев",
    "бридж",
    "интро",
    "аутро",
    "проигрыш",
    "интерлюдия",
    "инструментал",
    "соло",
    "вступление",
    "концовка",
    // Spanish / Portuguese / Italian / French
    "verso",
    "coro",
    "estribillo",
    "puente",
    "pre-coro",
    "pre-estribillo",
    "ponte",
    "refrão",
    "ritornello",
    "couplet",
    // Polish / German
    "zwrotka",
    "refren",
    "mostek",
    "strophe",
    // Japanese / Korean / Chinese
    "サビ",
    "aメロ",
    "bメロ",
    "cメロ",
    "間奏",
    "前奏",
    "後奏",
    "후렴",
    "간주",
    "전주",
    "主歌",
    "副歌",
    "间奏",
    "前奏",
    "尾奏",
    "桥段",
];

/// Returns `true` if `inner` (text inside `[...]` or `(...)`) is a structural section tag
/// like `Verse 1`, `Chorus`, `Intro`, `Bridge: Artist`, `Guitar Solo`, etc.
fn is_structural_tag_inner(inner: &str, is_square_brackets: bool) -> bool {
    let trimmed = inner
        .trim()
        .trim_end_matches(':')
        .trim();
    if trimmed.is_empty() {
        return is_square_brackets;
    }

    // Never classify pure repeat markers (`x2`, `2x`, `×4`) as structural section tags —
    // they represent lyric repetitions, not ignorable section labels.
    if is_extended_repeat_phrase(trimmed) {
        return false;
    }

    let lower = trimmed.to_lowercase();

    // Check against known section keywords (exact match or followed by space, digit, '-', ':', '/', '#', '(', '&').
    for &kw in STRUCTURAL_KEYWORDS {
        if lower == kw {
            return true;
        }
        if let Some(rest) = lower.strip_prefix(kw) {
            let next_ok = rest.chars().next().is_some_and(|c| {
                c.is_whitespace()
                    || c.is_ascii_digit()
                    || matches!(c, ':' | '-' | '/' | '#' | '(' | '&' | '–' | '—' | '.')
            });
            if next_ok {
                return true;
            }
        }
    }

    // Handle patterns like `1st Verse`, `2nd Chorus`, `Final Chorus`, `1절`, `2절`.
    let words: Vec<&str> = lower.split_whitespace().collect();
    if words.len() >= 2 && words.len() <= 5 {
        let first = words[0];
        let second = words[1].trim_end_matches(':');
        if matches!(
            first,
            "first"
                | "second"
                | "third"
                | "fourth"
                | "final"
                | "last"
                | "alt"
                | "alternate"
                | "1st"
                | "2nd"
                | "3rd"
                | "4th"
        ) && STRUCTURAL_KEYWORDS.contains(&second)
        {
            return true;
        }
    }
    if lower.ends_with('절') && lower[..lower.len() - '절'.len_utf8()].chars().all(|c| c.is_ascii_digit())
    {
        return true;
    }

    // For square-bracket standalone tags like `[Artist Name]` or `[Eminem & Rihanna]`:
    // only when square brackets contain a short speaker/section header with a colon, e.g. `[Speaker: ...]`.
    if is_square_brackets && trimmed.contains(':') {
        let head = trimmed.split(':').next().unwrap_or("").trim().to_lowercase();
        if STRUCTURAL_KEYWORDS.iter().any(|&kw| head == kw || head.starts_with(kw)) {
            return true;
        }
    }

    false
}

/// Returns `true` if the entire trimmed line is a structural tag (e.g. `[Verse 1]`, `[Chorus]`,
/// `(Intro)`, `[Bridge: Guest]`, or concatenated tags `[Verse 1] [Artist]`).
#[must_use]
pub fn is_structural_tag_line(trimmed: &str) -> bool {
    let s = trimmed.trim().trim_end_matches(':').trim();
    if s.is_empty() {
        return false;
    }

    if let Some(inner) = s.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        // Ensure no unmatched inner closing bracket before the final ']'.
        if !inner.contains(']') && is_structural_tag_inner(inner, true) {
            return true;
        }
    }

    if let Some(inner) = s.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
        if !inner.contains(')') && is_structural_tag_inner(inner, false) {
            return true;
        }
    }

    if let Some(inner) = s.strip_prefix('【').and_then(|r| r.strip_suffix('】')) {
        if !inner.contains('】') && is_structural_tag_inner(inner, true) {
            return true;
        }
    }

    false
}

/// Strips inline leading/trailing structural tags from a lyric line (e.g. `[Chorus] Hello world`
/// -> `Hello world`, `Hello world (Outro)` -> `Hello world`), while preserving normal backing
/// vocals such as `(yeah, yeah)`.
fn strip_inline_structural_tags(line: &str) -> String {
    let mut current = line.trim();

    // Strip leading bracketed or parenthesized structural tags repeatedly.
    loop {
        let mut stripped = false;
        if let Some(rest) = current.strip_prefix('[')
            && let Some(end) = rest.find(']')
        {
            let inner = &rest[..end];
            if is_structural_tag_inner(inner, true) {
                current = rest[end + 1..].trim_start();
                stripped = true;
            }
        } else if let Some(rest) = current.strip_prefix('(')
            && let Some(end) = rest.find(')')
        {
            let inner = &rest[..end];
            if is_structural_tag_inner(inner, false) {
                current = rest[end + 1..].trim_start();
                stripped = true;
            }
        }
        if !stripped {
            break;
        }
    }

    // Strip trailing structural tags like `... [Outro]` or `... (Instrumental)`.
    loop {
        let mut stripped = false;
        if let Some(without_close) = current.strip_suffix(']')
            && let Some(open) = without_close.rfind('[')
        {
            let inner = &without_close[open + 1..];
            if is_structural_tag_inner(inner, true) {
                current = without_close[..open].trim_end();
                stripped = true;
            }
        } else if let Some(without_close) = current.strip_suffix(')')
            && let Some(open) = without_close.rfind('(')
        {
            let inner = &without_close[open + 1..];
            if is_structural_tag_inner(inner, false) {
                current = without_close[..open].trim_end();
                stripped = true;
            }
        }
        if !stripped {
            break;
        }
    }

    current.to_owned()
}

/// Applies the LyricSync numbers policy to a token's core text (without altering display digits):
///
/// - **Single digits (`0`–`9`)**: converted to spoken ASCII words for common languages where safe
///   (e.g. `en`: `"7" -> "seven"`, `ru`: `"3" -> "tri"`, `es`: `"2" -> "dos"`, `ja`: `"1" -> "ichi"`).
/// - **Multi-digit numbers, years, percentages, decimals, and currency/number expressions**
///   (`1999`, `2026`, `100%`, `5%`, `'99`, `3.14`, `$50`): mapped to `NumberAlignment::WildcardStar`
///   (`<star>`) while callers keep the exact original digits in display tokens for `Lyricsfile`.
#[must_use]
pub fn classify_number_for_alignment(
    token_core: &str,
    lang_hint: Option<&str>,
) -> NumberAlignment {
    let trimmed = token_core.trim_matches(|c: char| {
        matches!(
            c,
            '"' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | '.' | '!' | '?' | ';' | ':' | '¡' | '¿'
        )
    });
    if trimmed.is_empty() {
        return NumberAlignment::NotNumeric;
    }

    // Convert fullwidth / Arabic-Indic digits to ASCII for analysis only (display is untouched).
    let ascii = normalize_digits_to_ascii(trimmed);

    // Check if the token contains any digit at all.
    let digit_count = ascii.chars().filter(char::is_ascii_digit).count();
    if digit_count == 0 {
        return NumberAlignment::NotNumeric;
    }

    // Percentages (e.g. `100%`, `5%`, `99.9%`, `100％`) ALWAYS map to `<star>`.
    if ascii.ends_with('%') || ascii.ends_with('％') {
        let num_part = ascii.trim_end_matches(['%', '％']);
        if is_numeric_body(num_part) {
            return NumberAlignment::WildcardStar;
        }
    }

    // Abbreviated years like `'99`, `'80s`, `'00s` -> `<star>`.
    if let Some(rest) = ascii.strip_prefix('\'') {
        let stripped_s = rest.strip_suffix('s').or_else(|| rest.strip_suffix('S')).unwrap_or(rest);
        if !stripped_s.is_empty() && stripped_s.chars().all(|c| c.is_ascii_digit()) {
            return NumberAlignment::WildcardStar;
        }
    }

    // Decades like `90s`, `1980s`, `2000s` -> `<star>`.
    if let Some(prefix) = ascii.strip_suffix('s').or_else(|| ascii.strip_suffix('S'))
        && prefix.len() >= 2
        && prefix.chars().all(|c| c.is_ascii_digit())
    {
        return NumberAlignment::WildcardStar;
    }

    // Pure numeric body (optionally prefixed with `#`, `$`, `€`, `£`, `¥`, `+`, `-`, or with `.`, `,`, `:`, `/`).
    let stripped_prefix = ascii.trim_start_matches(['#', '$', '€', '£', '¥', '+', '-']);
    if is_numeric_body(stripped_prefix) {
        // Single bare digit `0`..=`9` without currency/sign/percent -> spoken word when safe.
        if stripped_prefix.len() == 1
            && ascii.len() == 1
            && let Some(d) = ascii.chars().next().and_then(|c| c.to_digit(10))
        {
            if let Some(word) = single_digit_spoken_word(d as usize, lang_hint) {
                return NumberAlignment::SpokenWord(word.to_owned());
            }
            return NumberAlignment::WildcardStar;
        }
        // Multi-digit numbers, years (`1999`, `2026`), times (`3:00`), decimals (`3.14`), `#1`, `$5` -> `<star>`.
        return NumberAlignment::WildcardStar;
    }

    // Ordinals like `1st`, `2nd`, `3rd`, `21st` or alphanumeric numeric tokens like `24/7`, `100k`:
    if ascii
        .chars()
        .all(|c| c.is_ascii_digit() || matches!(c, '.' | ',' | ':' | '/' | '-' | '%'))
    {
        return NumberAlignment::WildcardStar;
    }
    if is_english_ordinal(&ascii) {
        return NumberAlignment::WildcardStar;
    }

    NumberAlignment::NotNumeric
}

/// Returns a spoken ASCII CTC word (`[a-z]+`) for a single digit `0..=9` in common languages
/// where single-digit vocalization is unambiguous. Returns `None` for unknown/unsupported languages.
#[must_use]
pub fn single_digit_spoken_word(digit: usize, lang_hint: Option<&str>) -> Option<&'static str> {
    if digit > 9 {
        return None;
    }

    const EN: [&str; 10] = [
        "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine",
    ];
    const ES: [&str; 10] = [
        "cero", "uno", "dos", "tres", "cuatro", "cinco", "seis", "siete", "ocho", "nueve",
    ];
    const FR: [&str; 10] = [
        "zero", "un", "deux", "trois", "quatre", "cinq", "six", "sept", "huit", "neuf",
    ];
    const DE: [&str; 10] = [
        "null", "eins", "zwei", "drei", "vier", "funf", "sechs", "sieben", "acht", "neun",
    ];
    const IT: [&str; 10] = [
        "zero", "uno", "due", "tre", "quattro", "cinque", "sei", "sette", "otto", "nove",
    ];
    const PT: [&str; 10] = [
        "zero", "um", "dois", "tres", "quatro", "cinco", "seis", "sete", "oito", "nove",
    ];
    const PL: [&str; 10] = [
        "zero", "jeden", "dwa", "trzy", "cztery", "piec", "szesc", "siedem", "osiem", "dziewiec",
    ];
    const RU: [&str; 10] = [
        "nol", "odin", "dva", "tri", "chetyre", "pyat", "shest", "sem", "vosem", "devyat",
    ];
    const JA: [&str; 10] = [
        "zero", "ichi", "ni", "san", "yon", "go", "roku", "nana", "hachi", "kyu",
    ];
    const KO: [&str; 10] = [
        "yeong", "il", "i", "sam", "sa", "o", "yuk", "chil", "pal", "gu",
    ];
    const ZH: [&str; 10] = [
        "ling", "yi", "er", "san", "si", "wu", "liu", "qi", "ba", "jiu",
    ];
    const AR: [&str; 10] = [
        "sifr", "wahid", "ithnan", "thalatha", "arbaa", "khamsa", "sitta", "saba", "thamaniya",
        "tisa",
    ];
    const TH: [&str; 10] = [
        "sun", "nueng", "song", "sam", "si", "ha", "hok", "chet", "paet", "kao",
    ];

    let lang = lang_hint
        .map(|l| l.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let primary = lang.split(['-', '_']).next().unwrap_or("");

    let table = match primary {
        "" | "en" | "eng" => &EN,
        "es" | "spa" => &ES,
        "fr" | "fra" | "fre" => &FR,
        "de" | "deu" | "ger" => &DE,
        "it" | "ita" => &IT,
        "pt" | "por" => &PT,
        "pl" | "pol" => &PL,
        "ru" | "rus" => &RU,
        "ja" | "jp" | "jpn" => &JA,
        "ko" | "kr" | "kor" => &KO,
        "zh" | "zho" | "chi" | "cmn" => &ZH,
        "ar" | "ara" => &AR,
        "th" | "tha" => &TH,
        _ => return None,
    };

    Some(table[digit])
}

fn is_numeric_body(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut has_digit = false;
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            has_digit = true;
        } else if !matches!(ch, '.' | ',' | ':' | '/' | '-') {
            return false;
        }
    }
    has_digit
}

fn is_english_ordinal(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    for suffix in ["st", "nd", "rd", "th"] {
        if let Some(num) = lower.strip_suffix(suffix)
            && !num.is_empty()
            && num.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    false
}

fn normalize_digits_to_ascii(s: &str) -> String {
    s.chars()
        .map(|ch| match ch {
            // Fullwidth digits ０..９
            '\u{FF10}'..='\u{FF19}' => char::from(b'0' + (ch as u32 - 0xFF10) as u8),
            // Arabic-Indic digits ٠..٩
            '\u{0660}'..='\u{0669}' => char::from(b'0' + (ch as u32 - 0x0660) as u8),
            // Extended Arabic-Indic (Persian/Urdu) digits ۰..۹
            '\u{06F0}'..='\u{06F9}' => char::from(b'0' + (ch as u32 - 0x06F0) as u8),
            other => other,
        })
        .collect()
}

fn trim_horizontal_whitespace(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() && c != '\n')
}

fn is_arabic_block(ch: char) -> bool {
    matches!(
        ch,
        '\u{0600}'..='\u{06FF}'
        | '\u{0750}'..='\u{077F}'
        | '\u{08A0}'..='\u{08FF}'
        | '\u{FB50}'..='\u{FDFF}'
        | '\u{FE70}'..='\u{FEFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_structural_tags_and_preserves_clean_line_breaks() {
        let raw = "\
[Verse 1]\r\n\
Hello world (oh yeah)\r\n\
\r\n\
(Intro)\r\n\
[Chorus: Featured Artist]\r\n\
[Pre-Chorus] Singing along\r\n\
[Bridge]\r\n\
Hold on tight [Outro]\r\n\
[Guitar Solo]\r\n";

        let cleaned = clean_lyrics(raw);
        assert_eq!(
            cleaned.lines,
            vec![
                "Hello world (oh yeah)",
                "Singing along",
                "Hold on tight",
            ]
        );
        assert_eq!(
            cleaned.text,
            "Hello world (oh yeah)\nSinging along\nHold on tight"
        );
        assert_eq!(cleaned.stripped_tag_lines, 5);
        assert!(!cleaned.has_unexpanded_repeats);
    }

    #[test]
    fn normalizes_typographic_unicode_before_romanization() {
        let raw = "\u{FEFF}I\u{2019}m \u{201C}ready\u{201D} \u{2014} don\u{2018}t\u{200B} stop\u{2013}now\u{2026}\u{00A0}yes\n\u{200F}مرحبا\nトーキョー";
        let norm = normalize_typographic_unicode(raw);

        assert!(norm.contains("I'm \"ready\" - don't stop-now... yes"));
        assert!(!norm.contains('\u{2019}'));
        assert!(!norm.contains('\u{200B}'));
        assert!(!norm.contains('\u{FEFF}'));
        // BiDi RLM mark and Japanese chōonpu MUST be preserved verbatim.
        assert!(norm.contains("\u{200F}مرحبا"));
        assert!(norm.contains("トーキョー"));
    }

    #[test]
    fn detects_unexpanded_repeat_markers_accurately() {
        for sample in [
            "Yeah yeah x2",
            "Jump around ×2",
            "La la la x4",
            "Dance all night (2x)",
            "Sing it again [x3]",
            "Repeat this line (repeat x2)",
            "Echoes (2 times)",
        ] {
            let cleaned = clean_lyrics(sample);
            assert!(
                cleaned.has_unexpanded_repeats,
                "expected unexpanded repeat flag for {sample:?}"
            );
            assert!(!cleaned.unexpanded_repeat_markers.is_empty());
        }

        for clean_sample in [
            "Party like it's 1999",
            "Give 100% tonight",
            "X-ray vision",
            "Sixteen candles",
        ] {
            let cleaned = clean_lyrics(clean_sample);
            assert!(
                !cleaned.has_unexpanded_repeats,
                "unexpected repeat flag for {clean_sample:?}: {:?}",
                cleaned.unexpanded_repeat_markers
            );
        }
    }

    #[test]
    fn numbers_policy_handles_single_digits_vs_multi_digit_years_and_percentages() {
        assert_eq!(
            classify_number_for_alignment("0", Some("en")),
            NumberAlignment::SpokenWord("zero".to_owned())
        );
        assert_eq!(
            classify_number_for_alignment("7,", Some("en")),
            NumberAlignment::SpokenWord("seven".to_owned())
        );
        assert_eq!(
            classify_number_for_alignment("3", Some("es")),
            NumberAlignment::SpokenWord("tres".to_owned())
        );
        assert_eq!(
            classify_number_for_alignment("5", Some("ru")),
            NumberAlignment::SpokenWord("pyat".to_owned())
        );
        assert_eq!(
            classify_number_for_alignment("4", Some("pl")),
            NumberAlignment::SpokenWord("cztery".to_owned())
        );
        assert_eq!(
            classify_number_for_alignment("1", Some("ja")),
            NumberAlignment::SpokenWord("ichi".to_owned())
        );
        assert_eq!(
            classify_number_for_alignment("8", Some("zh")),
            NumberAlignment::SpokenWord("ba".to_owned())
        );
        assert_eq!(
            classify_number_for_alignment("2", Some("ko")),
            NumberAlignment::SpokenWord("i".to_owned())
        );

        // Multi-digit numbers, years, and percentages ALWAYS map to `<star>`.
        for wildcard_case in ["1999", "2026", "100%", "5%", "99.9%", "'99", "3.14", "42", "#1"] {
            assert_eq!(
                classify_number_for_alignment(wildcard_case, Some("en")),
                NumberAlignment::WildcardStar,
                "expected <star> for {wildcard_case:?}"
            );
        }

        // Unsupported language hint for single digit safely falls back to `<star>`.
        assert_eq!(
            classify_number_for_alignment("7", Some("xx")),
            NumberAlignment::WildcardStar
        );
    }
}
