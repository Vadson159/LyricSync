//! Pure-Rust format parsers for multi-provider lyrics payloads:
//! - TTML (`<tt>` / `<p>` / `<span>` word/syllable, line, and static lyrics from Apple Music,
//!   `lrc.red`, Unison, and Better Lyrics)
//! - Standard `.lrc` and Enhanced word-timed `.elrc` (`<mm:ss.xx>word`)
//! - NetEase `YRC` word-timed karaoke format (`[start,dur](w_start,w_dur,flag)text`)
//! - KuGou Base64-encoded `.lrc`
//! - LRCLIB Lyricsfile Draft 1.0 YAML
//! - Paxsenix Apple Music JSON (`content[]` with syllable/line/static payloads)

use lyricsync_core::{
    SyncMode, SyncedLine, SyncedWord, is_spaceless_script_char, normalize_word_texts,
    parse_lyricsfile_yaml,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Quality tier of parsed or resolved lyrics, strictly ordered:
/// `Static < LineSynced < WordSynced`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LyricsQualityTier {
    Static = 0,
    LineSynced = 1,
    WordSynced = 2,
}

impl LyricsQualityTier {
    /// Returns `true` for synchronized tiers (`WordSynced` or `LineSynced`).
    #[must_use]
    pub const fn is_synced(self) -> bool {
        matches!(self, Self::WordSynced | Self::LineSynced)
    }

    /// Maps this quality tier onto [`SyncMode`] (returns `Unsynced` for `Static`).
    #[must_use]
    pub const fn sync_mode(self) -> SyncMode {
        match self {
            Self::WordSynced => SyncMode::WordSynced,
            Self::LineSynced => SyncMode::LineSynced,
            Self::Static => SyncMode::Unsynced,
        }
    }
}

/// Format-agnostic parsed lyrics produced by TTML, LRC/ELRC, YRC, KuGou, Lyricsfile, or JSON parsers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedLyrics {
    pub quality: LyricsQualityTier,
    /// Synchronized lines (empty when `quality == LyricsQualityTier::Static`).
    pub lines: Vec<SyncedLine>,
    /// Plain text lyrics (always populated when non-empty lyrics exist).
    pub plain: String,
    /// Optional BCP-47 language tag (e.g. from TTML `xml:lang` or Lyricsfile metadata).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Optional timing offset in ms (e.g. from LRC `[offset:...]`).
    #[serde(default)]
    pub offset_ms: i64,
    /// Whether the source explicitly marks the track as instrumental.
    #[serde(default)]
    pub instrumental: bool,
}

impl ParsedLyrics {
    /// Converts this parsed payload into [`SyncMode`].
    ///
    /// Guarantees an empty `lines` vector is NEVER labeled `LineSynced` or `WordSynced`.
    #[must_use]
    pub fn sync_mode(&self) -> SyncMode {
        if self.lines.is_empty() {
            return SyncMode::Unsynced;
        }
        self.quality.sync_mode()
    }

    /// Returns `true` only when `quality` is synchronized AND `lines` is non-empty.
    #[must_use]
    pub fn has_synced_lines(&self) -> bool {
        self.quality.is_synced() && !self.lines.is_empty()
    }

    /// Returns `true` when this payload carries non-empty lyric content (synced lines or plain text).
    #[must_use]
    pub fn has_non_empty_lyrics(&self) -> bool {
        !self.lines.is_empty() || !self.plain.trim().is_empty()
    }
}

// ============================================================================
// TTML Parser (Apple Music / lrc.red / Unison / Better Lyrics)
// ============================================================================

/// Parses a TTML XML lyrics document into word/syllable-synced, line-synced, or static [`ParsedLyrics`].
///
/// - Preserves exact spaces between timed `<span>` elements (e.g. `<span>Hello</span> <span>world</span>`)
///   and keeps CJK / spaceless scripts free of artificial spaces.
/// - Skips translation and romanization sub-spans (`ttm:role="x-translation"`, `"x-roman"`, `"x-romaji"`).
/// - Handles `HH:MM:SS.mmm`, `MM:SS.mmm`, `SS.mmm`, and metric suffix (`ms`/`s`/`m`/`h`) timestamps.
#[must_use]
pub fn parse_ttml(raw_xml: &str, duration_ms: Option<u64>) -> Option<ParsedLyrics> {
    let trimmed = raw_xml.trim().trim_start_matches('\u{FEFF}').trim();
    if trimmed.is_empty() {
        return None;
    }

    let doc = match roxmltree::Document::parse(trimmed) {
        Ok(d) => d,
        Err(_) => {
            // Some responses include stray text before `<tt` or after `</tt>`.
            let start = trimmed.find("<tt")?;
            let end = trimmed.rfind("</tt>")? + "</tt>".len();
            roxmltree::Document::parse(&trimmed[start..end]).ok()?
        }
    };

    let root = doc.root_element();
    let language = attr_by_local_name(root, "lang")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    let body = root
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name().eq_ignore_ascii_case("body"))
        .unwrap_or(root);

    let mut synced_lines: Vec<SyncedLine> = Vec::new();
    let mut static_lines: Vec<String> = Vec::new();
    let mut any_words = false;

    for node in body.descendants() {
        if !node.is_element() || !node.tag_name().name().eq_ignore_ascii_case("p") {
            continue;
        }
        if is_skipped_ttml_role(node) {
            continue;
        }

        let p_begin = attr_by_local_name(node, "begin").and_then(parse_ttml_timestamp);
        let p_end = attr_by_local_name(node, "end").and_then(parse_ttml_timestamp);

        let mut words: Vec<SyncedWord> = Vec::new();
        let mut pending_inter = String::new();
        let has_non_bg_timed = node_has_non_bg_timed_spans(node);
        collect_ttml_word_spans(node, !has_non_bg_timed, &mut words, &mut pending_inter);

        // Attach any trailing non-whitespace punctuation outside the final `<span>`.
        if !pending_inter.is_empty() {
            let cleaned_tail = clean_trailing_inter_text(&pending_inter);
            if !cleaned_tail.is_empty()
                && let Some(last) = words.last_mut()
            {
                last.text.push_str(&cleaned_tail);
            }
        }

        if !words.is_empty() {
            any_words = true;
            let text: String = words.iter().map(|w| w.text.as_str()).collect();
            let trimmed_text = text.trim();
            if trimmed_text.is_empty() {
                continue;
            }
            let start_ms = p_begin.unwrap_or_else(|| words.first().map_or(0, |w| w.start_ms));
            let end_ms = p_end
                .filter(|&e| e > start_ms)
                .unwrap_or_else(|| words.last().map_or(0, |w| w.end_ms));
            synced_lines.push(SyncedLine {
                start_ms,
                end_ms,
                words,
                text,
            });
            continue;
        }

        // No word-level timed spans inside `<p>` -> extract line text (handling `<br/>`).
        let mut plain_buf = String::new();
        collect_ttml_plain_text(node, !has_non_bg_timed, &mut plain_buf);

        let line_segments: Vec<String> = plain_buf
            .split('\n')
            .map(collapse_ttml_inline_whitespace)
            .filter(|s| !s.is_empty())
            .collect();

        if line_segments.is_empty() {
            continue;
        }

        if let Some(start_ms) = p_begin {
            let joined = line_segments.join(" ");
            let end_ms = p_end.filter(|&e| e > start_ms).unwrap_or(0);
            synced_lines.push(SyncedLine {
                start_ms,
                end_ms,
                words: Vec::new(),
                text: joined,
            });
        } else {
            static_lines.extend(line_segments);
        }
    }

    if !synced_lines.is_empty() {
        let lines = finalize_synced_lines(synced_lines, duration_ms);
        if lines.is_empty() {
            return None;
        }
        let plain = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let quality = if any_words && lines.iter().any(|l| !l.words.is_empty()) {
            LyricsQualityTier::WordSynced
        } else {
            LyricsQualityTier::LineSynced
        };
        return Some(ParsedLyrics {
            quality,
            lines,
            plain,
            language,
            offset_ms: 0,
            instrumental: false,
        });
    }

    if !static_lines.is_empty() {
        let plain = static_lines.join("\n");
        return Some(ParsedLyrics {
            quality: LyricsQualityTier::Static,
            lines: Vec::new(),
            plain,
            language,
            offset_ms: 0,
            instrumental: false,
        });
    }

    None
}

