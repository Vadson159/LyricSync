//! Checkpointed **exact** CTC forced alignment Viterbi decoder in pure Rust.
//!
//! Design properties:
//! - **Mathematically exact**: NO diagonal banding and NO lossy beam pruning (so 60-second
//!   guitar solos, long intros/outros, and tempo changes never break alignment).
//! - **`<star>` wildcard support**: inserts `<star>` boundary wildcards before the first line,
//!   between every pair of lines/verses, and after the final line (in addition to internal `<star>`
//!   tokens already emitted by `crates/text` for unvocalized abjads and multi-digit numbers).
//! - **Bounded RAM (`< 20 MB` even for 10-minute rapid-fire rap tracks)**:
//!   - Forward pass retains only 2 DP rows (`prev`, `curr`) in RAM and saves full score checkpoints
//!     every `K = 250` frames (`5.0` seconds).
//!   - Backward pass recomputes exact `u8` backpointers (`0 = stay`, `1 = +1`, `2 = skip blank`)
//!     one `K`-frame segment at a time using a single reusable buffer, yielding paths bit-identical
//!     to naive full-matrix Viterbi.
//! - **Anomaly detection & smooth fallback**:
//!   - Flags words `> 4000 ms`, line syllable rates `> 10 syl/s`, collapsed lines/words, and
//!     collapsed endings to recommend Pass 2 vocal separation and/or block auto-publishing.
//!   - Automatically falls back to [`SyncMode::LineSynced`] when word-boundary confidence variance
//!     exceeds threshold (e.g., unvocalized abjads or heavy distortion) so karaoke stays smooth.

use std::ops::Range;

use lyricsync_audio::StitchedLogits;
use lyricsync_core::lrclib::estimate_syllables;
use lyricsync_core::{ConfidenceGateConfig, CtcVocalMetrics, SyncMode, SyncedLine, SyncedWord};
use lyricsync_text::TokenizedLyrics;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::aligner::{ALIGNER_NUM_CLASSES, BLANK_ID, STAR_ID, ctc_symbol_to_id};

/// Default checkpoint spacing in frames (`250` frames = `5.0` seconds at `20 ms/frame`).
pub const DEFAULT_CHECKPOINT_INTERVAL: usize = 250;

/// Exact frame duration of Wav2Vec2 / `mms-300m-1130` (`320 / 16000 * 1000 = 20 ms`).
pub const FRAME_DURATION_MS: u64 = 20;

/// Default maximum allowed word-boundary confidence variance before falling back to
/// [`SyncMode::LineSynced`] (`std > ~0.245`).
pub const DEFAULT_MAX_BOUNDARY_CONFIDENCE_VARIANCE: f32 = 0.06;

/// Default minimum mean word-boundary confidence required to stay in [`SyncMode::WordSynced`].
pub const DEFAULT_MIN_MEAN_BOUNDARY_CONFIDENCE: f32 = 0.35;

/// Backpointer encoding stored in the per-segment `u8` recomputation buffer.
const BP_STAY: u8 = 0; // prev_s = s
const BP_STEP: u8 = 1; // prev_s = s - 1
const BP_SKIP: u8 = 2; // prev_s = s - 2 (odd label state skipping blank when S[s] != S[s - 2])

/// Configuration for checkpointed exact CTC Viterbi alignment and diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct ViterbiConfig {
    /// Checkpoint spacing `K` in frames (default `250`).
    pub checkpoint_interval: usize,
    /// Insert `<star>` wildcard boundaries at intro, between lines/verses, and at outro.
    pub insert_line_boundary_stars: bool,
    /// Maximum plausible duration of any single word in milliseconds (`4000 ms`).
    pub max_word_duration_ms: u64,
    /// Minimum plausible duration of a line in milliseconds (`100 ms`).
    pub min_line_duration_ms: u64,
    /// Maximum plausible syllable rate per line (`10.0 syl/s`).
    pub max_syllables_per_sec: f64,
    /// Minimum mean CTC word confidence before recommending Pass 2 / blocking auto-publish (`0.75`).
    pub min_mean_confidence: f32,
    /// Maximum word-boundary confidence variance before automatically falling back to `LineSynced`.
    pub max_boundary_confidence_variance: f32,
    /// Minimum mean word-boundary confidence before automatically falling back to `LineSynced`.
    pub min_mean_boundary_confidence: f32,
}

impl Default for ViterbiConfig {
    fn default() -> Self {
        let gate = ConfidenceGateConfig::default();
        Self {
            checkpoint_interval: DEFAULT_CHECKPOINT_INTERVAL,
            insert_line_boundary_stars: true,
            max_word_duration_ms: gate.max_word_duration_ms,
            min_line_duration_ms: gate.min_line_duration_ms,
            max_syllables_per_sec: gate.max_syllables_per_sec,
            min_mean_confidence: gate.min_mean_ctc_confidence,
            max_boundary_confidence_variance: DEFAULT_MAX_BOUNDARY_CONFIDENCE_VARIANCE,
            min_mean_boundary_confidence: DEFAULT_MIN_MEAN_BOUNDARY_CONFIDENCE,
        }
    }
}

/// Errors produced by CTC Viterbi forced alignment.
#[derive(Debug, Error)]
pub enum ViterbiError {
    #[error("emissions buffer is empty (0 frames)")]
    EmptyEmissions,

    #[error("emissions vocab_size {actual} is smaller than required {min_required}")]
    InvalidVocabSize { actual: usize, min_required: usize },

    #[error("emissions buffer length {actual} does not equal num_frames({frames}) * vocab_size({vocab})")]
    MalformedEmissions {
        actual: usize,
        frames: usize,
        vocab: usize,
    },

    #[error("target token sequence is empty (no alignable lyrics)")]
    EmptyTargets,

    #[error("target token ID {token_id} at position {index} is invalid (blank=0 or >= vocab {vocab})")]
    InvalidTargetToken {
        index: usize,
        token_id: u8,
        vocab: usize,
    },

    #[error("checkpoint_interval must be >= 1")]
    InvalidCheckpointInterval,

    #[error("audio too short ({num_frames} frames) to emit target sequence (requires at least {min_required} frames)")]
    AudioTooShort {
        num_frames: usize,
        min_required: usize,
    },

    #[error("no finite CTC alignment path exists across {num_frames} frames")]
    NoValidPath { num_frames: usize },
}

/// Exact output of raw checkpointed CTC Viterbi decoding.
#[derive(Debug, Clone, PartialEq)]
pub struct ViterbiPath {
    /// Expanded CTC state index `s in 0..(2 * L + 1)` chosen at every frame `t in 0..T`.
    /// Even states (`2*i`) are `<blank>`, odd states (`2*i + 1`) are target symbol `targets[i]`.
    pub states: Vec<usize>,
    /// Exact total path log-probability at `t = T - 1`.
    pub total_score: f32,
    /// Number of checkpoints stored during the forward pass.
    pub checkpoints_stored: usize,
}

