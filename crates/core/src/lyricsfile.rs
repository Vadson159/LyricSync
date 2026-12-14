//! Lyricsfile Draft 1.0 YAML and standard `.lrc` serialization & parsing.
//!
//! Preserves exact trailing spaces inside word `text` fields for spaced languages (including RTL
//! Arabic/Hebrew with BiDi marks), while never injecting artificial spaces for spaceless scripts
//! (CJK, Thai, Lao, Khmer, Myanmar).

use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::models::{LyricsAttribution, LyricsDocument, SyncMode, SyncedLine, SyncedWord};

/// Lyricsfile specification version emitted by this crate.
pub const LYRICSFILE_VERSION: &str = "1.0";

/// Errors returned when parsing a Lyricsfile Draft 1.0 YAML document.
#[derive(Debug, Error)]
pub enum LyricsfileError {
    #[error("failed to parse Lyricsfile YAML: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),

    #[error("unsupported Lyricsfile version: {0:?}")]
    UnsupportedVersion(String),
}

/// Deserialized representation of a Lyricsfile Draft 1.0 YAML document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsfileDocument {
    pub version: String,
    pub metadata: LyricsfileMetadata,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<LyricsfileLine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plain: Option<String>,
}

/// Metadata block inside a Lyricsfile Draft 1.0 YAML document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsfileMetadata {
    pub title: String,
    pub artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instrumental: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<LyricsAttribution>,
}

/// Line entry inside a Lyricsfile Draft 1.0 YAML document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsfileLine {
    pub text: String,
    pub start_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<LyricsfileWord>,
}

/// Word entry nested under `lines[].words` in a Lyricsfile Draft 1.0 YAML document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsfileWord {
    pub text: String,
    pub start_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<u64>,
}