fn attr_by_local_name<'a>(node: roxmltree::Node<'a, 'a>, local: &str) -> Option<&'a str> {
    node.attributes()
        .find(|a| a.name().eq_ignore_ascii_case(local))
        .map(|a| a.value())
}

fn is_skipped_ttml_role(node: roxmltree::Node<'_, '_>) -> bool {
    let Some(role) = attr_by_local_name(node, "role") else {
        return false;
    };
    let lower = role.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "x-translation" | "x-roman" | "x-romaji" | "x-transliteration"
    )
}

fn is_bg_ttml_role(node: roxmltree::Node<'_, '_>) -> bool {
    attr_by_local_name(node, "role")
        .is_some_and(|r| r.trim().eq_ignore_ascii_case("x-bg"))
}

fn node_has_non_bg_timed_spans(node: roxmltree::Node<'_, '_>) -> bool {
    for child in node.children() {
        if !child.is_element() {
            continue;
        }
        if is_skipped_ttml_role(child) || is_bg_ttml_role(child) {
            continue;
        }
        if child.tag_name().name().eq_ignore_ascii_case("span")
            && attr_by_local_name(child, "begin")
                .and_then(parse_ttml_timestamp)
                .is_some()
        {
            return true;
        }
        if node_has_non_bg_timed_spans(child) {
            return true;
        }
    }
    false
}

fn has_timed_span_descendant(node: roxmltree::Node<'_, '_>, include_bg: bool) -> bool {
    for child in node.children() {
        if !child.is_element() {
            continue;
        }
        if is_skipped_ttml_role(child) || (!include_bg && is_bg_ttml_role(child)) {
            continue;
        }
        if child.tag_name().name().eq_ignore_ascii_case("span")
            && attr_by_local_name(child, "begin")
                .and_then(parse_ttml_timestamp)
                .is_some()
        {
            return true;
        }
        if has_timed_span_descendant(child, include_bg) {
            return true;
        }
    }
    false
}

fn collect_ttml_word_spans(
    parent: roxmltree::Node<'_, '_>,
    include_bg: bool,
    words: &mut Vec<SyncedWord>,
    pending_inter: &mut String,
) {
    for child in parent.children() {
        if child.is_text() {
            if let Some(txt) = child.text() {
                pending_inter.push_str(txt);
            }
            continue;
        }
        if !child.is_element() {
            continue;
        }
        if is_skipped_ttml_role(child) || (!include_bg && is_bg_ttml_role(child)) {
            continue;
        }

        let tag = child.tag_name().name();
        if tag.eq_ignore_ascii_case("br") {
            pending_inter.push(' ');
            continue;
        }

        if tag.eq_ignore_ascii_case("span") {
            if has_timed_span_descendant(child, include_bg) {
                collect_ttml_word_spans(child, include_bg, words, pending_inter);
                continue;
            }

            if let Some(begin_ms) = attr_by_local_name(child, "begin").and_then(parse_ttml_timestamp)
            {
                let end_ms = attr_by_local_name(child, "end")
                    .and_then(parse_ttml_timestamp)
                    .filter(|&e| e > begin_ms)
                    .unwrap_or(0);

                let mut span_text = String::new();
                collect_ttml_plain_text(child, include_bg, &mut span_text);
                // Normalize embedded newlines inside a single span to space while preserving
                // explicit leading/trailing spaces carried inside the span text.
                let span_text = normalize_span_internal_newlines(&span_text);
                if span_text.is_empty() {
                    continue;
                }

                let mut next_text = span_text;
                if words.is_empty() {
                    // Only preserve non-whitespace leading punctuation before the first span;
                    // drop XML indentation whitespace.
                    let leading = clean_leading_inter_text(pending_inter);
                    if !leading.is_empty() {
                        next_text.insert_str(0, &leading);
                    }
                } else if !pending_inter.is_empty() {
                    let prev_text = &words.last().expect("non-empty").text;
                    let bridge = resolve_inter_span_text(prev_text, pending_inter, &next_text);
                    if !bridge.is_empty()
                        && let Some(prev) = words.last_mut()
                    {
                        prev.text.push_str(&bridge);
                    }
                }
                pending_inter.clear();

                words.push(SyncedWord {
                    text: next_text,
                    start_ms: begin_ms,
                    end_ms,
                    confidence: 1.0,
                });
                continue;
            }
        }

        // Recurse into untimed wrapper elements (e.g. nested untimed `<span>`).
        collect_ttml_word_spans(child, include_bg, words, pending_inter);
    }
}

fn collect_ttml_plain_text(
    parent: roxmltree::Node<'_, '_>,
    include_bg: bool,
    out: &mut String,
) {
    for child in parent.children() {
        if child.is_text() {
            if let Some(txt) = child.text() {
                out.push_str(txt);
            }
        } else if child.is_element() {
            if is_skipped_ttml_role(child) || (!include_bg && is_bg_ttml_role(child)) {
                continue;
            }
            if child.tag_name().name().eq_ignore_ascii_case("br") {
                out.push('\n');
            } else {
                collect_ttml_plain_text(child, include_bg, out);
            }
        }
    }
}

fn normalize_span_internal_newlines(s: &str) -> String {
    if !s.contains(['\n', '\r', '\t']) {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if matches!(ch, '\n' | '\r' | '\t') {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            prev_ws = ch == ' ';
            out.push(ch);
        }
    }
    out
}

fn clean_leading_inter_text(raw: &str) -> String {
    let trimmed = raw.trim_start_matches(|c: char| c.is_whitespace());
    if trimmed.is_empty() {
        return String::new();
    }
    normalize_span_internal_newlines(trimmed)
}

fn clean_trailing_inter_text(raw: &str) -> String {
    let trimmed = raw.trim_end_matches(|c: char| c.is_whitespace());
    if trimmed.is_empty() {
        return String::new();
    }
    normalize_span_internal_newlines(trimmed)
}