/// Structural anomaly detected on aligned lines/words.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AlignmentAnomaly {
    EmptyAlignment,
    WordTooLong {
        line_index: usize,
        word_index: usize,
        duration_ms: u64,
    },
    CollapsedWord {
        line_index: usize,
        word_index: usize,
    },
    NonMonotonicWord {
        line_index: usize,
        word_index: usize,
    },
    CollapsedLine {
        line_index: usize,
        start_ms: u64,
        end_ms: u64,
    },
    ImpossibleSyllableRate {
        line_index: usize,
        syllables: usize,
        duration_ms: u64,
        syllables_per_sec: f64,
    },
    CollapsedEnding {
        trailing_lines: usize,
        trailing_span_ms: u64,
        mean_word_duration_ms: f64,
        audio_duration_ms: u64,
    },
}

/// Reason why word-level karaoke automatically fell back to smooth line-synced mode.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum LineSyncFallbackReason {
    HighBoundaryConfidenceVariance { variance: f32, threshold: f32 },
    LowBoundaryConfidence { mean: f32, threshold: f32 },
}

/// Diagnostic summary returned alongside aligned lines/words.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlignmentDiagnostics {
    /// Selected synchronization mode (`WordSynced`, or `LineSynced` if fallback triggered).
    pub sync_mode: SyncMode,
    /// Non-`None` when automatic fallback to `SyncMode::LineSynced` occurred.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<LineSyncFallbackReason>,
    /// Mean CTC posterior confidence across all aligned words in `[0.0, 1.0]`.
    pub mean_word_confidence: f32,
    /// Mean onset/offset word-boundary posterior confidence in `[0.0, 1.0]`.
    pub mean_boundary_confidence: f32,
    /// Variance of word-boundary confidence across aligned words.
    pub boundary_confidence_variance: f32,
    /// Total exact CTC Viterbi path score.
    pub viterbi_total_score: f32,
    /// Whether boundary `<star>` separators were active during alignment.
    pub used_boundary_stars: bool,
    /// All detected structural anomalies.
    pub anomalies: Vec<AlignmentAnomaly>,
    /// `true` when Pass 2 vocal separation (`htdemucs-ft-vocals-onnx`) is recommended.
    pub recommend_pass2: bool,
    /// `true` when auto-publishing to LRCLIB must be blocked.
    pub block_auto_publish: bool,
}

/// Complete forced alignment output mapped back onto `crates/core` domain types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlignmentOutput {
    pub lines: Vec<SyncedLine>,
    pub sync_mode: SyncMode,
    pub audio_duration_ms: u64,
    pub total_frames: usize,
    pub vocal_metrics: CtcVocalMetrics,
    pub instrumental: bool,
    pub diagnostics: AlignmentDiagnostics,
}

/// Computes the exact minimum number of CTC frames required to emit `targets`:
/// `targets.len()` plus `1` forced blank between every adjacent pair of identical symbols.
#[must_use]
pub fn min_ctc_frames_required(targets: &[u8]) -> usize {
    if targets.is_empty() {
        return 0;
    }
    let mut repeats = 0usize;
    for pair in targets.windows(2) {
        if pair[0] == pair[1] {
            repeats += 1;
        }
    }
    targets.len() + repeats
}

/// Estimates peak working memory (in bytes) of [`viterbi_align_checkpointed`] for a track of
/// `num_frames` frames and `num_targets` CTC target symbols at checkpoint spacing `checkpoint_interval`.
#[must_use]
pub fn estimated_checkpointed_viterbi_bytes(
    num_frames: usize,
    num_targets: usize,
    checkpoint_interval: usize,
) -> usize {
    if num_frames == 0 || num_targets == 0 || checkpoint_interval == 0 {
        return 0;
    }
    let num_states = 2 * num_targets + 1;
    let num_checkpoints = (num_frames - 1) / checkpoint_interval + 1;
    let checkpoints_bytes = num_checkpoints * num_states * std::mem::size_of::<f32>();
    let seg_steps = checkpoint_interval.min(num_frames.saturating_sub(1));
    let backpointer_bytes = seg_steps * num_states * std::mem::size_of::<u8>();
    let two_rows_bytes = 2 * num_states * std::mem::size_of::<f32>();
    let metadata_bytes = 2 * num_states + num_frames * std::mem::size_of::<usize>();
    checkpoints_bytes + backpointer_bytes + two_rows_bytes + metadata_bytes
}

/// Runs **checkpointed exact CTC Viterbi forced alignment** over a `[T, C]` log-probability matrix.
///
/// - Uses NO diagonal banding and NO beam pruning.
/// - Forward pass holds only 2 DP rows (`prev`, `curr`) in memory and stores full checkpoints every
///   `checkpoint_interval` frames (`K = 250` default).
/// - Backward pass recomputes exact `u8` backpointers one `K`-frame segment at a time.
/// - Produces paths **bit-identical** to naive full-matrix CTC Viterbi.
pub fn viterbi_align_checkpointed(
    emissions: &[f32],
    num_frames: usize,
    vocab_size: usize,
    targets: &[u8],
    checkpoint_interval: usize,
) -> Result<ViterbiPath, ViterbiError> {
    validate_viterbi_inputs(
        emissions,
        num_frames,
        vocab_size,
        targets,
        checkpoint_interval,
    )?;

    let num_states = 2 * targets.len() + 1;
    let (state_class, can_skip) = build_ctc_state_tables(targets);

    // -----------------------------------------------------------------------
    // 1. Forward pass: strictly 2 DP rows (`prev`, `curr`) + checkpoints every K frames
    // -----------------------------------------------------------------------
    let num_checkpoints = (num_frames - 1) / checkpoint_interval + 1;
    let mut checkpoints: Vec<Vec<f32>> = Vec::with_capacity(num_checkpoints);

    let mut prev = vec![f32::NEG_INFINITY; num_states];
    let mut curr = vec![f32::NEG_INFINITY; num_states];

    // Frame t = 0: CTC may start only in blank (state 0) or first target label (state 1).
    let row0 = &emissions[0..vocab_size];
    prev[0] = row0[state_class[0] as usize];
    prev[1] = row0[state_class[1] as usize];
    checkpoints.push(prev.clone()); // checkpoint 0 at frame t = 0

    for t in 1..num_frames {
        let emit_row = &emissions[t * vocab_size..(t + 1) * vocab_size];
        step_ctc_frame_scores(
            &prev,
            &mut curr,
            emit_row,
            &state_class,
            &can_skip,
            t,
        );
        std::mem::swap(&mut prev, &mut curr);

        if t % checkpoint_interval == 0 {
            checkpoints.push(prev.clone());
        }
    }

    // Valid terminal CTC states at t = T - 1: final label (N - 2) or final blank (N - 1).
    let last_label = num_states - 2;
    let last_blank = num_states - 1;
    let (mut cur_state, total_score) = if prev[last_blank] >= prev[last_label] {
        (last_blank, prev[last_blank])
    } else {
        (last_label, prev[last_label])
    };

    if !total_score.is_finite() {
        return Err(ViterbiError::NoValidPath { num_frames });
    }

    let checkpoints_stored = checkpoints.len();

    // -----------------------------------------------------------------------
    // 2. Backward pass: recompute exact u8 backpointers one K-frame segment at a time
    // -----------------------------------------------------------------------
    let mut path = vec![0usize; num_frames];
    let max_seg_steps = checkpoint_interval.min(num_frames.saturating_sub(1));
    let mut seg_bp = vec![0u8; max_seg_steps * num_states];

    let mut seg_end_frame = num_frames - 1;

    while let Some(cp_scores) = checkpoints.pop() {
        let cp_idx = checkpoints.len();
        let seg_start_frame = cp_idx * checkpoint_interval;
        let seg_steps = seg_end_frame - seg_start_frame;

        if seg_steps > 0 {
            // Re-run exact DP forward across (seg_start_frame + 1 ..= seg_end_frame),
            // recording exact `u8` backpointers for every step in this segment.
            prev.copy_from_slice(&cp_scores);
            for step_offset in 0..seg_steps {
                let t = seg_start_frame + 1 + step_offset;
                let emit_row = &emissions[t * vocab_size..(t + 1) * vocab_size];
                let bp_row = &mut seg_bp[step_offset * num_states..(step_offset + 1) * num_states];
                step_ctc_frame_with_bp(
                    &prev,
                    &mut curr,
                    bp_row,
                    emit_row,
                    &state_class,
                    &can_skip,
                    t,
                );
                std::mem::swap(&mut prev, &mut curr);
            }

            // Backtrack across this segment from `seg_end_frame` down to `seg_start_frame + 1`.
            for step_offset in (0..seg_steps).rev() {
                let t = seg_start_frame + 1 + step_offset;
                path[t] = cur_state;
                let bp = seg_bp[step_offset * num_states + cur_state];
                cur_state -= bp as usize;
            }
        }

        seg_end_frame = seg_start_frame;
    }

    path[0] = cur_state;

    Ok(ViterbiPath {
        states: path,
        total_score,
        checkpoints_stored,
    })
}