/// Serializes a [`LyricsDocument`] into a valid **Lyricsfile Draft 1.0 YAML** string.
///
/// Spacing invariants:
/// - Spaced languages preserve exact trailing spaces on each word (e.g. `"This "`, `"was "`,
///   `"triumph."`), recovering exact whitespace from `line.text` when bare aligner tokens are given.
/// - Spaceless scripts (CJK, Thai, Lao, Khmer, Myanmar) never receive artificial spaces.
/// - RTL / BiDi text and explicit BiDi control marks are preserved verbatim without reordering or
///   breaking spacing.
#[must_use]
pub fn to_lyricsfile_yaml(doc: &LyricsDocument) -> String {
    let mut out = String::with_capacity(256 + doc.lines.len() * 128 + doc.plain.len());

    out.push_str("version: \"");
    out.push_str(LYRICSFILE_VERSION);
    out.push_str("\"\n");

    out.push_str("metadata:\n");
    out.push_str("  title: ");
    write_yaml_double_quoted(&mut out, &doc.track.track_name);
    out.push('\n');

    out.push_str("  artist: ");
    write_yaml_double_quoted(&mut out, &doc.track.artist_name);
    out.push('\n');

    if !doc.track.album_name.is_empty() {
        out.push_str("  album: ");
        write_yaml_double_quoted(&mut out, &doc.track.album_name);
        out.push('\n');
    }

    if doc.track.duration_ms > 0 {
        let _ = writeln!(out, "  duration_ms: {}", doc.track.duration_ms);
    }

    if let Some(lang) = doc.language.as_deref()
        && !lang.trim().is_empty()
    {
        out.push_str("  language: ");
        write_yaml_double_quoted(&mut out, lang.trim());
        out.push('\n');
    }

    if doc.offset_ms != 0 {
        let _ = writeln!(out, "  offset_ms: {}", doc.offset_ms);
    }

    if doc.instrumental {
        out.push_str("  instrumental: true\n");
    }

    if let Some(attr) = &doc.attribution {
        out.push_str("  attribution:\n");
        out.push_str("    provider_name: ");
        write_yaml_double_quoted(&mut out, &attr.provider_name);
        out.push('\n');
        if let Some(url) = attr.provider_url.as_deref()
            && !url.trim().is_empty()
        {
            out.push_str("    provider_url: ");
            write_yaml_double_quoted(&mut out, url.trim());
            out.push('\n');
        }
        if let Some(name) = attr.submitter_name.as_deref()
            && !name.trim().is_empty()
        {
            out.push_str("    submitter_name: ");
            write_yaml_double_quoted(&mut out, name.trim());
            out.push('\n');
        }
        if let Some(url) = attr.submitter_url.as_deref()
            && !url.trim().is_empty()
        {
            out.push_str("    submitter_url: ");
            write_yaml_double_quoted(&mut out, url.trim());
            out.push('\n');
        }
    }

    let mut plain_fallback_lines = Vec::with_capacity(doc.lines.len());

    if !doc.lines.is_empty() {
        out.push_str("lines:\n");
        for line in &doc.lines {
            let normalized_words = normalize_word_texts(&line.text, &line.words);
            let effective_line_text = if !line.text.is_empty() {
                line.text.clone()
            } else {
                normalized_words.concat()
            };
            plain_fallback_lines.push(effective_line_text.clone());

            out.push_str("  - text: ");
            write_yaml_double_quoted(&mut out, &effective_line_text);
            out.push('\n');
            let _ = writeln!(out, "    start_ms: {}", line.start_ms);
            let _ = writeln!(out, "    end_ms: {}", line.end_ms);

            if doc.sync_mode == SyncMode::WordSynced && !line.words.is_empty() {
                out.push_str("    words:\n");
                for (word, word_text) in line.words.iter().zip(normalized_words.iter()) {
                    out.push_str("      - text: ");
                    write_yaml_double_quoted(&mut out, word_text);
                    out.push('\n');
                    let _ = writeln!(out, "        start_ms: {}", word.start_ms);
                    let _ = writeln!(out, "        end_ms: {}", word.end_ms);
                }
            }
        }
    }

    let plain_text = if !doc.plain.is_empty() {
        doc.plain.clone()
    } else {
        plain_fallback_lines.join("\n")
    };

    if !plain_text.is_empty() {
        write_yaml_plain_field(&mut out, &plain_text);
    }

    out
}

/// Parses a Lyricsfile Draft 1.0 YAML document back into structured form.
pub fn parse_lyricsfile_yaml(yaml: &str) -> Result<LyricsfileDocument, LyricsfileError> {
    let parsed: LyricsfileDocument = serde_yaml_ng::from_str(yaml)?;
    if parsed.version != LYRICSFILE_VERSION {
        return Err(LyricsfileError::UnsupportedVersion(parsed.version));
    }
    Ok(parsed)
}

/// Formats a millisecond timestamp as standard LRC `[mm:ss.xx]` (rounded centiseconds).
#[must_use]
pub fn format_lrc_timestamp(ms: u64) -> String {
    let total_cs = ms.saturating_add(5) / 10;
    let cs = total_cs % 100;
    let total_secs = total_cs / 100;
    let secs = total_secs % 60;
    let mins = total_secs / 60;
    format!("[{mins:02}:{secs:02}.{cs:02}]")
}

/// Serializes a [`LyricsDocument`] into standard line-synced `.lrc` (`[mm:ss.xx]line`).
#[must_use]
pub fn to_lrc(doc: &LyricsDocument) -> String {
    let mut lines: Vec<&SyncedLine> = doc.lines.iter().collect();
    lines.sort_by_key(|line| line.start_ms);

    let mut out = String::with_capacity(lines.len() * 48);
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let text = if !line.text.is_empty() {
            line.text.clone()
        } else {
            normalize_word_texts("", &line.words).concat()
        };
        let single_line = sanitize_lrc_line(&text);
        out.push_str(&format_lrc_timestamp(line.start_ms));
        out.push_str(&single_line);
    }
    out
}