/// Resolves the text node between two adjacent timed `<span>` elements:
/// - Non-whitespace inter-span text (e.g. `", "`, `" - "`) is preserved cleanly.
/// - Explicit horizontal space (`" "`) without newlines is preserved verbatim unless adjacent
///   spans already have boundary whitespace.
/// - Pretty-printed XML indentation containing `\n`/`\r` is ignored between spaceless-script
///   characters (CJK, Kana, Thai, Lao, Khmer, Myanmar) so artificial spaces are NEVER injected,
///   and collapsed to `" "` between spaced-script word spans when appropriate.
fn resolve_inter_span_text(prev: &str, inter: &str, next: &str) -> String {
    if inter.is_empty() {
        return String::new();
    }

    let has_non_ws = inter.chars().any(|c| !c.is_whitespace());
    if has_non_ws {
        return normalize_span_internal_newlines(inter);
    }

    // Pure whitespace between spans.
    if prev.chars().last().is_some_and(char::is_whitespace)
        || next.chars().next().is_some_and(char::is_whitespace)
    {
        return String::new();
    }

    let has_newline = inter.contains(['\n', '\r']);
    if !has_newline {
        // Explicit inline space between `<span>` elements (e.g. `<span>Hello</span> <span>world</span>`).
        return " ".to_owned();
    }

    // Pretty-printed XML formatting whitespace (`\n    `):
    // Never inject spaces adjacent to spaceless scripts (CJK, Kana, Thai, Lao, Khmer, Myanmar).
    let prev_ch = prev.chars().rev().find(|c| !c.is_whitespace());
    let next_ch = next.chars().find(|c| !c.is_whitespace());
    if let (Some(p), Some(n)) = (prev_ch, next_ch) {
        if is_spaceless_script_char(p) || is_spaceless_script_char(n) {
            return String::new();
        }
        if matches!(p, '(' | '[' | '{' | '«' | '“' | '‘' | '¡' | '¿' | '-') {
            return String::new();
        }
        if matches!(
            n,
            ',' | '.' | '!' | '?' | ';' | ':' | ')' | ']' | '}' | '»' | '”' | '’' | '،' | '؛' | '؟'
        ) {
            return String::new();
        }
        return " ".to_owned();
    }

    String::new()
}

fn collapse_ttml_inline_whitespace(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_space = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                let prev_spaceless = out.chars().last().is_some_and(is_spaceless_script_char);
                let next_spaceless = is_spaceless_script_char(ch);
                if !(prev_spaceless && next_spaceless) {
                    out.push(' ');
                }
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Parses TTML clock or offset time expressions into integer milliseconds:
/// - `HH:MM:SS.mmm` / `HH:MM:SS`
/// - `MM:SS.mmm` / `MM:SS`
/// - `SS.mmm` / `SS`
/// - Metric offsets: `1234ms`, `12.5s`, `1.5m`, `0.5h`
#[must_use]
pub fn parse_ttml_timestamp(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }

    // Metric suffix forms: `ms`, `s`, `m`, `h`
    if let Some(num) = s.strip_suffix("ms") {
        let v: f64 = num.trim().parse().ok()?;
        return (v.is_finite() && v >= 0.0).then_some(v.round() as u64);
    }
    if let Some(num) = s.strip_suffix('s') {
        let v: f64 = num.trim().parse().ok()?;
        return (v.is_finite() && v >= 0.0).then_some((v * 1000.0).round() as u64);
    }
    if let Some(num) = s.strip_suffix('m') {
        let v: f64 = num.trim().parse().ok()?;
        return (v.is_finite() && v >= 0.0).then_some((v * 60_000.0).round() as u64);
    }
    if let Some(num) = s.strip_suffix('h') {
        let v: f64 = num.trim().parse().ok()?;
        return (v.is_finite() && v >= 0.0).then_some((v * 3_600_000.0).round() as u64);
    }

    // Clock time forms (`HH:MM:SS.fff`, `MM:SS.fff`, `SS.fff`)
    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        1 => {
            let secs: f64 = parts[0].parse().ok()?;
            (secs.is_finite() && secs >= 0.0).then_some((secs * 1000.0).round() as u64)
        }
        2 => {
            let mins: u64 = parts[0].parse().ok()?;
            let secs: f64 = parts[1].parse().ok()?;
            if !secs.is_finite() || secs < 0.0 {
                return None;
            }
            Some(mins.saturating_mul(60_000).saturating_add((secs * 1000.0).round() as u64))
        }
        3 => {
            let hours: u64 = parts[0].parse().ok()?;
            let mins: u64 = parts[1].parse().ok()?;
            let secs: f64 = parts[2].parse().ok()?;
            if !secs.is_finite() || secs < 0.0 {
                return None;
            }
            Some(
                hours
                    .saturating_mul(3_600_000)
                    .saturating_add(mins.saturating_mul(60_000))
                    .saturating_add((secs * 1000.0).round() as u64),
            )
        }
        _ => None,
    }
}

// ============================================================================
// Standard `.lrc` & Enhanced Word-Timed `.elrc` Parser
// ============================================================================

/// Parses standard `.lrc` (`[mm:ss.xx]line`) and enhanced word-timed `.elrc`
/// (`[mm:ss.xx]<mm:ss.xx>word <mm:ss.xx>word<mm:ss.xx>`) into [`ParsedLyrics`].
///
/// Returns `None` when no valid `[mm:ss...]` timestamps are found.
#[must_use]
pub fn parse_lrc_or_elrc(raw: &str, duration_ms: Option<u64>) -> Option<ParsedLyrics> {
    let cleaned = raw
        .trim_start_matches('\u{FEFF}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut offset_ms: i64 = 0;
    let mut entries: Vec<SyncedLine> = Vec::new();
    let mut has_words = false;

    for raw_line in cleaned.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Check `[offset:+/-ms]` tag.
        if let Some(inner) = trimmed.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
            if let Some((k, v)) = inner.split_once(':') {
                let k_lower = k.trim().to_ascii_lowercase();
                if k_lower == "offset" {
                    if let Ok(parsed) = v.trim().parse::<i64>() {
                        offset_ms = parsed;
                    }
                    continue;
                }
                if matches!(
                    k_lower.as_str(),
                    "ti" | "ar" | "al" | "au" | "by" | "re" | "ve" | "length" | "id" | "hash"
                ) {
                    continue;
                }
            }
        }

        // Extract one or more leading `[mm:ss.xx]` timestamps (repeated chorus timestamps).
        let mut timestamps: Vec<u64> = Vec::new();
        let mut rest = trimmed;
        while let Some((ts_ms, after)) = parse_leading_bracket_lrc_timestamp(rest) {
            timestamps.push(ts_ms);
            rest = after;
        }
        if timestamps.is_empty() {
            continue;
        }

        let body = rest.trim_start();
        if body.is_empty() || is_cjk_credit_line(body) {
            continue;
        }

        let (parsed_words, explicit_end_ms, line_text) = if body.contains('<') {
            parse_elrc_inline_words(body, timestamps[0])
        } else {
            (Vec::new(), None, body.trim().to_owned())
        };

        if line_text.trim().is_empty() {
            continue;
        }

        if !parsed_words.is_empty() {
            has_words = true;
        }

        let first_ts = timestamps[0];
        for (idx, &start_ms) in timestamps.iter().enumerate() {
            let shifted_words = if idx == 0 || parsed_words.is_empty() {
                parsed_words.clone()
            } else {
                let delta = start_ms as i64 - first_ts as i64;
                parsed_words
                    .iter()
                    .map(|w| SyncedWord {
                        text: w.text.clone(),
                        start_ms: (w.start_ms as i64 + delta).max(0) as u64,
                        end_ms: if w.end_ms > 0 {
                            (w.end_ms as i64 + delta).max(0) as u64
                        } else {
                            0
                        },
                        confidence: w.confidence,
                    })
                    .collect()
            };

            let end_ms = if idx == 0 {
                explicit_end_ms.unwrap_or(0)
            } else if let Some(exp) = explicit_end_ms {
                let delta = start_ms as i64 - first_ts as i64;
                (exp as i64 + delta).max(0) as u64
            } else {
                0
            };

            entries.push(SyncedLine {
                start_ms,
                end_ms,
                words: shifted_words,
                text: line_text.clone(),
            });
        }
    }

    let lines = finalize_synced_lines(entries, duration_ms);
    if lines.is_empty() {
        return None;
    }

    let plain = lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let quality = if has_words && lines.iter().any(|l| !l.words.is_empty()) {
        LyricsQualityTier::WordSynced
    } else {
        LyricsQualityTier::LineSynced
    };

    Some(ParsedLyrics {
        quality,
        lines,
        plain,
        language: None,
        offset_ms,
        instrumental: false,
    })
}