fn validate_viterbi_inputs(
    emissions: &[f32],
    num_frames: usize,
    vocab_size: usize,
    targets: &[u8],
    checkpoint_interval: usize,
) -> Result<(), ViterbiError> {
    if checkpoint_interval == 0 {
        return Err(ViterbiError::InvalidCheckpointInterval);
    }
    if num_frames == 0 {
        return Err(ViterbiError::EmptyEmissions);
    }
    if vocab_size < 2 {
        return Err(ViterbiError::InvalidVocabSize {
            actual: vocab_size,
            min_required: 2,
        });
    }
    let expected_len = num_frames
        .checked_mul(vocab_size)
        .ok_or(ViterbiError::MalformedEmissions {
            actual: emissions.len(),
            frames: num_frames,
            vocab: vocab_size,
        })?;
    if emissions.len() != expected_len {
        return Err(ViterbiError::MalformedEmissions {
            actual: emissions.len(),
            frames: num_frames,
            vocab: vocab_size,
        });
    }
    if targets.is_empty() {
        return Err(ViterbiError::EmptyTargets);
    }
    for (index, &tok) in targets.iter().enumerate() {
        let tid = tok as usize;
        if tid == BLANK_ID || tid >= vocab_size {
            return Err(ViterbiError::InvalidTargetToken {
                index,
                token_id: tok,
                vocab: vocab_size,
            });
        }
    }
    let min_required = min_ctc_frames_required(targets);
    if num_frames < min_required {
        return Err(ViterbiError::AudioTooShort {
            num_frames,
            min_required,
        });
    }
    Ok(())
}

/// Builds the expanded CTC state-to-class table (`len = 2*L + 1`) and `can_skip` flags.
fn build_ctc_state_tables(targets: &[u8]) -> (Vec<u8>, Vec<bool>) {
    let num_states = 2 * targets.len() + 1;
    let mut state_class = vec![BLANK_ID as u8; num_states];
    let mut can_skip = vec![false; num_states];

    for (i, &tok) in targets.iter().enumerate() {
        let s = 2 * i + 1;
        state_class[s] = tok;
        if i > 0 && tok != targets[i - 1] {
            can_skip[s] = true;
        }
    }

    (state_class, can_skip)
}

/// Exact single-frame CTC DP transition (scores only, used during the forward checkpointing pass).
///
/// Uses the exact same comparison order and tie-breaking (`strict >`: stay > step > skip) as
/// [`step_ctc_frame_with_bp`] so scores and paths are bit-identical.
#[inline]
fn step_ctc_frame_scores(
    prev: &[f32],
    curr: &mut [f32],
    emit_row: &[f32],
    state_class: &[u8],
    can_skip: &[bool],
    t: usize,
) {
    let num_states = prev.len();
    // Maximum state mathematically reachable by frame `t` (starting at s <= 1, advancing at most +2/frame).
    let s_max = (2 * t + 1).min(num_states - 1);

    // State 0 (initial blank): can only stay from 0.
    let p0 = prev[0];
    curr[0] = if p0.is_finite() {
        p0 + emit_row[state_class[0] as usize]
    } else {
        f32::NEG_INFINITY
    };

    for s in 1..=s_max {
        let mut best = prev[s];
        let step1 = prev[s - 1];
        if step1 > best {
            best = step1;
        }
        if can_skip[s] {
            let skip2 = prev[s - 2];
            if skip2 > best {
                best = skip2;
            }
        }
        curr[s] = if best.is_finite() {
            best + emit_row[state_class[s] as usize]
        } else {
            f32::NEG_INFINITY
        };
    }

    if s_max + 1 < num_states {
        curr[s_max + 1..].fill(f32::NEG_INFINITY);
    }
}

/// Exact single-frame CTC DP transition recording compact `u8` backpointers (`0`, `1`, or `2`).
#[inline]
fn step_ctc_frame_with_bp(
    prev: &[f32],
    curr: &mut [f32],
    bp_row: &mut [u8],
    emit_row: &[f32],
    state_class: &[u8],
    can_skip: &[bool],
    t: usize,
) {
    let num_states = prev.len();
    let s_max = (2 * t + 1).min(num_states - 1);

    let p0 = prev[0];
    bp_row[0] = BP_STAY;
    curr[0] = if p0.is_finite() {
        p0 + emit_row[state_class[0] as usize]
    } else {
        f32::NEG_INFINITY
    };

    for s in 1..=s_max {
        let mut best = prev[s];
        let mut bp = BP_STAY;

        let step1 = prev[s - 1];
        if step1 > best {
            best = step1;
            bp = BP_STEP;
        }

        if can_skip[s] {
            let skip2 = prev[s - 2];
            if skip2 > best {
                best = skip2;
                bp = BP_SKIP;
            }
        }

        bp_row[s] = bp;
        curr[s] = if best.is_finite() {
            best + emit_row[state_class[s] as usize]
        } else {
            f32::NEG_INFINITY
        };
    }

    if s_max + 1 < num_states {
        curr[s_max + 1..].fill(f32::NEG_INFINITY);
        bp_row[s_max + 1..].fill(BP_STAY);
    }
}

// ============================================================================
// High-Level Lyric Forced Alignment, Token Mapping, Anomalies & Fallback
// ============================================================================

#[derive(Debug, Clone)]
struct MappedTokenSpan {
    line_index: usize,
    display: String,
    target_range: Range<usize>,
}

struct TargetPlan {
    targets: Vec<u8>,
    token_spans: Vec<MappedTokenSpan>,
    line_texts: Vec<String>,
    used_boundary_stars: bool,
}