/// Serializes a [`LyricsDocument`] into `.lrc` with standard ID tag headers (`[ti:]`, `[ar:]`,
/// `[al:]`, `[length:]`, and optional `[offset:]`) for standalone file export.
#[must_use]
pub fn to_lrc_with_metadata(doc: &LyricsDocument) -> String {
    let mut out = String::new();
    if !doc.track.track_name.is_empty() {
        let _ = writeln!(out, "[ti:{}]", sanitize_lrc_line(&doc.track.track_name));
    }
    if !doc.track.artist_name.is_empty() {
        let _ = writeln!(out, "[ar:{}]", sanitize_lrc_line(&doc.track.artist_name));
    }
    if !doc.track.album_name.is_empty() {
        let _ = writeln!(out, "[al:{}]", sanitize_lrc_line(&doc.track.album_name));
    }
    if doc.track.duration_ms > 0 {
        let secs = doc.track.duration_secs_rounded();
        let _ = writeln!(out, "[length:{:02}:{:02}]", secs / 60, secs % 60);
    }
    if doc.offset_ms != 0 {
        let _ = writeln!(out, "[offset:{}]", doc.offset_ms);
    }
    let body = to_lrc(doc);
    if !out.is_empty() && !body.is_empty() {
        out.push('\n');
    }
    out.push_str(&body);
    out
}

/// Normalizes per-word `text` strings for Lyricsfile 1.0 output:
///
/// 1. If concatenating `words[i].text` already equals `line_text`, every word is returned verbatim
///    (preserving exact trailing spaces, punctuation, RTL BiDi marks, and spaceless tokens).
/// 2. Otherwise, if `line_text` is non-empty and all tokens align against `line_text` in order,
///    the exact inter-word whitespace from `line_text` is attached as trailing whitespace on the
///    preceding word (so `line_text` is reconstructed identically without inventing spaces).
/// 3. Otherwise (e.g. `line_text` is empty), a single trailing `' '` is inserted between adjacent
///    spaced-script words only when neither word already has boundary whitespace and neither
///    boundary character belongs to a spaceless script (CJK, Thai, Lao, Khmer, Myanmar).
#[must_use]
pub fn normalize_word_texts(line_text: &str, words: &[SyncedWord]) -> Vec<String> {
    if words.is_empty() {
        return Vec::new();
    }

    // 1. Exact reconstruction already holds: preserve verbatim.
    let raw_concat: String = words.iter().map(|w| w.text.as_str()).collect();
    if !line_text.is_empty() && raw_concat == line_text {
        return words.iter().map(|w| w.text.clone()).collect();
    }

    // 2. Recover exact whitespace from `line_text` without inventing any spaces.
    if !line_text.is_empty()
        && let Some(aligned) = align_words_to_line_text(line_text, words)
    {
        return aligned;
    }

    // 3. Script-aware fallback when `line_text` is absent or diverges from word tokens.
    let mut result: Vec<String> = words.iter().map(|w| w.text.clone()).collect();
    for i in 0..result.len().saturating_sub(1) {
        let should_space = {
            let prev = &result[i];
            let next = &result[i + 1];
            should_insert_space_between(prev, next)
        };
        if should_space {
            result[i].push(' ');
        }
    }
    result
}