fn parse_leading_bracket_lrc_timestamp(s: &str) -> Option<(u64, &str)> {
    let rest = s.strip_prefix('[')?;
    let close = rest.find(']')?;
    let inside = &rest[..close];
    let ts_ms = parse_lrc_clock(inside)?;
    Some((ts_ms, &rest[close + 1..]))
}

fn parse_lrc_clock(inside: &str) -> Option<u64> {
    let s = inside.trim();
    let (mins_str, sec_part) = s.split_once(':')?;
    if mins_str.is_empty()
        || mins_str.len() > 3
        || !mins_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let mins: u64 = mins_str.parse().ok()?;

    let (secs_str, frac_opt) = if let Some((a, b)) = sec_part.split_once('.') {
        (a, Some(b))
    } else if let Some((a, b)) = sec_part.split_once(':') {
        (a, Some(b))
    } else {
        (sec_part, None)
    };

    if secs_str.is_empty()
        || secs_str.len() > 2
        || !secs_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let secs: u64 = secs_str.parse().ok()?;

    let frac_ms: u64 = match frac_opt {
        None => 0,
        Some(f) if !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()) => match f.len() {
            1 => f.parse::<u64>().ok()? * 100,
            2 => f.parse::<u64>().ok()? * 10,
            _ => f[..3].parse::<u64>().ok()?,
        },
        Some(_) => return None,
    };

    Some(
        mins.saturating_mul(60_000)
            .saturating_add(secs.saturating_mul(1_000))
            .saturating_add(frac_ms),
    )
}

/// Parses inline `<mm:ss.xx>word` tags from an ELRC line body.
/// Returns `(words, optional_trailing_end_ms, full_line_text)`.
fn parse_elrc_inline_words(body: &str, line_start_ms: u64) -> (Vec<SyncedWord>, Option<u64>, String) {
    let mut tags: Vec<(usize, usize, u64)> = Vec::new();
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'<'
            && let Some(rel_close) = body[i + 1..].find('>')
        {
            let close_idx = i + 1 + rel_close;
            let inside = &body[i + 1..close_idx];
            if let Some(ts_ms) = parse_lrc_clock(inside) {
                tags.push((i, close_idx + 1, ts_ms));
                i = close_idx + 1;
                continue;
            }
        }
        i += 1;
    }

    if tags.is_empty() {
        return (Vec::new(), None, body.trim().to_owned());
    }

    let mut words: Vec<SyncedWord> = Vec::new();
    let mut trailing_end_ms: Option<u64> = None;

    // Optional untagged leading text before the first `<mm:ss.xx>`.
    let leading = &body[..tags[0].0];
    if !leading.trim().is_empty() {
        words.push(SyncedWord {
            text: leading.to_owned(),
            start_ms: line_start_ms,
            end_ms: tags[0].2,
            confidence: 1.0,
        });
    }

    for (idx, &(_, text_start, ts_ms)) in tags.iter().enumerate() {
        let text_end = tags.get(idx + 1).map_or(body.len(), |t| t.0);
        let segment = &body[text_start..text_end];
        if segment.is_empty() {
            // Trailing `<mm:ss.xx>` with no following text marks the exact end timestamp.
            if idx + 1 == tags.len() {
                trailing_end_ms = Some(ts_ms);
                if let Some(last) = words.last_mut()
                    && ts_ms > last.start_ms
                {
                    last.end_ms = ts_ms;
                }
            }
            continue;
        }
        let end_ms = tags
            .get(idx + 1)
            .map(|t| t.2)
            .filter(|&next_ts| next_ts > ts_ms)
            .unwrap_or(0);
        words.push(SyncedWord {
            text: segment.to_owned(),
            start_ms: ts_ms,
            end_ms,
            confidence: 1.0,
        });
    }

    if words.is_empty() {
        return (Vec::new(), trailing_end_ms, String::new());
    }

    // Trim trailing horizontal whitespace on the final word only (keep inter-word trailing spaces).
    if let Some(last) = words.last_mut() {
        let trimmed_end = last.text.trim_end().to_owned();
        last.text = trimmed_end;
    }
    words.retain(|w| !w.text.is_empty());

    let line_text: String = words.iter().map(|w| w.text.as_str()).collect();
    (words, trailing_end_ms, line_text)
}

// ============================================================================
// NetEase `YRC` Word-Timed Karaoke Parser
// ============================================================================

/// Parses NetEase Cloud Music `YRC` word-timed lyrics:
/// `[line_start_ms,line_dur_ms](word_start_ms,word_dur_ms,flag)word...`
#[must_use]
pub fn parse_netease_yrc(raw: &str, duration_ms: Option<u64>) -> Option<ParsedLyrics> {
    let cleaned = raw
        .trim_start_matches('\u{FEFF}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut entries: Vec<SyncedLine> = Vec::new();
    let mut any_words = false;

    for raw_line in cleaned.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || (trimmed.starts_with('{') && trimmed.ends_with('}')) {
            continue;
        }

        let Some((line_start_ms, line_dur_ms, body)) = parse_yrc_line_header(trimmed) else {
            continue;
        };
        let line_end_ms = line_start_ms.saturating_add(line_dur_ms);

        let words = parse_yrc_word_tokens(body);
        if words.is_empty() {
            continue;
        }

        let line_text: String = words.iter().map(|w| w.text.as_str()).collect();
        if line_text.trim().is_empty() || is_cjk_credit_line(line_text.trim()) {
            continue;
        }

        any_words = true;
        entries.push(SyncedLine {
            start_ms: line_start_ms,
            end_ms: line_end_ms,
            words,
            text: line_text,
        });
    }

    let lines = finalize_synced_lines(entries, duration_ms);
    if !any_words || lines.is_empty() {
        return None;
    }

    let plain = lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    Some(ParsedLyrics {
        quality: LyricsQualityTier::WordSynced,
        lines,
        plain,
        language: None,
        offset_ms: 0,
        instrumental: false,
    })
}