fn build_target_plan(tokenized: &TokenizedLyrics, insert_boundary_stars: bool) -> TargetPlan {
    let mut targets: Vec<u8> = Vec::new();
    let mut token_spans: Vec<MappedTokenSpan> = Vec::new();
    let mut line_texts: Vec<String> = Vec::with_capacity(tokenized.lines.len());

    let non_empty_lines: Vec<_> = tokenized
        .lines
        .iter()
        .filter(|line| !line.tokens.is_empty())
        .collect();

    if insert_boundary_stars && !non_empty_lines.is_empty() {
        // Leading `<star>` absorbs instrumental intros cleanly.
        targets.push(STAR_ID as u8);
    }

    for (out_line_idx, line) in non_empty_lines.iter().enumerate() {
        line_texts.push(line.text.clone());

        for tok in &line.tokens {
            let start = targets.len();
            for &sym in &tok.ctc_symbols {
                targets.push(ctc_symbol_to_id(sym) as u8);
            }
            let end = targets.len();
            if end > start {
                token_spans.push(MappedTokenSpan {
                    line_index: out_line_idx,
                    display: tok.display.clone(),
                    target_range: start..end,
                });
            }
        }

        if insert_boundary_stars {
            // Trailing `<star>` after each line absorbs inter-line gaps, 60s solos, and outros.
            targets.push(STAR_ID as u8);
        }
    }

    TargetPlan {
        targets,
        token_spans,
        line_texts,
        used_boundary_stars: insert_boundary_stars && !non_empty_lines.is_empty(),
    }
}

/// Aligns [`TokenizedLyrics`] (from `crates/text`) against stitched `[T, 32]` log-probabilities
/// using checkpointed exact CTC Viterbi, maps `20 ms/frame` spans back to [`SyncedWord`] /
/// [`SyncedLine`], detects structural anomalies, recommends Pass 2 when needed, and falls back
/// smoothly to [`SyncMode::LineSynced`] when word-boundary confidence variance is high.
pub fn align_tokenized_lyrics(
    logits: &StitchedLogits,
    tokenized: &TokenizedLyrics,
    vocal_metrics: CtcVocalMetrics,
    instrumental: bool,
    config: &ViterbiConfig,
) -> Result<AlignmentOutput, ViterbiError> {
    if logits.num_frames == 0 {
        return Err(ViterbiError::EmptyEmissions);
    }
    if logits.vocab_size < ALIGNER_NUM_CLASSES {
        return Err(ViterbiError::InvalidVocabSize {
            actual: logits.vocab_size,
            min_required: ALIGNER_NUM_CLASSES,
        });
    }

    let mut plan = build_target_plan(tokenized, config.insert_line_boundary_stars);
    if plan.targets.is_empty() || plan.token_spans.is_empty() {
        return Err(ViterbiError::EmptyTargets);
    }

    // If audio is very short and boundary `<star>` separators push minimum frame count over `T`,
    // retry without boundary stars before returning `AudioTooShort`.
    if plan.used_boundary_stars && min_ctc_frames_required(&plan.targets) > logits.num_frames {
        let compact_plan = build_target_plan(tokenized, false);
        if min_ctc_frames_required(&compact_plan.targets) <= logits.num_frames {
            plan = compact_plan;
        }
    }

    let viterbi = viterbi_align_checkpointed(
        &logits.data,
        logits.num_frames,
        logits.vocab_size,
        &plan.targets,
        config.checkpoint_interval,
    )?;

    let audio_duration_ms = logits.num_frames as u64 * FRAME_DURATION_MS;
    let (lines, boundary_confidences) =
        map_path_to_synced_lines(&viterbi.states, &plan, logits);

    // Never trigger the CTC entropy instrumental detector to wipe out the user's screen when
    // verified lyrics text is already present and non-empty.
    let has_verified_lyrics = !tokenized.cleaned_text.trim().is_empty() && !lines.is_empty();
    let effective_instrumental = if has_verified_lyrics {
        false
    } else {
        instrumental
    };

    let diagnostics = evaluate_alignment_diagnostics(
        &lines,
        &boundary_confidences,
        audio_duration_ms,
        viterbi.total_score,
        plan.used_boundary_stars,
        effective_instrumental,
        tokenized.has_unexpanded_repeats,
        config,
    );

    let sync_mode = if lines.is_empty() {
        SyncMode::Unsynced
    } else {
        diagnostics.sync_mode
    };

    Ok(AlignmentOutput {
        lines,
        sync_mode,
        audio_duration_ms,
        total_frames: logits.num_frames,
        vocal_metrics,
        instrumental: effective_instrumental,
        diagnostics,
    })
}