/// Attempts to align `words` sequentially against `line_text`, attaching exact inter-token
/// whitespace slices from `line_text` onto the preceding token.
fn align_words_to_line_text(line_text: &str, words: &[SyncedWord]) -> Option<Vec<String>> {
    let mut cursor = 0usize;
    let mut out = Vec::with_capacity(words.len());

    // Capture any leading whitespace on the first token if the token doesn't already carry it.
    let leading_ws_len = if !words[0].text.starts_with(char::is_whitespace) {
        leading_whitespace_byte_len(&line_text[cursor..])
    } else {
        0
    };
    let leading_ws = &line_text[cursor..cursor + leading_ws_len];
    cursor += leading_ws_len;

    for (i, word) in words.iter().enumerate() {
        let token = word.text.as_str();
        let rest = &line_text[cursor..];

        // Match the word verbatim first; if it carries trailing whitespace that differs from
        // `line_text`, fall back to matching its trimmed core and recovering exact whitespace.
        let matched_token = if rest.starts_with(token) {
            token
        } else {
            let trimmed = token.trim_end_matches(char::is_whitespace);
            if !trimmed.is_empty() && rest.starts_with(trimmed) {
                trimmed
            } else {
                return None;
            }
        };
        cursor += matched_token.len();

        let mut buf = String::with_capacity(matched_token.len() + 2);
        if i == 0 && !leading_ws.is_empty() {
            buf.push_str(leading_ws);
        }
        buf.push_str(matched_token);

        // Attach exact whitespace slice from `line_text` before the next token (or trailing end).
        let after = &line_text[cursor..];
        let next_starts_with_ws = words
            .get(i + 1)
            .is_some_and(|next| next.text.starts_with(char::is_whitespace));

        if !next_starts_with_ws {
            let ws_len = leading_whitespace_byte_len(after);
            if ws_len > 0 {
                // Only consume whitespace if it isn't needed as part of the next token itself.
                buf.push_str(&after[..ws_len]);
                cursor += ws_len;
            }
        }

        out.push(buf);
    }

    if cursor == line_text.len() {
        Some(out)
    } else {
        None
    }
}

fn leading_whitespace_byte_len(s: &str) -> usize {
    s.char_indices()
        .find(|&(_, ch)| !ch.is_whitespace())
        .map_or(s.len(), |(idx, _)| idx)
}

/// Returns `true` if `ch` belongs to a script that does not separate words with spaces
/// (CJK Han/Hiragana/Katakana/Bopomofo, Thai, Lao, Khmer, Myanmar).
#[must_use]
pub fn is_spaceless_script_char(ch: char) -> bool {
    matches!(
        ch,
        // CJK Radicals, Kangxi, Ideographic Description, CJK Symbols & Punctuation
        '\u{2E80}'..='\u{303F}'
        // Hiragana
        | '\u{3040}'..='\u{309F}'
        // Katakana
        | '\u{30A0}'..='\u{30FF}'
        // Bopomofo, Kanbun, CJK Strokes, Katakana Phonetic Extensions
        | '\u{3100}'..='\u{312F}'
        | '\u{3190}'..='\u{31FF}'
        // Enclosed CJK, CJK Compatibility, CJK Unified Ideographs Ext A
        | '\u{3200}'..='\u{4DBF}'
        // CJK Unified Ideographs
        | '\u{4E00}'..='\u{9FFF}'
        // CJK Compatibility Ideographs & Forms
        | '\u{F900}'..='\u{FAFF}'
        | '\u{FE30}'..='\u{FE4F}'
        // Halfwidth Katakana
        | '\u{FF65}'..='\u{FF9F}'
        // CJK Unified Ideographs Extensions B–I & Compatibility Supplement
        | '\u{20000}'..='\u{323AF}'
        // Thai
        | '\u{0E00}'..='\u{0E7F}'
        // Lao
        | '\u{0E80}'..='\u{0EFF}'
        // Khmer & Khmer Symbols
        | '\u{1780}'..='\u{17FF}'
        | '\u{19E0}'..='\u{19FF}'
        // Myanmar & Myanmar Extensions A/B/C
        | '\u{1000}'..='\u{109F}'
        | '\u{A9E0}'..='\u{A9FF}'
        | '\u{AA60}'..='\u{AA7F}'
        | '\u{116D0}'..='\u{116FF}'
    )
}