fn parse_yrc_line_header(s: &str) -> Option<(u64, u64, &str)> {
    let rest = s.strip_prefix('[')?;
    let close = rest.find(']')?;
    let inside = &rest[..close];
    let (a, b) = inside.split_once(',')?;
    let start_ms: u64 = a.trim().parse().ok()?;
    let dur_ms: u64 = b.trim().parse().ok()?;
    Some((start_ms, dur_ms, &rest[close + 1..]))
}

/// Scans `(start_ms,dur_ms,flag)text` tokens accurately even when `text` itself contains parentheses.
fn parse_yrc_word_tokens(body: &str) -> Vec<SyncedWord> {
    let mut markers: Vec<(usize, usize, u64, u64)> = Vec::new();
    let bytes = body.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'('
            && let Some((end_exclusive, w_start, w_dur)) = try_parse_yrc_word_tuple(&body[i..])
        {
            markers.push((i, i + end_exclusive, w_start, w_dur));
            i += end_exclusive;
            continue;
        }
        i += 1;
    }

    let mut words = Vec::with_capacity(markers.len());
    for (idx, &(_, text_start, w_start, w_dur)) in markers.iter().enumerate() {
        let text_end = markers.get(idx + 1).map_or(body.len(), |m| m.0);
        let text = &body[text_start..text_end];
        if text.is_empty() {
            continue;
        }
        words.push(SyncedWord {
            text: text.to_owned(),
            start_ms: w_start,
            end_ms: w_start.saturating_add(w_dur),
            confidence: 1.0,
        });
    }

    words
}

fn try_parse_yrc_word_tuple(slice: &str) -> Option<(usize, u64, u64)> {
    let rest = slice.strip_prefix('(')?;
    let close = rest.find(')')?;
    let inside = &rest[..close];
    let mut parts = inside.split(',');
    let start_ms: u64 = parts.next()?.trim().parse().ok()?;
    let dur_ms: u64 = parts.next()?.trim().parse().ok()?;
    // 3rd field is the YRC flag (integer, usually 0)
    let _flag: i64 = parts.next()?.trim().parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((close + 2, start_ms, dur_ms))
}

// ============================================================================
// KuGou Base64 LRC & Lyricsfile Draft 1.0 YAML & Paxsenix Apple Music Parsers
// ============================================================================

/// Decodes a KuGou Base64-encoded LRC (or plain LRC) string and parses it into [`ParsedLyrics`].
#[must_use]
pub fn parse_kugou_base64_lrc(raw: &str, duration_ms: Option<u64>) -> Option<ParsedLyrics> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    if trimmed.contains('[') && trimmed.contains(']') {
        return parse_lrc_or_elrc(trimmed, duration_ms);
    }

    let decoded = decode_base64_utf8_lenient(trimmed)?;
    parse_lrc_or_elrc(&decoded, duration_ms)
}

/// Parses a Lyricsfile Draft 1.0 YAML document (e.g. from LRCLIB's `lyricsfile` field) into [`ParsedLyrics`].
#[must_use]
pub fn parse_lyricsfile_to_parsed(yaml: &str, duration_ms: Option<u64>) -> Option<ParsedLyrics> {
    let doc = parse_lyricsfile_yaml(yaml).ok()?;
    let instrumental = doc.metadata.instrumental.unwrap_or(false);
    let offset_ms = doc.metadata.offset_ms.unwrap_or(0);
    let language = doc.metadata.language.clone();

    let mut any_words = false;
    let mut lines: Vec<SyncedLine> = Vec::with_capacity(doc.lines.len());
    for line in doc.lines {
        let mut words: Vec<SyncedWord> = line
            .words
            .into_iter()
            .map(|w| SyncedWord {
                text: w.text,
                start_ms: w.start_ms,
                end_ms: w.end_ms.unwrap_or(0),
                confidence: 1.0,
            })
            .collect();
        if !words.is_empty() {
            any_words = true;
            let normalized = normalize_word_texts(&line.text, &words);
            for (w, norm_text) in words.iter_mut().zip(normalized) {
                w.text = norm_text;
            }
        }
        lines.push(SyncedLine {
            start_ms: line.start_ms,
            end_ms: line.end_ms.unwrap_or(0),
            words,
            text: line.text,
        });
    }

    let finalized = finalize_synced_lines(lines, duration_ms.or(doc.metadata.duration_ms));
    let plain = doc
        .plain
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| {
            finalized
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        });

    if !finalized.is_empty() {
        let quality = if any_words && finalized.iter().any(|l| !l.words.is_empty()) {
            LyricsQualityTier::WordSynced
        } else {
            LyricsQualityTier::LineSynced
        };
        return Some(ParsedLyrics {
            quality,
            lines: finalized,
            plain,
            language,
            offset_ms,
            instrumental: false,
        });
    }

    if !plain.trim().is_empty() && !instrumental {
        return Some(ParsedLyrics {
            quality: LyricsQualityTier::Static,
            lines: Vec::new(),
            plain: plain.trim().to_owned(),
            language,
            offset_ms,
            instrumental: false,
        });
    }

    None
}