/// Maps exact CTC state path `states[0..T]` onto `SyncedLine` / `SyncedWord` at `20 ms/frame`.
fn map_path_to_synced_lines(
    states: &[usize],
    plan: &TargetPlan,
    logits: &StitchedLogits,
) -> (Vec<SyncedLine>, Vec<f32>) {
    let num_targets = plan.targets.len();
    let vocab = logits.vocab_size;

    let mut sym_start = vec![usize::MAX; num_targets];
    let mut sym_end = vec![0usize; num_targets];
    let mut sym_prob_sum = vec![0.0_f64; num_targets];
    let mut sym_prob_count = vec![0usize; num_targets];
    let mut sym_first_prob = vec![0.0_f32; num_targets];
    let mut sym_last_prob = vec![0.0_f32; num_targets];
    let mut star_vocal_sum = vec![0.0_f64; num_targets];
    let mut star_vocal_count = vec![0usize; num_targets];

    for (t, &s) in states.iter().enumerate() {
        if s % 2 == 1 {
            let i = s / 2;
            let row = &logits.data[t * vocab..(t + 1) * vocab];
            let cid = plan.targets[i] as usize;

            if sym_start[i] == usize::MAX {
                sym_start[i] = t;
                if cid != STAR_ID {
                    sym_first_prob[i] = row[cid].exp().clamp(0.0, 1.0);
                }
            }
            sym_end[i] = t + 1;

            if cid != STAR_ID {
                let p = row[cid].exp().clamp(0.0, 1.0);
                sym_prob_sum[i] += f64::from(p);
                sym_prob_count[i] += 1;
                sym_last_prob[i] = p;
            } else {
                // Honest acoustic activity for pure `<star>` tokens (e.g. "1999"):
                // never falsely inflate confidence to 1.0 using the dummy 0.0 log-prob.
                let blank_p = row[BLANK_ID].exp().clamp(0.0, 1.0);
                let vocal_p = (1.0 - blank_p).clamp(0.0, 1.0);
                star_vocal_sum[i] += f64::from(vocal_p);
                star_vocal_count[i] += 1;
            }
        }
    }

    let mut per_line_words: Vec<Vec<SyncedWord>> = vec![Vec::new(); plan.line_texts.len()];
    let mut boundary_confidences: Vec<f32> = Vec::with_capacity(plan.token_spans.len());

    for span in &plan.token_spans {
        let first_sym = span.target_range.start;
        let last_sym = span.target_range.end - 1;

        let start_frame = sym_start[first_sym];
        let end_frame = sym_end[last_sym].max(start_frame.saturating_add(1));

        let start_ms = start_frame as u64 * FRAME_DURATION_MS;
        let end_ms = end_frame as u64 * FRAME_DURATION_MS;

        let mut real_sum = 0.0_f64;
        let mut real_cnt = 0usize;
        let mut first_real: Option<usize> = None;
        let mut last_real: Option<usize> = None;
        let mut fallback_vocal_sum = 0.0_f64;
        let mut fallback_vocal_cnt = 0usize;

        for idx in span.target_range.clone() {
            if sym_prob_count[idx] > 0 {
                real_sum += sym_prob_sum[idx];
                real_cnt += sym_prob_count[idx];
                if first_real.is_none() {
                    first_real = Some(idx);
                }
                last_real = Some(idx);
            } else if star_vocal_count[idx] > 0 {
                fallback_vocal_sum += star_vocal_sum[idx];
                fallback_vocal_cnt += star_vocal_count[idx];
            }
        }

        let confidence = if real_cnt > 0 {
            (real_sum / real_cnt as f64).clamp(0.0, 1.0) as f32
        } else if fallback_vocal_cnt > 0 {
            (fallback_vocal_sum / fallback_vocal_cnt as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };

        let boundary_conf = match (first_real, last_real) {
            (Some(f), Some(l)) => (0.5 * (sym_first_prob[f] + sym_last_prob[l])).clamp(0.0, 1.0),
            _ => confidence,
        };
        boundary_confidences.push(boundary_conf);

        per_line_words[span.line_index].push(SyncedWord {
            text: span.display.clone(),
            start_ms,
            end_ms,
            confidence,
        });
    }

    let mut lines = Vec::with_capacity(plan.line_texts.len());
    for (text, words) in plan.line_texts.iter().zip(per_line_words) {
        if words.is_empty() {
            continue;
        }
        let start_ms = words.first().map_or(0, |w| w.start_ms);
        let end_ms = words.last().map_or(start_ms, |w| w.end_ms);
        lines.push(SyncedLine {
            start_ms,
            end_ms,
            words,
            text: text.clone(),
        });
    }

    (lines, boundary_confidences)
}

/// Evaluates structural anomalies, word-boundary confidence variance fallback to `LineSynced`,
/// Pass 2 recommendation, and auto-publish blocking flags.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn evaluate_alignment_diagnostics(
    lines: &[SyncedLine],
    boundary_confidences: &[f32],
    audio_duration_ms: u64,
    viterbi_total_score: f32,
    used_boundary_stars: bool,
    instrumental: bool,
    has_unexpanded_repeats: bool,
    config: &ViterbiConfig,
) -> AlignmentDiagnostics {
    let mut anomalies = Vec::new();
    let mut word_conf_sum = 0.0_f64;
    let mut word_count = 0usize;

    if lines.is_empty() {
        anomalies.push(AlignmentAnomaly::EmptyAlignment);
    } else {
        for (line_idx, line) in lines.iter().enumerate() {
            let line_dur = line.duration_ms();
            let collapsed_time = line.end_ms <= line.start_ms
                || line_dur < config.min_line_duration_ms
                || (line_idx > 0 && line.start_ms <= lines[line_idx - 1].start_ms);

            if collapsed_time {
                anomalies.push(AlignmentAnomaly::CollapsedLine {
                    line_index: line_idx,
                    start_ms: line.start_ms,
                    end_ms: line.end_ms,
                });
            } else {
                let syllables = estimate_syllables(&line.text);
                if syllables > 0 {
                    let rate = syllables as f64 / (line_dur as f64 / 1000.0);
                    if rate > config.max_syllables_per_sec {
                        anomalies.push(AlignmentAnomaly::ImpossibleSyllableRate {
                            line_index: line_idx,
                            syllables,
                            duration_ms: line_dur,
                            syllables_per_sec: rate,
                        });
                    }
                }
            }

            for (word_idx, word) in line.words.iter().enumerate() {
                if word.confidence.is_finite() {
                    word_conf_sum += f64::from(word.confidence.clamp(0.0, 1.0));
                }
                word_count += 1;

                if word.end_ms <= word.start_ms {
                    anomalies.push(AlignmentAnomaly::CollapsedWord {
                        line_index: line_idx,
                        word_index: word_idx,
                    });
                } else if word.duration_ms() > config.max_word_duration_ms {
                    anomalies.push(AlignmentAnomaly::WordTooLong {
                        line_index: line_idx,
                        word_index: word_idx,
                        duration_ms: word.duration_ms(),
                    });
                }

                if word_idx > 0 && word.start_ms < line.words[word_idx - 1].start_ms {
                    anomalies.push(AlignmentAnomaly::NonMonotonicWord {
                        line_index: line_idx,
                        word_index: word_idx,
                    });
                }
            }
        }

        // Detect collapsed ending: final lines crammed into the very tail of the audio.
        if let Some(collapsed_end) = detect_collapsed_ending(lines, audio_duration_ms, config) {
            anomalies.push(collapsed_end);
        }
    }

    let mean_word_confidence = if word_count == 0 {
        0.0
    } else {
        (word_conf_sum / word_count as f64) as f32
    };

    let (mean_boundary_confidence, boundary_confidence_variance) =
        compute_mean_and_variance(boundary_confidences);

    // Automatic fallback to smooth `LineSynced` when word-boundary confidence is jittery or weak.
    // Never label an empty alignment as `LineSynced` or `WordSynced`.
    let (sync_mode, fallback_reason) = if lines.is_empty() {
        (SyncMode::Unsynced, None)
    } else if boundary_confidence_variance > config.max_boundary_confidence_variance {
        (
            SyncMode::LineSynced,
            Some(LineSyncFallbackReason::HighBoundaryConfidenceVariance {
                variance: boundary_confidence_variance,
                threshold: config.max_boundary_confidence_variance,
            }),
        )
    } else if !boundary_confidences.is_empty()
        && mean_boundary_confidence < config.min_mean_boundary_confidence
    {
        (
            SyncMode::LineSynced,
            Some(LineSyncFallbackReason::LowBoundaryConfidence {
                mean: mean_boundary_confidence,
                threshold: config.min_mean_boundary_confidence,
            }),
        )
    } else {
        (SyncMode::WordSynced, None)
    };

    let has_anomalies = !anomalies.is_empty();
    let low_confidence = word_count == 0 || mean_word_confidence < config.min_mean_confidence;

    let recommend_pass2 = !instrumental && (has_anomalies || low_confidence);
    let block_auto_publish =
        instrumental || has_anomalies || low_confidence || has_unexpanded_repeats;

    AlignmentDiagnostics {
        sync_mode,
        fallback_reason,
        mean_word_confidence,
        mean_boundary_confidence,
        boundary_confidence_variance,
        viterbi_total_score,
        used_boundary_stars,
        anomalies,
        recommend_pass2,
        block_auto_publish,
    }
}

fn detect_collapsed_ending(
    lines: &[SyncedLine],
    audio_duration_ms: u64,
    config: &ViterbiConfig,
) -> Option<AlignmentAnomaly> {
    if lines.len() < 3 || audio_duration_ms == 0 {
        return None;
    }

    let trailing_lines = (lines.len() / 4).clamp(2, 5).min(lines.len());
    let tail = &lines[lines.len() - trailing_lines..];
    let tail_start = tail.first()?.start_ms;
    let tail_end = tail.last()?.end_ms;
    let tail_span_ms = tail_end.saturating_sub(tail_start);

    let tail_words: usize = tail.iter().map(|l| l.words.len()).sum();
    if tail_words < 4 {
        return None;
    }

    // Must be jammed against the tail of the track (within final 2.5s of audio).
    let near_audio_end = audio_duration_ms.saturating_sub(tail_end) <= 2_500;
    if !near_audio_end {
        return None;
    }

    let mean_word_duration_ms = tail_span_ms as f64 / tail_words as f64;
    let tail_syllables: usize = tail.iter().map(|l| estimate_syllables(&l.text)).sum();
    let tail_syl_rate = if tail_span_ms == 0 {
        f64::INFINITY
    } else {
        tail_syllables as f64 / (tail_span_ms as f64 / 1000.0)
    };

    if mean_word_duration_ms < 90.0
        || tail_syl_rate > config.max_syllables_per_sec
        || (tail_span_ms < 1_000 && tail_words >= 6)
    {
        return Some(AlignmentAnomaly::CollapsedEnding {
            trailing_lines,
            trailing_span_ms: tail_span_ms,
            mean_word_duration_ms,
            audio_duration_ms,
        });
    }

    None
}