/// Returns `true` for invisible Unicode BiDi formatting controls that should be preserved
/// verbatim and skipped when examining adjacent script boundaries.
fn is_bidi_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}' // Arabic Letter Mark
        | '\u{200E}' // Left-to-Right Mark
        | '\u{200F}' // Right-to-Left Mark
        | '\u{202A}'..='\u{202E}' // LRE/RLE/PDF/LRO/RLO
        | '\u{2066}'..='\u{2069}' // LRI/RLI/FSI/PDI
    )
}

fn should_insert_space_between(prev: &str, next: &str) -> bool {
    if prev.is_empty() || next.is_empty() {
        return false;
    }
    if prev.chars().last().is_some_and(char::is_whitespace)
        || next.chars().next().is_some_and(char::is_whitespace)
    {
        return false;
    }

    let Some(prev_ch) = prev.chars().rev().find(|&c| !is_bidi_format_char(c)) else {
        return false;
    };
    let Some(next_ch) = next.chars().find(|&c| !is_bidi_format_char(c)) else {
        return false;
    };

    if is_spaceless_script_char(prev_ch) || is_spaceless_script_char(next_ch) {
        return false;
    }

    // Do not inject space immediately after opening punctuation or before attaching punctuation.
    if matches!(
        prev_ch,
        '(' | '[' | '{' | '«' | '„' | '“' | '‘' | '¡' | '¿'
    ) {
        return false;
    }
    if matches!(
        next_ch,
        ',' | '.' | '!' | '?' | ';' | ':' | ')' | ']' | '}' | '»' | '”' | '’' | '،' | '؛' | '؟'
    ) {
        return false;
    }

    true
}

fn sanitize_lrc_line(text: &str) -> String {
    text.replace("\r\n", " ").replace(['\r', '\n'], " ")
}