/// Parses a Paxsenix Apple Music JSON response (`https://lyrics.paxsenix.org/apple-music/lyrics?id=...`)
/// into word/syllable-synced, line-synced, or static [`ParsedLyrics`].
#[must_use]
pub fn parse_paxsenix_apple_music(json: &Value, duration_ms: Option<u64>) -> Option<ParsedLyrics> {
    // 1. Direct TTML / ELRC / LRC string fields if returned by the endpoint.
    for key in ["ttml", "elrc", "lrc"] {
        if let Some(s) = json
            .get(key)
            .or_else(|| json.get("data").and_then(|d| d.get(key)))
            .and_then(Value::as_str)
            && let Some(parsed) = parse_any_lyrics_payload(s, duration_ms)
        {
            return Some(parsed);
        }
    }

    // 2. Structured `content` array (Paxsenix Apple Music primary schema).
    let content = json
        .get("content")
        .or_else(|| json.get("data").and_then(|d| d.get("content")))
        .and_then(Value::as_array)?;

    if content.is_empty() {
        return None;
    }

    let type_hint = json
        .get("type")
        .or_else(|| json.get("data").and_then(|d| d.get("type")))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();

    let is_static_hint = type_hint == "static" || type_hint == "plain" || type_hint == "unsynced";
    let timestamps_are_seconds = detect_paxsenix_seconds_scale(content, duration_ms);

    let mut synced_lines: Vec<SyncedLine> = Vec::new();
    let mut static_lines: Vec<String> = Vec::new();
    let mut any_words = false;

    for item in content {
        let Some(obj) = item.as_object() else {
            if let Some(s) = item.as_str() {
                let t = s.trim();
                if !t.is_empty() {
                    static_lines.push(t.to_owned());
                }
            }
            continue;
        };

        // Skip secondary background-only lines if marked explicitly as pure translation.
        if obj
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t.eq_ignore_ascii_case("translation"))
        {
            continue;
        }

        let line_start = extract_paxsenix_ts(obj.get("timestamp"), timestamps_are_seconds);
        let line_end = extract_paxsenix_ts(obj.get("endtime"), timestamps_are_seconds);

        let mut words: Vec<SyncedWord> = Vec::new();
        let mut line_text = String::new();

        // Schema A: `text` is an array of syllable objects `[{ text, timestamp, endtime, part }]`.
        if let Some(arr) = obj.get("text").and_then(Value::as_array) {
            words = parse_paxsenix_syllable_array(arr, timestamps_are_seconds);
            line_text = words.iter().map(|w| w.text.as_str()).collect();
        } else if let Some(s) = obj.get("text").and_then(Value::as_str) {
            line_text = s.trim().to_owned();
            // Schema B: `text` is a string alongside a `syllables` array.
            if let Some(syls) = obj.get("syllables").and_then(Value::as_array)
                && !syls.is_empty()
            {
                let mut parsed_syls = parse_paxsenix_syllable_array(syls, timestamps_are_seconds);
                if !parsed_syls.is_empty() {
                    if !line_text.is_empty() {
                        let norm = normalize_word_texts(&line_text, &parsed_syls);
                        for (w, t) in parsed_syls.iter_mut().zip(norm) {
                            w.text = t;
                        }
                    }
                    words = parsed_syls;
                }
            }
        }

        if line_text.trim().is_empty() {
            continue;
        }

        if is_static_hint || (line_start.is_none() && words.is_empty()) {
            static_lines.push(line_text.trim().to_owned());
            continue;
        }

        if !words.is_empty() {
            any_words = true;
        }
        let start_ms = line_start.unwrap_or_else(|| words.first().map_or(0, |w| w.start_ms));
        let end_ms = line_end
            .filter(|&e| e > start_ms)
            .unwrap_or_else(|| words.last().map_or(0, |w| w.end_ms));

        synced_lines.push(SyncedLine {
            start_ms,
            end_ms,
            words,
            text: line_text,
        });
    }

    if !synced_lines.is_empty() {
        let lines = finalize_synced_lines(synced_lines, duration_ms);
        if lines.is_empty() {
            return None;
        }
        let plain = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let quality = if any_words && lines.iter().any(|l| !l.words.is_empty()) {
            LyricsQualityTier::WordSynced
        } else {
            LyricsQualityTier::LineSynced
        };
        return Some(ParsedLyrics {
            quality,
            lines,
            plain,
            language: None,
            offset_ms: 0,
            instrumental: false,
        });
    }

    if !static_lines.is_empty() {
        return Some(ParsedLyrics {
            quality: LyricsQualityTier::Static,
            lines: Vec::new(),
            plain: static_lines.join("\n"),
            language: None,
            offset_ms: 0,
            instrumental: false,
        });
    }

    None
}

fn detect_paxsenix_seconds_scale(content: &[Value], duration_ms: Option<u64>) -> bool {
    let mut max_val = 0.0f64;
    let mut has_fractional = false;

    for item in content {
        for key in ["timestamp", "endtime"] {
            if let Some(v) = item.get(key).and_then(Value::as_f64)
                && v.is_finite()
                && v > 0.0
            {
                if v.fract().abs() > 1e-6 {
                    has_fractional = true;
                }
                if v > max_val {
                    max_val = v;
                }
            }
        }
        if let Some(arr) = item
            .get("text")
            .and_then(Value::as_array)
            .or_else(|| item.get("syllables").and_then(Value::as_array))
        {
            for syl in arr {
                for key in ["timestamp", "endtime"] {
                    if let Some(v) = syl.get(key).and_then(Value::as_f64)
                        && v.is_finite()
                        && v > 0.0
                    {
                        if v.fract().abs() > 1e-6 {
                            has_fractional = true;
                        }
                        if v > max_val {
                            max_val = v;
                        }
                    }
                }
            }
        }
    }

    if has_fractional {
        return true;
    }
    if max_val <= 0.0 {
        return false;
    }
    if let Some(dur_ms) = duration_ms
        && dur_ms >= 10_000
    {
        // If max timestamp is <= 2x track duration in seconds (and << track duration in ms), it's seconds.
        let dur_secs = dur_ms as f64 / 1000.0;
        if max_val <= dur_secs * 1.5 && max_val < dur_ms as f64 / 10.0 {
            return true;
        }
    }
    false
}

fn extract_paxsenix_ts(val: Option<&Value>, is_seconds: bool) -> Option<u64> {
    let v = val?;
    let raw = if let Some(n) = v.as_f64() {
        n
    } else {
        v.as_str()?.trim().parse::<f64>().ok()?
    };
    if !raw.is_finite() || raw < 0.0 {
        return None;
    }
    if is_seconds {
        Some((raw * 1000.0).round() as u64)
    } else {
        Some(raw.round() as u64)
    }
}

fn parse_paxsenix_syllable_array(arr: &[Value], is_seconds: bool) -> Vec<SyncedWord> {
    struct RawSyl {
        text: String,
        start_ms: u64,
        end_ms: u64,
        part: bool,
    }

    let mut raw_list: Vec<RawSyl> = Vec::with_capacity(arr.len());
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(text) = obj.get("text").and_then(Value::as_str) else {
            continue;
        };
        if text.is_empty() {
            continue;
        }
        let Some(start_ms) = extract_paxsenix_ts(obj.get("timestamp"), is_seconds) else {
            continue;
        };
        let end_ms = extract_paxsenix_ts(obj.get("endtime"), is_seconds)
            .filter(|&e| e > start_ms)
            .unwrap_or(0);
        let part = obj.get("part").and_then(Value::as_bool).unwrap_or(false);
        raw_list.push(RawSyl {
            text: text.to_owned(),
            start_ms,
            end_ms,
            part,
        });
    }

    let mut words: Vec<SyncedWord> = Vec::with_capacity(raw_list.len());
    for i in 0..raw_list.len() {
        let mut text = raw_list[i].text.clone();
        if i + 1 < raw_list.len() && !raw_list[i].part {
            let next_text = &raw_list[i + 1].text;
            let needs_space = !text.chars().last().is_some_and(char::is_whitespace)
                && !next_text.chars().next().is_some_and(char::is_whitespace)
                && !text.ends_with('-')
                && text
                    .chars()
                    .last()
                    .is_some_and(|c| !is_spaceless_script_char(c))
                && next_text
                    .chars()
                    .next()
                    .is_some_and(|c| !is_spaceless_script_char(c))
                && !next_text.chars().next().is_some_and(|c| {
                    matches!(c, ',' | '.' | '!' | '?' | ';' | ':' | ')' | ']' | '}' | '’' | '\'')
                });
            if needs_space {
                text.push(' ');
            }
        }
        words.push(SyncedWord {
            text,
            start_ms: raw_list[i].start_ms,
            end_ms: raw_list[i].end_ms,
            confidence: 1.0,
        });
    }

    words
}