fn compute_mean_and_variance(values: &[f32]) -> (f32, f32) {
    if values.is_empty() {
        return (0.0, 0.0);
    }
    let n = values.len() as f64;
    let mean = values
        .iter()
        .map(|&v| f64::from(if v.is_finite() { v } else { 0.0 }))
        .sum::<f64>()
        / n;
    let variance = values
        .iter()
        .map(|&v| {
            let x = f64::from(if v.is_finite() { v } else { 0.0 }) - mean;
            x * x
        })
        .sum::<f64>()
        / n;
    (mean as f32, variance as f32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aligner::{
        ALIGNER_NUM_CLASSES, AlignerConfig, MMS_VOCAB_SIZE, assess_instrumental_from_log_probs,
        log_softmax_and_append_star, mms_char_to_id,
    };
    use lyricsync_text::Romanizer;

    /// Reference naive full-matrix exact CTC Viterbi storing the entire `T x N` backpointer grid
    /// in RAM, used to verify bit-identical path & score equivalence with checkpointed Viterbi.
    fn naive_full_matrix_viterbi(
        emissions: &[f32],
        num_frames: usize,
        vocab_size: usize,
        targets: &[u8],
    ) -> ViterbiPath {
        let num_states = 2 * targets.len() + 1;
        let (state_class, can_skip) = build_ctc_state_tables(targets);

        let mut dp = vec![f32::NEG_INFINITY; num_frames * num_states];
        let mut bp = vec![BP_STAY; num_frames * num_states];

        dp[0] = emissions[state_class[0] as usize];
        dp[1] = emissions[state_class[1] as usize];

        for t in 1..num_frames {
            let emit_row = &emissions[t * vocab_size..(t + 1) * vocab_size];
            let prev_off = (t - 1) * num_states;
            let curr_off = t * num_states;

            for s in 0..num_states {
                let mut best = dp[prev_off + s];
                let mut best_bp = BP_STAY;

                if s >= 1 {
                    let cand = dp[prev_off + s - 1];
                    if cand > best {
                        best = cand;
                        best_bp = BP_STEP;
                    }
                }
                if can_skip[s] {
                    let cand = dp[prev_off + s - 2];
                    if cand > best {
                        best = cand;
                        best_bp = BP_SKIP;
                    }
                }

                bp[curr_off + s] = best_bp;
                dp[curr_off + s] = if best.is_finite() {
                    best + emit_row[state_class[s] as usize]
                } else {
                    f32::NEG_INFINITY
                };
            }
        }

        let last_off = (num_frames - 1) * num_states;
        let last_label = num_states - 2;
        let last_blank = num_states - 1;
        let (mut cur, total_score) = if dp[last_off + last_blank] >= dp[last_off + last_label] {
            (last_blank, dp[last_off + last_blank])
        } else {
            (last_label, dp[last_off + last_label])
        };

        let mut states = vec![0usize; num_frames];
        for t in (1..num_frames).rev() {
            states[t] = cur;
            let step = bp[t * num_states + cur];
            cur -= step as usize;
        }
        states[0] = cur;

        ViterbiPath {
            states,
            total_score,
            checkpoints_stored: 0,
        }
    }

    /// Deterministic PRNG (xorshift64*) so tests are 100% reproducible with zero extra crates.
    struct XorShift64(u64);
    impl XorShift64 {
        fn next_f32_unit(&mut self) -> f32 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            let val = x.wrapping_mul(0x2545_F491_4F6C_DD1D);
            ((val >> 40) as f32) / ((1u32 << 24) as f32)
        }
    }

    fn make_log_probs_from_raw(raw_31: &[f32], num_frames: usize, star_lp: f32) -> StitchedLogits {
        StitchedLogits {
            num_frames,
            vocab_size: ALIGNER_NUM_CLASSES,
            data: log_softmax_and_append_star(raw_31, num_frames, star_lp),
        }
    }

    /// Paints clean phonetic spikes for an ASCII word starting at `start_frame`, with
    /// `frames_per_char` active frames per character and 2 blank frames between repeated letters.
    fn paint_word(
        raw_31: &mut [f32],
        word: &str,
        start_frame: usize,
        frames_per_char: usize,
        peak_logit: f32,
    ) -> usize {
        let mut cursor = start_frame;
        let mut prev_id: Option<usize> = None;
        for ch in word.chars() {
            let id = mms_char_to_id(ch).expect("valid mms char");
            if prev_id == Some(id) {
                // Separate consecutive identical CTC tokens with blank frames
                for f in cursor..cursor + 2 {
                    let row = &mut raw_31[f * MMS_VOCAB_SIZE..(f + 1) * MMS_VOCAB_SIZE];
                    row.fill(-5.0);
                    row[BLANK_ID] = peak_logit;
                }
                cursor += 2;
            }
            for f in cursor..cursor + frames_per_char {
                let row = &mut raw_31[f * MMS_VOCAB_SIZE..(f + 1) * MMS_VOCAB_SIZE];
                row.fill(-5.0);
                row[id] = peak_logit;
            }
            cursor += frames_per_char;
            prev_id = Some(id);
        }
        cursor
    }

    #[test]
    fn checkpointed_viterbi_matches_naive_full_matrix_bit_identically_across_edge_cases() {
        let mut rng = XorShift64(0xDEAD_BEEF_CAFE_1234);

        // Include exact checkpoint multiples, +1, -1, tiny clips, and repeated characters ("bookkeeper").
        let cases: &[(usize, &str, usize)] = &[
            (25, "hello", 1),
            (25, "hello", 7),
            (250, "bookkeeper", 250),
            (251, "bookkeeper", 250),
            (500, "hello world today", 250),
            (501, "hello world today", 250),
            (777, "aabbccdd", 250),
            (100, "a", 13),
        ];

        for &(num_frames, text, k) in cases {
            let mut targets = Vec::new();
            targets.push(STAR_ID as u8);
            for ch in text.chars() {
                if let Some(id) = mms_char_to_id(ch) {
                    targets.push(id as u8);
                } else {
                    targets.push(STAR_ID as u8);
                }
            }
            targets.push(STAR_ID as u8);

            let mut raw = vec![0.0_f32; num_frames * MMS_VOCAB_SIZE];
            for v in &mut raw {
                *v = (rng.next_f32_unit() - 0.5) * 6.0;
            }
            let logits = make_log_probs_from_raw(&raw, num_frames, 0.0);

            let expected = naive_full_matrix_viterbi(
                &logits.data,
                num_frames,
                ALIGNER_NUM_CLASSES,
                &targets,
            );
            let actual = viterbi_align_checkpointed(
                &logits.data,
                num_frames,
                ALIGNER_NUM_CLASSES,
                &targets,
                k,
            )
            .expect("checkpointed viterbi must succeed");

            assert_eq!(
                actual.total_score.to_bits(),
                expected.total_score.to_bits(),
                "score mismatch for T={num_frames}, K={k}, text={text:?}"
            );
            assert_eq!(
                actual.states, expected.states,
                "path mismatch for T={num_frames}, K={k}, text={text:?}"
            );
        }
    }

    #[test]
    fn synthetic_60_second_star_solo_gap_matches_naive_bit_identically_and_never_stretches_words() {
        // Track layout at 20 ms/frame:
        // - 0..50 (0.0s .. 1.0s): instrumental intro (noisy non-blank guitar chords)
        // - 50..120 (1.0s .. 2.4s): Line 0 "hello world"
        // - 120..3120 (2.4s .. 62.4s): EXACT 60-SECOND (3000-frame) GUITAR SOLO with noisy logits
        // - 3120..3200 (62.4s .. 64.0s): Line 1 "again today"
        // - 3200..3300 (64.0s .. 66.0s): instrumental outro
        let total_frames = 3_300usize;
        let mut raw = vec![-4.0_f32; total_frames * MMS_VOCAB_SIZE];
        let mut rng = XorShift64(0x00C0_FFEE_9988_7766);

        // Fill intro, 60s guitar solo, and outro with realistic noisy non-vocal instrumental clutter
        // (where `<blank>` is NOT 1.0, simulating loud distorted guitar harmonics).
        for f in 0..total_frames {
            let row = &mut raw[f * MMS_VOCAB_SIZE..(f + 1) * MMS_VOCAB_SIZE];
            for slot in row.iter_mut() {
                *slot = (rng.next_f32_unit() - 0.5) * 2.0;
            }
            row[BLANK_ID] = 0.4;
        }

        // Paint Line 0: "hello" at frames 50..77, brief 6-frame vocal pause, "world" at 83..108
        let hello_end = paint_word(&mut raw, "hello", 50, 5, 8.0);
        let world_start = hello_end + 6;
        for f in hello_end..world_start {
            let row = &mut raw[f * MMS_VOCAB_SIZE..(f + 1) * MMS_VOCAB_SIZE];
            row.fill(-5.0);
            row[BLANK_ID] = 6.0;
        }
        let world_end = paint_word(&mut raw, "world", world_start, 5, 8.0);
        assert!(world_end <= 120);

        // Exact 60-second (3000-frame) guitar solo spans frames `world_end .. world_end + 3000`!
        let again_start = world_end + 3_000;
        let again_end = paint_word(&mut raw, "again", again_start, 5, 8.0);
        let today_start = again_end + 5;
        for f in again_end..today_start {
            let row = &mut raw[f * MMS_VOCAB_SIZE..(f + 1) * MMS_VOCAB_SIZE];
            row.fill(-5.0);
            row[BLANK_ID] = 6.0;
        }
        let _today_end = paint_word(&mut raw, "today", today_start, 5, 8.0);

        let logits = make_log_probs_from_raw(&raw, total_frames, 0.0);

        let romanizer = Romanizer::with_fallback(Some("en"));
        let tokenized = romanizer
            .tokenize_lyrics("hello world\nagain today", Some("en"))
            .unwrap();

        let plan = build_target_plan(&tokenized, true);
        let naive = naive_full_matrix_viterbi(
            &logits.data,
            total_frames,
            ALIGNER_NUM_CLASSES,
            &plan.targets,
        );
        let checkpointed = viterbi_align_checkpointed(
            &logits.data,
            total_frames,
            ALIGNER_NUM_CLASSES,
            &plan.targets,
            DEFAULT_CHECKPOINT_INTERVAL,
        )
        .unwrap();

        // 1. Bit-identical path & score vs naive full-matrix Viterbi!
        assert_eq!(checkpointed.total_score.to_bits(), naive.total_score.to_bits());
        assert_eq!(checkpointed.states, naive.states);
        assert_eq!(
            checkpointed.checkpoints_stored,
            (total_frames - 1) / DEFAULT_CHECKPOINT_INTERVAL + 1
        );

        // 2. End-to-end alignment: verify the 60-second solo was absorbed by `<star>` without
        // stretching "world" or "again"!
        let assessment = assess_instrumental_from_log_probs(&logits, &AlignerConfig::default());
        let output = align_tokenized_lyrics(
            &logits,
            &tokenized,
            assessment.metrics,
            false,
            &ViterbiConfig::default(),
        )
        .unwrap();

        assert_eq!(output.lines.len(), 2);
        let line0 = &output.lines[0];
        let line1 = &output.lines[1];

        let world = &line0.words[1];
        let again = &line1.words[0];

        assert_eq!(world.text, "world");
        assert_eq!(again.text, "again ");

        // "world" must stay tight near 1.6s..2.4s (< 1000ms duration), NEVER stretched across solo!
        assert!(
            world.duration_ms() < 1_000,
            "word before 60s solo must not stretch, got {} ms ({:?})",
            world.duration_ms(),
            world
        );
        assert!(
            world.end_ms <= 2_500,
            "word before solo ended too late: {} ms",
            world.end_ms
        );

        // "again" must start right after the 60s solo (~62.16s) and stay tight (< 1000ms duration)!
        let expected_again_ms = again_start as u64 * FRAME_DURATION_MS;
        assert!(
            again.start_ms >= expected_again_ms && again.start_ms <= expected_again_ms + 200,
            "word after 60s solo drifted: start_ms={} (expected ~{expected_again_ms})",
            again.start_ms
        );
        assert!(
            again.duration_ms() < 1_000,
            "word after 60s solo must not stretch, got {} ms",
            again.duration_ms()
        );

        // Inter-line gap must reflect the exact 60-second (60,000 ms) solo!
        let solo_gap_ms = line1.start_ms.saturating_sub(line0.end_ms);
        assert!(
            (59_800..=60_400).contains(&solo_gap_ms),
            "expected ~60s solo gap cleanly absorbed by <star>, got {solo_gap_ms} ms"
        );
        assert!(
            output.diagnostics.anomalies.is_empty(),
            "expected zero structural anomalies, got {:?}",
            output.diagnostics.anomalies
        );
        assert_eq!(output.sync_mode, SyncMode::WordSynced);
    }

    #[test]
    fn ten_minute_rap_track_memory_stays_strictly_under_20_mib() {
        // 10-minute rapid-fire rap track: 600s = 30,000 frames, ~7,500 target symbols (~1500 words).
        let bytes = estimated_checkpointed_viterbi_bytes(30_000, 7_500, DEFAULT_CHECKPOINT_INTERVAL);
        let mib = bytes as f64 / (1024.0 * 1024.0);
        assert!(
            bytes < 20 * 1024 * 1024,
            "10-minute rap track Viterbi RAM must be < 20 MiB, got {mib:.2} MiB ({bytes} bytes)"
        );
    }

    #[test]
    fn unvocalized_abjad_internal_star_absorbs_unwritten_vowels() {
        // Arabic unvocalized word "كتب" (k-t-b -> `k<star>t<star>b` in crates/text) sung as "ka-ta-ba"
        let romanizer = Romanizer::with_fallback(Some("ar"));
        let tokenized = romanizer.tokenize_lyrics("كتب", Some("ar")).unwrap();
        let syms = &tokenized.lines[0].tokens[0].ctc_symbols;
        assert!(
            syms.contains(&lyricsync_text::CtcSymbol::Star),
            "expected internal <star> in unvocalized Arabic token, got {syms:?}"
        );

        let total_frames = 120usize;
        let mut raw = vec![-5.0_f32; total_frames * MMS_VOCAB_SIZE];
        for f in 0..total_frames {
            raw[f * MMS_VOCAB_SIZE + BLANK_ID] = 4.0;
        }
        // Sung "kataba" at frames 30..65 (note unwritten 'a' vowels between k, t, b!)
        paint_word(&mut raw, "kataba", 30, 5, 8.0);

        let logits = make_log_probs_from_raw(&raw, total_frames, 0.0);
        let output = align_tokenized_lyrics(
            &logits,
            &tokenized,
            CtcVocalMetrics {
                non_blank_ratio: 0.25,
                mean_frame_entropy: 0.2,
            },
            false,
            &ViterbiConfig::default(),
        )
        .unwrap();

        let word = &output.lines[0].words[0];
        assert_eq!(word.text, "كتب");
        assert!(word.start_ms >= 500 && word.start_ms <= 750, "start={}", word.start_ms);
        assert!(word.end_ms >= 1_000 && word.end_ms <= 1_400, "end={}", word.end_ms);
        assert!(word.confidence > 0.85, "conf={}", word.confidence);
    }

    #[test]
    fn anomaly_detection_flags_long_word_fast_syllables_and_collapsed_ending() {
        let lines = vec![
            SyncedLine {
                start_ms: 0,
                end_ms: 5_000,
                text: "Stretched word".to_owned(),
                words: vec![
                    SyncedWord {
                        text: "Stretched ".to_owned(),
                        start_ms: 0,
                        end_ms: 4_500, // > 4000ms anomaly!
                        confidence: 0.90,
                    },
                    SyncedWord {
                        text: "word".to_owned(),
                        start_ms: 4_500,
                        end_ms: 5_000,
                        confidence: 0.90,
                    },
                ],
            },
            // Collapsed ending: 2 trailing lines crammed into last 300ms of a 10s track
            SyncedLine {
                start_ms: 9_600,
                end_ms: 9_760,
                text: "impossible rapid fire ending line".to_owned(),
                words: vec![
                    SyncedWord { text: "impossible ".into(), start_ms: 9_600, end_ms: 9_640, confidence: 0.85 },
                    SyncedWord { text: "rapid ".into(), start_ms: 9_640, end_ms: 9_680, confidence: 0.85 },
                    SyncedWord { text: "fire ".into(), start_ms: 9_680, end_ms: 9_720, confidence: 0.85 },
                    SyncedWord { text: "ending ".into(), start_ms: 9_720, end_ms: 9_740, confidence: 0.85 },
                    SyncedWord { text: "line".into(), start_ms: 9_740, end_ms: 9_760, confidence: 0.85 },
                ],
            },
            SyncedLine {
                start_ms: 9_760,
                end_ms: 9_900,
                text: "crammed right against the end".to_owned(),
                words: vec![
                    SyncedWord { text: "crammed ".into(), start_ms: 9_760, end_ms: 9_800, confidence: 0.85 },
                    SyncedWord { text: "right ".into(), start_ms: 9_800, end_ms: 9_830, confidence: 0.85 },
                    SyncedWord { text: "against ".into(), start_ms: 9_830, end_ms: 9_860, confidence: 0.85 },
                    SyncedWord { text: "the ".into(), start_ms: 9_860, end_ms: 9_880, confidence: 0.85 },
                    SyncedWord { text: "end".into(), start_ms: 9_880, end_ms: 9_900, confidence: 0.85 },
                ],
            },
        ];

        let boundary_confs = vec![0.9; 12];
        let diag = evaluate_alignment_diagnostics(
            &lines,
            &boundary_confs,
            10_000,
            -50.0,
            true,
            false,
            false,
            &ViterbiConfig::default(),
        );

        assert!(diag.anomalies.iter().any(|a| matches!(a, AlignmentAnomaly::WordTooLong { .. })));
        assert!(diag.anomalies.iter().any(|a| matches!(a, AlignmentAnomaly::ImpossibleSyllableRate { .. })));
        assert!(diag.anomalies.iter().any(|a| matches!(a, AlignmentAnomaly::CollapsedEnding { .. })));
        assert!(diag.recommend_pass2);
        assert!(diag.block_auto_publish);
    }

    #[test]
    fn high_word_boundary_confidence_variance_falls_back_to_line_synced() {
        let lines = vec![SyncedLine {
            start_ms: 1_000,
            end_ms: 4_000,
            text: "one two three four".to_owned(),
            words: vec![
                SyncedWord { text: "one ".into(), start_ms: 1_000, end_ms: 1_700, confidence: 0.95 },
                SyncedWord { text: "two ".into(), start_ms: 1_700, end_ms: 2_400, confidence: 0.12 },
                SyncedWord { text: "three ".into(), start_ms: 2_400, end_ms: 3_200, confidence: 0.96 },
                SyncedWord { text: "four".into(), start_ms: 3_200, end_ms: 4_000, confidence: 0.10 },
            ],
        }];

        // Alternating crisp & muddy word boundaries -> variance ≈ 0.18 > 0.06 threshold
        let jittery_boundaries = vec![0.95, 0.12, 0.96, 0.10];
        let diag = evaluate_alignment_diagnostics(
            &lines,
            &jittery_boundaries,
            5_000,
            -20.0,
            true,
            false,
            false,
            &ViterbiConfig::default(),
        );

        assert_eq!(diag.sync_mode, SyncMode::LineSynced);
        assert!(matches!(
            diag.fallback_reason,
            Some(LineSyncFallbackReason::HighBoundaryConfidenceVariance { .. })
        ));
        assert!(diag.boundary_confidence_variance > DEFAULT_MAX_BOUNDARY_CONFIDENCE_VARIANCE);
    }

    #[test]
    fn verified_non_empty_lyrics_never_trigger_instrumental_screen_wipe() {
        let total_frames = 120usize;
        // High-entropy uniform logits that trip raw CTC instrumental assessment.
        let raw = vec![0.0_f32; total_frames * MMS_VOCAB_SIZE];
        let logits = make_log_probs_from_raw(&raw, total_frames, 0.0);
        let assessment = assess_instrumental_from_log_probs(&logits, &AlignerConfig::default());
        assert!(assessment.is_instrumental);

        let romanizer = Romanizer::with_fallback(Some("ru"));
        let tokenized = romanizer
            .tokenize_lyrics("Не забывай меня", Some("ru"))
            .unwrap();

        let output = align_tokenized_lyrics(
            &logits,
            &tokenized,
            assessment.metrics,
            assessment.is_instrumental,
            &ViterbiConfig::default(),
        )
        .unwrap();

        assert!(
            !output.instrumental,
            "verified non-empty lyrics must NEVER be wiped out to instrumental"
        );
        assert!(!output.lines.is_empty());
        // Still holds auto-publish via low confidence / publish gate while allowing Pass 2 rescue!
        assert!(output.diagnostics.block_auto_publish);
        assert!(output.diagnostics.recommend_pass2);
    }
}