fn write_yaml_double_quoted(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\0' => out.push_str("\\0"),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\x0B' => out.push_str("\\v"),
            '\x0C' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            '\x1B' => out.push_str("\\e"),
            '\u{0085}' => out.push_str("\\N"),
            '\u{2028}' => out.push_str("\\L"),
            '\u{2029}' => out.push_str("\\P"),
            c if (c as u32) < 0x20 || (0x7F..=0x9F).contains(&(c as u32)) => {
                let _ = write!(out, "\\x{:02X}", c as u32);
            }
            // All other Unicode scalars (including trailing spaces, CJK, Thai/Lao/Khmer/Myanmar,
            // Arabic/Hebrew, and BiDi formatting controls) are written verbatim in UTF-8.
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_yaml_plain_field(out: &mut String, plain: &str) {
    let can_use_block_scalar = plain.chars().all(|c| {
        !matches!(
            c,
            '\r' | '\u{0085}' | '\u{2028}' | '\u{2029}'
        ) && (c == '\n' || c == '\t' || ((c as u32) >= 0x20 && !(0x7F..=0x9F).contains(&(c as u32))))
    });

    if !can_use_block_scalar {
        out.push_str("plain: ");
        write_yaml_double_quoted(out, plain);
        out.push('\n');
        return;
    }

    let first_non_empty_starts_with_space = plain
        .split('\n')
        .find(|line| !line.is_empty())
        .is_some_and(|line| line.starts_with(' '));

    let chomp = if plain.ends_with("\n\n") || plain == "\n" {
        "+"
    } else if plain.ends_with('\n') {
        ""
    } else {
        "-"
    };

    out.push_str("plain: |");
    if first_non_empty_starts_with_space {
        out.push('2');
    }
    out.push_str(chomp);
    out.push('\n');

    let body = plain.strip_suffix('\n').unwrap_or(plain);
    for line in body.split('\n') {
        if line.is_empty() {
            out.push('\n');
        } else {
            out.push_str("  ");
            out.push_str(line);
            out.push('\n');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{LyricsSource, TrackMetadata};

    fn base_track(title: &str, artist: &str) -> TrackMetadata {
        TrackMetadata {
            spotify_uri: "spotify:track:test123".to_owned(),
            track_name: title.to_owned(),
            artist_name: artist.to_owned(),
            album_name: "Portal".to_owned(),
            duration_ms: 176_457,
            is_local: false,
        }
    }

    fn w(text: &str, start_ms: u64, end_ms: u64) -> SyncedWord {
        SyncedWord {
            text: text.to_owned(),
            start_ms,
            end_ms,
            confidence: 0.95,
        }
    }

    #[test]
    fn lyricsfile_preserves_exact_trailing_spaces_in_spaced_languages() {
        let doc = LyricsDocument {
            track: base_track("Still Alive", "Jonathan Coulton"),
            sync_mode: SyncMode::WordSynced,
            source: LyricsSource::SpotifyUnsynced,
            language: Some("en".to_owned()),
            instrumental: false,
            offset_ms: 0,
            lines: vec![
                // Pre-spaced words: must preserve exact trailing spaces verbatim.
                SyncedLine {
                    start_ms: 290,
                    end_ms: 3840,
                    text: "This was a triumph.".to_owned(),
                    words: vec![
                        w("This ", 290, 536),
                        w("was ", 536, 784),
                        w("a ", 784, 923),
                        w("triumph.", 923, 3840),
                    ],
                },
                // Bare aligner tokens: exact spaces recovered from line.text.
                SyncedLine {
                    start_ms: 3840,
                    end_ms: 9010,
                    text: "I'm making a note here: HUGE SUCCESS.".to_owned(),
                    words: vec![
                        w("I'm", 3840, 4191),
                        w("making", 4191, 4713),
                        w("a", 4713, 4911),
                        w("note", 4911, 5398),
                        w("here:", 5398, 6107),
                        w("HUGE", 6107, 6629),
                        w("SUCCESS.", 6629, 9010),
                    ],
                },
            ],
            plain: "This was a triumph.\nI'm making a note here: HUGE SUCCESS.".to_owned(),
            attribution: None,
            source_label: None,
            lrclib_publish_status: crate::models::LrclibPublishStatus::NotApplicable,
        };

        let yaml = to_lyricsfile_yaml(&doc);
        assert!(yaml.starts_with("version: \"1.0\"\n"));
        assert!(yaml.contains("- text: \"This \""));
        assert!(yaml.contains("- text: \"was \""));
        assert!(yaml.contains("- text: \"a \""));
        assert!(yaml.contains("- text: \"triumph.\""));
        assert!(yaml.contains("- text: \"here: \""));

        // Round-trip through a real YAML parser to guarantee spec validity and exact spaces.
        let parsed = parse_lyricsfile_yaml(&yaml).unwrap();
        assert_eq!(parsed.version, "1.0");
        assert_eq!(parsed.metadata.title, "Still Alive");
        assert_eq!(parsed.metadata.duration_ms, Some(176_457));
        assert_eq!(parsed.lines.len(), 2);

        let line0_words: Vec<&str> = parsed.lines[0].words.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(line0_words, vec!["This ", "was ", "a ", "triumph."]);
        assert_eq!(line0_words.concat(), "This was a triumph.");

        let line1_words: Vec<&str> = parsed.lines[1].words.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(
            line1_words,
            vec!["I'm ", "making ", "a ", "note ", "here: ", "HUGE ", "SUCCESS."]
        );
        assert_eq!(line1_words.concat(), "I'm making a note here: HUGE SUCCESS.");
        assert_eq!(
            parsed.plain.as_deref(),
            Some("This was a triumph.\nI'm making a note here: HUGE SUCCESS.")
        );
    }

    #[test]
    fn lyricsfile_never_injects_spaces_for_cjk_thai_lao_khmer_myanmar() {
        let cases: &[(&str, &str, &[&str])] = &[
            // Japanese (Kanji + Hiragana + Katakana)
            ("ja", "君の名はテスト", &["君", "の", "名", "は", "テスト"]),
            // Chinese (Hanzi)
            ("zh", "你好世界", &["你好", "世界"]),
            // Thai
            ("th", "สวัสดีครับ", &["สวัสดี", "ครับ"]),
            // Lao
            ("lo", "ສະບາຍດີ", &["ສະບາຍ", "ດີ"]),
            // Khmer
            ("km", "សួស្តីកម្ពុជា", &["សួស្តី", "កម្ពុជា"]),
            // Myanmar
            ("my", "မင်္ဂလာပါ", &["မင်္ဂလာ", "ပါ"]),
        ];

        for &(lang, expected_line, tokens) in cases {
            let words: Vec<SyncedWord> = tokens
                .iter()
                .enumerate()
                .map(|(i, t)| w(t, (i as u64) * 500, ((i as u64) + 1) * 500))
                .collect();

            // Test BOTH with explicit `line.text` AND with empty `line.text` (fallback path).
            for line_text in [expected_line, ""] {
                let doc = LyricsDocument {
                    track: base_track("Multilingual", "Artist"),
                    sync_mode: SyncMode::WordSynced,
                    source: LyricsSource::LrclibPlain,
                    language: Some(lang.to_owned()),
                    instrumental: false,
                    offset_ms: 0,
                    lines: vec![SyncedLine {
                        start_ms: 0,
                        end_ms: (tokens.len() as u64) * 500,
                        words: words.clone(),
                        text: line_text.to_owned(),
                    }],
                    plain: expected_line.to_owned(),
                    attribution: None,
                    source_label: None,
                    lrclib_publish_status: crate::models::LrclibPublishStatus::NotApplicable,
                };

                let yaml = to_lyricsfile_yaml(&doc);
                let parsed = parse_lyricsfile_yaml(&yaml).unwrap();
                let parsed_words: Vec<&str> = parsed.lines[0]
                    .words
                    .iter()
                    .map(|x| x.text.as_str())
                    .collect();

                assert_eq!(
                    parsed_words, tokens,
                    "script {lang} (line_text={line_text:?}) must NOT get injected spaces"
                );
                assert_eq!(parsed_words.concat(), expected_line);
                assert!(
                    !parsed_words.iter().any(|tok| tok.contains(' ')),
                    "script {lang} unexpectedly contained ASCII space: {parsed_words:?}"
                );
            }
        }
    }

    #[test]
    fn lyricsfile_preserves_rtl_arabic_hebrew_and_bidi_controls() {
        let rtl_arabic = "\u{200F}مرحبا بالعالم";
        let rtl_mixed = "\u{200F}שלום \u{200E}Spotify\u{200F} اليوم";

        let doc = LyricsDocument {
            track: base_track("RTL Track", "Artist"),
            sync_mode: SyncMode::WordSynced,
            source: LyricsSource::External,
            language: Some("ar".to_owned()),
            instrumental: false,
            offset_ms: 0,
            lines: vec![
                SyncedLine {
                    start_ms: 1000,
                    end_ms: 3000,
                    text: rtl_arabic.to_owned(),
                    words: vec![w("\u{200F}مرحبا", 1000, 1900), w("بالعالم", 1900, 3000)],
                },
                SyncedLine {
                    start_ms: 3200,
                    end_ms: 6000,
                    text: rtl_mixed.to_owned(),
                    words: vec![
                        w("\u{200F}שלום ", 3200, 4000),
                        w("\u{200E}Spotify\u{200F} ", 4000, 5000),
                        w("اليوم", 5000, 6000),
                    ],
                },
            ],
            plain: format!("{rtl_arabic}\n{rtl_mixed}"),
            attribution: None,
            source_label: None,
            lrclib_publish_status: crate::models::LrclibPublishStatus::NotApplicable,
        };

        let yaml = to_lyricsfile_yaml(&doc);
        let parsed = parse_lyricsfile_yaml(&yaml).unwrap();

        let ar_words: Vec<&str> = parsed.lines[0].words.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(ar_words, vec!["\u{200F}مرحبا ", "بالعالم"]);
        assert_eq!(ar_words.concat(), rtl_arabic);

        let mixed_words: Vec<&str> = parsed.lines[1].words.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(
            mixed_words,
            vec!["\u{200F}שלום ", "\u{200E}Spotify\u{200F} ", "اليوم"]
        );
        assert_eq!(mixed_words.concat(), rtl_mixed);
        assert_eq!(parsed.plain.as_deref(), Some(doc.plain.as_str()));
    }

    #[test]
    fn line_synced_mode_omits_words_and_lrc_formats_timestamps_accurately() {
        let doc = LyricsDocument {
            track: base_track("Demo", "Band"),
            sync_mode: SyncMode::LineSynced,
            source: LyricsSource::UserPasted,
            language: None,
            instrumental: false,
            offset_ms: -120,
            lines: vec![
                SyncedLine {
                    start_ms: 59_996, // rounds to 01:00.00!
                    end_ms: 63_000,
                    words: vec![w("Second", 59_996, 63_000)],
                    text: "Second line".to_owned(),
                },
                SyncedLine {
                    start_ms: 12_344, // rounds to 00:12.34
                    end_ms: 15_000,
                    words: vec![w("First", 12_344, 15_000)],
                    text: "First line".to_owned(),
                },
            ],
            plain: String::new(),
            attribution: None,
            source_label: None,
            lrclib_publish_status: crate::models::LrclibPublishStatus::NotApplicable,
        };

        let yaml = to_lyricsfile_yaml(&doc);
        let parsed = parse_lyricsfile_yaml(&yaml).unwrap();
        assert!(parsed.lines.iter().all(|l| l.words.is_empty()));
        assert_eq!(parsed.metadata.offset_ms, Some(-120));

        let lrc = to_lrc(&doc);
        assert_eq!(lrc, "[00:12.34]First line\n[01:00.00]Second line");

        let lrc_meta = to_lrc_with_metadata(&doc);
        assert!(lrc_meta.contains("[ti:Demo]"));
        assert!(lrc_meta.contains("[ar:Band]"));
        assert!(lrc_meta.contains("[offset:-120]"));
        assert!(lrc_meta.ends_with("[00:12.34]First line\n[01:00.00]Second line"));
    }

    #[test]
    fn lyricsfile_handles_yaml_special_chars_mixed_scripts_and_indented_plain() {
        let doc = LyricsDocument {
            track: base_track("Quote: \"Hello\" #1 \\ test", "A: B"),
            sync_mode: SyncMode::WordSynced,
            source: LyricsSource::External,
            language: Some("en".to_owned()),
            instrumental: false,
            offset_ms: 0,
            lines: vec![SyncedLine {
                start_ms: 500,
                end_ms: 2500,
                text: "Hello 世界 \"today\": #1".to_owned(),
                words: vec![
                    w("Hello", 500, 900),
                    w("世界", 900, 1400),
                    w("\"today\":", 1400, 2000),
                    w("#1", 2000, 2500),
                ],
            }],
            plain: "  Indented line\nSecond: \"quoted\" line".to_owned(),
            attribution: None,
            source_label: None,
            lrclib_publish_status: crate::models::LrclibPublishStatus::NotApplicable,
        };

        let yaml = to_lyricsfile_yaml(&doc);
        let parsed = parse_lyricsfile_yaml(&yaml).unwrap();
        assert_eq!(parsed.metadata.title, "Quote: \"Hello\" #1 \\ test");
        assert_eq!(parsed.metadata.artist, "A: B");
        let words: Vec<&str> = parsed.lines[0].words.iter().map(|x| x.text.as_str()).collect();
        assert_eq!(words, vec!["Hello ", "世界 ", "\"today\": ", "#1"]);
        assert_eq!(words.concat(), "Hello 世界 \"today\": #1");
        assert_eq!(
            parsed.plain.as_deref(),
            Some("  Indented line\nSecond: \"quoted\" line")
        );
    }
}