// ============================================================================
// Auto-Detecting Payload Parser & Shared Helpers
// ============================================================================

/// Automatically detects and parses TTML, Lyricsfile Draft 1.0 YAML, NetEase YRC,
/// LRC/ELRC, Base64-encoded LRC/TTML, or plain static lyrics.
#[must_use]
pub fn parse_any_lyrics_payload(raw: &str, duration_ms: Option<u64>) -> Option<ParsedLyrics> {
    let trimmed = raw.trim().trim_start_matches('\u{FEFF}').trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. TTML XML
    if trimmed.contains("<tt") || trimmed.contains("</tt>") || (trimmed.contains("<p ") && trimmed.contains("</p>")) {
        if let Some(parsed) = parse_ttml(trimmed, duration_ms) {
            return Some(parsed);
        }
    }

    // 2. Lyricsfile Draft 1.0 YAML
    if trimmed.starts_with("version:") && trimmed.contains("lines:") {
        if let Some(parsed) = parse_lyricsfile_to_parsed(trimmed, duration_ms) {
            return Some(parsed);
        }
    }

    // 3. NetEase YRC
    if looks_like_yrc(trimmed) {
        if let Some(parsed) = parse_netease_yrc(trimmed, duration_ms) {
            return Some(parsed);
        }
    }

    // 4. Standard `.lrc` / Enhanced `.elrc`
    if trimmed.contains('[') && trimmed.contains(']') {
        if let Some(parsed) = parse_lrc_or_elrc(trimmed, duration_ms) {
            return Some(parsed);
        }
    }

    // 5. Base64-encoded LRC or TTML (e.g. KuGou / QQ responses)
    if let Some(decoded) = decode_base64_utf8_lenient(trimmed) {
        let dec_trim = decoded.trim().trim_start_matches('\u{FEFF}').trim();
        if dec_trim.contains("<tt") || (dec_trim.contains("<p ") && dec_trim.contains("</p>")) {
            if let Some(parsed) = parse_ttml(dec_trim, duration_ms) {
                return Some(parsed);
            }
        }
        if dec_trim.contains('[') && dec_trim.contains(']') {
            if let Some(parsed) = parse_lrc_or_elrc(dec_trim, duration_ms) {
                return Some(parsed);
            }
        }
    }

    // 6. Plain static lyrics fallback
    let plain_lines: Vec<&str> = trimmed
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_cjk_credit_line(l))
        .collect();
    if plain_lines.is_empty() {
        return None;
    }

    Some(ParsedLyrics {
        quality: LyricsQualityTier::Static,
        lines: Vec::new(),
        plain: plain_lines.join("\n"),
        language: None,
        offset_ms: 0,
        instrumental: false,
    })
}

fn looks_like_yrc(text: &str) -> bool {
    text.lines().take(20).any(|line| {
        let t = line.trim();
        parse_yrc_line_header(t).is_some_and(|(_, _, rest)| rest.contains('(') && rest.contains(','))
    })
}

/// Normalizes and sorts synchronized lines, filling missing `end_ms` bounds on lines and words.
#[must_use]
pub fn finalize_synced_lines(
    mut lines: Vec<SyncedLine>,
    duration_ms: Option<u64>,
) -> Vec<SyncedLine> {
    lines.retain(|l| !l.text.trim().is_empty());
    if lines.is_empty() {
        return lines;
    }

    lines.sort_by_key(|l| l.start_ms);
    let track_dur = duration_ms.unwrap_or(0);

    for i in 0..lines.len() {
        let next_start = lines.get(i + 1).map_or(0, |n| n.start_ms);
        let line = &mut lines[i];

        if line.end_ms <= line.start_ms {
            let word_max_end = line.words.iter().map(|w| w.end_ms).max().unwrap_or(0);
            if word_max_end > line.start_ms {
                line.end_ms = word_max_end;
            } else if next_start > line.start_ms {
                line.end_ms = next_start;
            } else if track_dur > line.start_ms {
                line.end_ms = track_dur;
            } else {
                line.end_ms = line.start_ms.saturating_add(4_000);
            }
        }

        let line_end = line.end_ms;
        if !line.words.is_empty() {
            for j in 0..line.words.len() {
                let next_word_start = line.words.get(j + 1).map_or(line_end, |w| w.start_ms);
                let word = &mut line.words[j];
                if word.end_ms <= word.start_ms {
                    let fallback = if next_word_start > word.start_ms {
                        next_word_start
                    } else if line_end > word.start_ms {
                        line_end
                    } else {
                        word.start_ms.saturating_add(150)
                    };
                    word.end_ms = fallback;
                }
            }
        }
    }

    lines
}

/// Lenient Base64 decoder (ignores ASCII whitespace and missing `=` padding) returning UTF-8.
#[must_use]
pub fn decode_base64_utf8_lenient(input: &str) -> Option<String> {
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.len() < 12 {
        return None;
    }
    if !cleaned
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
    {
        return None;
    }

    let mut padded = cleaned;
    while padded.len() % 4 != 0 {
        padded.push(b'=');
    }

    let mut out = Vec::with_capacity(padded.len() * 3 / 4);
    for chunk in padded.chunks_exact(4) {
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
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttml_word_level_preserves_spaces_syllables_and_cjk_without_artificial_spaces() {
        let ttml = r#"<?xml version="1.0" encoding="utf-8"?>
<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata" xml:lang="en">
  <body>
    <div>
      <p begin="00:00:01.000" end="00:00:04.200">
        <span begin="00:00:01.000" end="00:00:01.500">Hello</span> <span begin="00:00:01.500" end="00:00:02.100">beau</span><span begin="00:00:02.100" end="00:00:02.600">ti</span><span begin="00:00:02.600" end="00:00:03.000">ful</span> <span begin="00:00:03.000" end="00:00:04.200">world</span>
        <span ttm:role="x-translation">Ignored translation</span>
      </p>
      <p begin="00:05.000" end="00:08.000">
        <span begin="00:05.000" end="00:05.800">君</span>
        <span begin="00:05.800" end="00:06.400">の</span>
        <span begin="00:06.400" end="00:07.200">名</span>
        <span begin="00:07.200" end="00:08.000">は</span>
      </p>
      <p begin="9.5s" end="12.0s"><span begin="9.5s" end="10.2s">你好</span><span begin="10.2s" end="12.0s">世界</span></p>
    </div>
  </body>
</tt>"#;

        let parsed = parse_ttml(ttml, Some(20_000)).expect("TTML must parse");
        assert_eq!(parsed.quality, LyricsQualityTier::WordSynced);
        assert_eq!(parsed.language.as_deref(), Some("en"));
        assert_eq!(parsed.lines.len(), 3);

        // Line 0: exact spaces between words AND zero space between syllables of "beautiful"
        let l0 = &parsed.lines[0];
        assert_eq!(l0.start_ms, 1_000);
        assert_eq!(l0.end_ms, 4_200);
        assert_eq!(l0.text, "Hello beautiful world");
        let l0_words: Vec<&str> = l0.words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(l0_words, vec!["Hello ", "beau", "ti", "ful ", "world"]);
        assert_eq!(l0_words.concat(), "Hello beautiful world");

        // Line 1: pretty-printed CJK spans -> ZERO artificial spaces!
        let l1 = &parsed.lines[1];
        assert_eq!(l1.start_ms, 5_000);
        assert_eq!(l1.end_ms, 8_000);
        assert_eq!(l1.text, "君の名は");
        let l1_words: Vec<&str> = l1.words.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(l1_words, vec!["君", "の", "名", "は"]);
        assert!(!l1.text.contains(' '));

        // Line 2: inline CJK spans with metric `s` timestamps -> ZERO artificial spaces!
        let l2 = &parsed.lines[2];
        assert_eq!(l2.start_ms, 9_500);
        assert_eq!(l2.end_ms, 12_000);
        assert_eq!(l2.text, "你好世界");
        assert_eq!(l2.words.len(), 2);
    }

    #[test]
    fn ttml_line_level_and_static_paragraphs() {
        let line_ttml = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div>
            <p begin="00:10.500" end="00:14.000">Горести уходят прочь</p>
            <p begin="00:14.200">Снова наступает ночь</p>
        </div></body></tt>"#;

        let parsed = parse_ttml(line_ttml, Some(30_000)).unwrap();
        assert_eq!(parsed.quality, LyricsQualityTier::LineSynced);
        assert_eq!(parsed.lines.len(), 2);
        assert_eq!(parsed.lines[0].start_ms, 10_500);
        assert_eq!(parsed.lines[0].end_ms, 14_000);
        assert_eq!(parsed.lines[0].text, "Горести уходят прочь");
        assert!(parsed.lines[0].words.is_empty());
        assert_eq!(parsed.lines[1].start_ms, 14_200);
        assert_eq!(parsed.lines[1].end_ms, 30_000);

        let static_ttml = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div>
            <p>First static line</p>
            <p>Second static line</p>
        </div></body></tt>"#;

        let static_parsed = parse_ttml(static_ttml, None).unwrap();
        assert_eq!(static_parsed.quality, LyricsQualityTier::Static);
        assert!(static_parsed.lines.is_empty());
        assert_eq!(static_parsed.plain, "First static line\nSecond static line");
    }

    #[test]
    fn lrc_elrc_netease_yrc_and_kugou_base64_parsers() {
        // Enhanced `.elrc`
        let elrc = "[offset:-150]\n[00:01.00]<00:01.00>Hello <00:01.60>world<00:02.40>\n[00:03.00]<00:03.00>Again";
        let parsed_elrc = parse_lrc_or_elrc(elrc, Some(10_000)).unwrap();
        assert_eq!(parsed_elrc.quality, LyricsQualityTier::WordSynced);
        assert_eq!(parsed_elrc.offset_ms, -150);
        assert_eq!(parsed_elrc.lines[0].words.len(), 2);
        assert_eq!(parsed_elrc.lines[0].words[0].text, "Hello ");
        assert_eq!(parsed_elrc.lines[0].words[0].start_ms, 1_000);
        assert_eq!(parsed_elrc.lines[0].words[0].end_ms, 1_600);
        assert_eq!(parsed_elrc.lines[0].words[1].text, "world");
        assert_eq!(parsed_elrc.lines[0].words[1].end_ms, 2_400);

        // Standard `.lrc` with repeated chorus timestamps
        let lrc = "[ti:Song]\n[00:05.00][00:25.00]Chorus line\n[00:10.50]Verse line";
        let parsed_lrc = parse_lrc_or_elrc(lrc, Some(40_000)).unwrap();
        assert_eq!(parsed_lrc.quality, LyricsQualityTier::LineSynced);
        assert_eq!(parsed_lrc.lines.len(), 3);
        assert_eq!(parsed_lrc.lines[0].start_ms, 5_000);
        assert_eq!(parsed_lrc.lines[1].start_ms, 10_500);
        assert_eq!(parsed_lrc.lines[2].start_ms, 25_000);

        // NetEase YRC (including literal parentheses inside a lyric token)
        let yrc = "{\"t\":0,\"c\":[{\"tx\":\"作词: X\"}]}\n[12580,3470](12580,250,0)难(12830,300,0)以(13130,370,0)(忘记)";
        let parsed_yrc = parse_netease_yrc(yrc, Some(20_000)).unwrap();
        assert_eq!(parsed_yrc.quality, LyricsQualityTier::WordSynced);
        assert_eq!(parsed_yrc.lines.len(), 1);
        assert_eq!(parsed_yrc.lines[0].text, "难以(忘记)");
        assert_eq!(parsed_yrc.lines[0].words[2].text, "(忘记)");
        assert_eq!(parsed_yrc.lines[0].words[2].end_ms, 13_500);

        // KuGou Base64 LRC ("[00:01.00]First line\n[00:04.00]Second line")
        let b64 = "WzAwOjAxLjAwXUZpcnN0IGxpbmUKWzAwOjA0LjAwXVNlY29uZCBsaW5l";
        let parsed_kg = parse_kugou_base64_lrc(b64, Some(10_000)).unwrap();
        assert_eq!(parsed_kg.quality, LyricsQualityTier::LineSynced);
        assert_eq!(parsed_kg.lines.len(), 2);
        assert_eq!(parsed_kg.lines[0].text, "First line");
        assert_eq!(parsed_kg.lines[1].start_ms, 4_000);
    }

    #[test]
    fn paxsenix_apple_music_json_handles_syllables_with_part_flag_and_ms_or_sec() {
        let payload = serde_json::json!({
            "type": "Syllable",
            "content": [
                {
                    "timestamp": 12.45,
                    "endtime": 15.80,
                    "text": [
                        { "text": "thun", "timestamp": 12.45, "endtime": 13.00, "part": true },
                        { "text": "der", "timestamp": 13.00, "endtime": 13.80, "part": false },
                        { "text": "falls", "timestamp": 13.80, "endtime": 15.80, "part": false }
                    ]
                }
            ]
        });

        let parsed = parse_paxsenix_apple_music(&payload, Some(180_000)).unwrap();
        assert_eq!(parsed.quality, LyricsQualityTier::WordSynced);
        assert_eq!(parsed.lines.len(), 1);
        assert_eq!(parsed.lines[0].text, "thunder falls");
        assert_eq!(parsed.lines[0].words[0].text, "thun");
        assert_eq!(parsed.lines[0].words[1].text, "der ");
        assert_eq!(parsed.lines[0].words[2].text, "falls");
        assert_eq!(parsed.lines[0].words[0].start_ms, 12_450);
        assert_eq!(parsed.lines[0].words[2].end_ms, 15_800);
    }
}
