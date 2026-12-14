//! Pass 2 sequential vocal separation (`htdemucs-ft-vocals-onnx`) via parent-owned Windows
//! named pagefile shared memory (`OpenFileMappingW` — zero SSD writes).
//!
//! Pipeline:
//! 1. Open parent-owned named section (`Local\LyricSync_...`) and read 44.1 kHz stereo `f32` PCM.
//! 2. Load `htdemucs_ft_vocals.onnx` (`fp16weights`) strictly on the ONNX Runtime CPU EP.
//! 3. Run inference in exact `[1, 2, 343980]` (7.8-second) overlap-add chunks with Hann or
//!    triangular crossfade weighting.
//! 4. Immediately discard stems `0` (`drums`), `1` (`bass`), and `2` (`other`) and accumulate
//!    ONLY stem `3` (`vocals`) directly into the overlap-add buffers.
//! 5. Mix isolated stereo vocals to phase-safe mono and downsample `44.1 kHz -> 16 kHz` via
//!    `lyricsync-audio`.
//! 6. Write the 16 kHz mono vocals into the output named `CreateFileMapping` section (either
//!    dedicated `--out-shm` / header `out_shm_name`, or in-place back into `--shm`), drop the
//!    ONNX session, and exit immediately so Windows reclaims ~0.9 GB RAM before `aligner` starts.

use std::f64::consts::PI;
use std::path::{Path, PathBuf};

use lyricsync_audio::{
    DecodeError, PASS1_SAMPLE_RATE, PASS2_SAMPLE_RATE, phase_safe_stereo_to_mono,
    resample_interleaved,
};
use ort::session::Session;
use ort::value::TensorRef;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::ort_env::{OrtInitError, OrtRuntimeConfig, create_cpu_session};
use crate::shm::{
    NamedShm, SHM_HEADER_VERSION, ShmAccess, ShmError, ShmPcmHeader, ShmPcmLayout, ShmPcmStage,
};

/// Required input sample rate for `htdemucs-ft-vocals-onnx` (`44.1 kHz`).
pub const DEMUCS_SAMPLE_RATE: u32 = PASS2_SAMPLE_RATE;

/// Exact chunk length required by `htdemucs-ft-vocals-onnx`: `343,980` samples (`7.8s` at `44.1 kHz`).
pub const DEMUCS_CHUNK_SAMPLES: usize = 343_980;

/// Number of output stems in `htdemucs-ft-vocals-onnx` (`[drums, bass, other, vocals]`).
pub const DEMUCS_NUM_STEMS: usize = 4;

/// Stem axis index for isolated vocals (`row 3` in `[1, 4, 2, 343980]`).
pub const DEMUCS_VOCALS_STEM_INDEX: usize = 3;

/// Default fractional chunk overlap (`0.25` = 25% overlap = `85,995` samples = `1.95s`).
pub const DEFAULT_DEMUCS_OVERLAP: f32 = 0.25;

/// Overlap-add fade window shape applied to every 7.8s Demucs chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlapFadeWindow {
    /// Raised-cosine Hann taper (strictly positive endpoints, zero-slope seamless crossfade).
    Hann,
    /// Linear triangular taper matching Facebook Research Demucs (`transition_power = 1.0`).
    Triangular,
}

/// Configuration for Pass 2 `htdemucs-ft-vocals-onnx` vocal separation.
#[derive(Debug, Clone, PartialEq)]
pub struct SeparateConfig {
    /// Overlap ratio in `[0.0, 0.75]` between consecutive `343,980`-sample chunks (default `0.25`).
    pub overlap: f32,
    /// Crossfade window shape (`Hann` default, or `Triangular`).
    pub fade_window: OverlapFadeWindow,
}

impl Default for SeparateConfig {
    fn default() -> Self {
        Self {
            overlap: DEFAULT_DEMUCS_OVERLAP,
            fade_window: OverlapFadeWindow::Hann,
        }
    }
}

/// Summary returned after writing separated 16 kHz mono vocals to shared memory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeparationReport {
    pub input_frames_44k: usize,
    pub output_frames_16k: usize,
    pub chunks_processed: usize,
    pub output_shm_name: String,
}

/// Errors produced during Pass 2 vocal separation.
#[derive(Debug, Error)]
pub enum SeparateError {
    #[error(transparent)]
    Shm(#[from] ShmError),

    #[error(transparent)]
    OrtInit(#[from] OrtInitError),

    #[error("ONNX Demucs inference failed: {0}")]
    Ort(#[from] ort::Error),

    #[error("resampling isolated vocals failed: {0}")]
    Resample(#[from] DecodeError),

    #[error("Demucs requires 44100 Hz input PCM, got {actual} Hz")]
    UnexpectedSampleRate { actual: u32 },

    #[error("Demucs requires stereo (2ch) or mono (1ch) PCM, got {channels} channels")]
    UnsupportedChannels { channels: u32 },

    #[error("empty input PCM buffer (0 frames)")]
    EmptyInput,

    #[error("invalid overlap ratio {0} (must be finite and in [0.0, 0.75])")]
    InvalidOverlap(f32),

    #[error(
        "unexpected Demucs output shape {shape:?} (expected [1, 4, 2, 343980] or [4, 2, 343980])"
    )]
    UnexpectedOutputShape { shape: Vec<i64> },
}

/// Loaded `htdemucs-ft-vocals-onnx` CPU-EP session.
pub struct DemucsVocalsModel {
    model_path: PathBuf,
    session: Session,
    input_name: String,
    output_name: String,
}

impl DemucsVocalsModel {
    /// Loads `htdemucs_ft_vocals.onnx` (`fp16weights`) strictly on CPU EP with low-resource hygiene.
    pub fn load(
        model_path: impl AsRef<Path>,
        ort_cfg: &OrtRuntimeConfig,
    ) -> Result<Self, SeparateError> {
        let model_path = model_path.as_ref().to_path_buf();
        let session = create_cpu_session(&model_path, ort_cfg)?;

        let input_name = session
            .inputs()
            .iter()
            .find(|i| i.name() == "mix" || i.name() == "input")
            .or_else(|| session.inputs().first())
            .map(|i| i.name().to_owned())
            .unwrap_or_else(|| "mix".to_owned());

        let output_name = session
            .outputs()
            .iter()
            .find(|o| o.name() == "stems" || o.name() == "output")
            .or_else(|| session.outputs().first())
            .map(|o| o.name().to_owned())
            .unwrap_or_else(|| "stems".to_owned());

        Ok(Self {
            model_path,
            session,
            input_name,
            output_name,
        })
    }

    /// Path of the loaded Demucs `.onnx` model.
    #[must_use]
    pub fn model_path(&self) -> &Path {
        &self.model_path
    }

    /// Runs a single `[1, 2, 343980]` chunk through `htdemucs-ft-vocals-onnx`, IMMEDIATELY discards
    /// stems `0`, `1`, and `2` (`drums`, `bass`, `other`), and copies ONLY stem `3` (`vocals`)
    /// into caller-provided `out_vocal_l` and `out_vocal_r` slices.
    pub fn run_chunk_vocals_only(
        &mut self,
        chunk_planar_2x_n: &[f32],
        out_vocal_l: &mut [f32],
        out_vocal_r: &mut [f32],
    ) -> Result<(), SeparateError> {
        debug_assert_eq!(chunk_planar_2x_n.len(), 2 * DEMUCS_CHUNK_SAMPLES);
        debug_assert_eq!(out_vocal_l.len(), DEMUCS_CHUNK_SAMPLES);
        debug_assert_eq!(out_vocal_r.len(), DEMUCS_CHUNK_SAMPLES);

        let input_tensor = TensorRef::from_array_view((
            [1usize, 2, DEMUCS_CHUNK_SAMPLES],
            chunk_planar_2x_n,
        ))?;
        let inputs = ort::inputs![self.input_name.as_str() => input_tensor];
        let outputs = self.session.run(inputs)?;

        let output_value = outputs
            .get(self.output_name.as_str())
            .unwrap_or(&outputs[0]);
        let (shape, data) = output_value.try_extract_tensor::<f32>()?;
        let dims: Vec<i64> = shape.iter().copied().collect();

        let (vocal_l, vocal_r) = extract_vocals_stem_slices(&dims, data)?;
        out_vocal_l.copy_from_slice(vocal_l);
        out_vocal_r.copy_from_slice(vocal_r);

        // `outputs` (including stems 0, 1, 2) is dropped immediately upon returning.
        Ok(())
    }

    /// Runs overlap-add vocal separation on stereo 44.1 kHz planar PCM and downsamples the
    /// isolated vocals to 16 kHz mono PCM.
    pub fn separate_to_16k_mono(
        &mut self,
        left_44k: &[f32],
        right_44k: &[f32],
        config: &SeparateConfig,
    ) -> Result<(Vec<f32>, usize), SeparateError> {
        separate_stereo_44k_to_16k_mono_with(
            left_44k,
            right_44k,
            config,
            |chunk_planar, out_l, out_r| self.run_chunk_vocals_only(chunk_planar, out_l, out_r),
        )
    }
}

/// Extracts ONLY stem `3` (`vocals`) `(left, right)` slices from a Demucs output tensor without
/// allocating or touching stems `0` (`drums`), `1` (`bass`), or `2` (`other`).
pub fn extract_vocals_stem_slices<'a>(
    dims: &[i64],
    data: &'a [f32],
) -> Result<(&'a [f32], &'a [f32]), SeparateError> {
    let chunk_len = DEMUCS_CHUNK_SAMPLES;
    let stem_stride = 2 * chunk_len;

    match dims {
        // Standard 4-stem HT-Demucs: [1, 4, 2, 343980] or [4, 2, 343980] -> keep ONLY row 3.
        [1, 4, 2, n] | [4, 2, n]
            if *n as usize == chunk_len && data.len() == DEMUCS_NUM_STEMS * stem_stride =>
        {
            let base = DEMUCS_VOCALS_STEM_INDEX * stem_stride;
            Ok((
                &data[base..base + chunk_len],
                &data[base + chunk_len..base + 2 * chunk_len],
            ))
        }
        // Single-stem vocals-only export fallback: [1, 1, 2, 343980] or [1, 2, 343980].
        [1, 1, 2, n] | [1, 2, n] if *n as usize == chunk_len && data.len() == stem_stride => {
            Ok((&data[..chunk_len], &data[chunk_len..2 * chunk_len]))
        }
        _ => Err(SeparateError::UnexpectedOutputShape {
            shape: dims.to_vec(),
        }),
    }
}

/// Builds a strictly positive overlap-add fade weight vector of length `len` (`343,980`).
///
/// Both [`OverlapFadeWindow::Hann`] and [`OverlapFadeWindow::Triangular`] stay strictly `> 0.0`
/// even at index `0` and `len - 1`, guaranteeing division-by-zero-free normalized overlap-add.
#[must_use]
pub fn build_fade_weights(len: usize, shape: OverlapFadeWindow) -> Vec<f32> {
    if len == 0 {
        return Vec::new();
    }
    if len == 1 {
        return vec![1.0];
    }

    let mut weights = Vec::with_capacity(len);
    match shape {
        OverlapFadeWindow::Hann => {
            // Half-sample shifted Hann: `0.5 * (1 - cos(2*pi*(i + 0.5) / len))`, strictly > 0.
            let denom = len as f64;
            for i in 0..len {
                let phase = 2.0 * PI * (i as f64 + 0.5) / denom;
                let w = 0.5 * (1.0 - phase.cos());
                weights.push((w as f32).max(1e-5));
            }
        }
        OverlapFadeWindow::Triangular => {
            // Exact Demucs triangular taper: ramps 1..=half, then (len - half)..=1 normalized to 1.0.
            let half = len / 2;
            let max_val = half.max(len - half) as f32;
            for i in 0..half {
                weights.push((i + 1) as f32 / max_val);
            }
            for i in (1..=(len - half)).rev() {
                weights.push(i as f32 / max_val);
            }
        }
    }
    weights
}

/// Computes the exact chunk start offsets needed to cover `total_frames` with `chunk_len`
/// windows and fractional `overlap`.
#[must_use]
pub fn plan_overlap_chunk_offsets(
    total_frames: usize,
    chunk_len: usize,
    overlap: f32,
) -> Vec<usize> {
    if total_frames == 0 || chunk_len == 0 {
        return Vec::new();
    }
    if total_frames <= chunk_len {
        return vec![0];
    }

    let hop = ((chunk_len as f64) * (1.0 - f64::from(overlap)))
        .round()
        .max(1.0) as usize;
    let mut offsets = Vec::new();
    let mut pos = 0usize;

    while pos + chunk_len < total_frames {
        offsets.push(pos);
        pos += hop;
    }

    let tail_offset = total_frames - chunk_len;
    if offsets.last().copied() != Some(tail_offset) {
        offsets.push(tail_offset);
    }

    offsets
}

/// Runs exact `[1, 2, 343980]` overlap-add vocal separation using an injectable chunk callback,
/// mixes isolated stereo vocals to phase-safe mono, and downsamples `44.1 kHz -> 16 kHz`.
pub fn separate_stereo_44k_to_16k_mono_with<F>(
    left_44k: &[f32],
    right_44k: &[f32],
    config: &SeparateConfig,
    mut run_chunk: F,
) -> Result<(Vec<f32>, usize), SeparateError>
where
    F: FnMut(&[f32], &mut [f32], &mut [f32]) -> Result<(), SeparateError>,
{
    if !config.overlap.is_finite() || !(0.0..=0.75).contains(&config.overlap) {
        return Err(SeparateError::InvalidOverlap(config.overlap));
    }

    let total_frames = left_44k.len().min(right_44k.len());
    if total_frames == 0 {
        return Err(SeparateError::EmptyInput);
    }

    let offsets = plan_overlap_chunk_offsets(total_frames, DEMUCS_CHUNK_SAMPLES, config.overlap);
    let fade = build_fade_weights(DEMUCS_CHUNK_SAMPLES, config.fade_window);

    let mut acc_l = vec![0.0_f32; total_frames];
    let mut acc_r = vec![0.0_f32; total_frames];
    let mut weight_sum = vec![0.0_f32; total_frames];

    // Single reusable chunk input/output scratch buffers (zero per-chunk heap churn).
    let mut chunk_in = vec![0.0_f32; 2 * DEMUCS_CHUNK_SAMPLES];
    let mut chunk_vocal_l = vec![0.0_f32; DEMUCS_CHUNK_SAMPLES];
    let mut chunk_vocal_r = vec![0.0_f32; DEMUCS_CHUNK_SAMPLES];

    for &offset in &offsets {
        let valid_len = (total_frames - offset).min(DEMUCS_CHUNK_SAMPLES);

        chunk_in[..valid_len].copy_from_slice(&left_44k[offset..offset + valid_len]);
        if valid_len < DEMUCS_CHUNK_SAMPLES {
            chunk_in[valid_len..DEMUCS_CHUNK_SAMPLES].fill(0.0);
        }

        let r_base = DEMUCS_CHUNK_SAMPLES;
        chunk_in[r_base..r_base + valid_len]
            .copy_from_slice(&right_44k[offset..offset + valid_len]);
        if valid_len < DEMUCS_CHUNK_SAMPLES {
            chunk_in[r_base + valid_len..r_base + DEMUCS_CHUNK_SAMPLES].fill(0.0);
        }

        run_chunk(&chunk_in, &mut chunk_vocal_l, &mut chunk_vocal_r)?;

        for i in 0..valid_len {
            let w = fade[i];
            let dst = offset + i;
            acc_l[dst] += chunk_vocal_l[i] * w;
            acc_r[dst] += chunk_vocal_r[i] * w;
            weight_sum[dst] += w;
        }
    }

    // Drop scratch chunk buffers immediately before downmixing/resampling.
    drop(chunk_in);
    drop(chunk_vocal_l);
    drop(chunk_vocal_r);
    drop(fade);

    for i in 0..total_frames {
        let w = weight_sum[i];
        if w > 0.0 {
            let inv = 1.0 / w;
            acc_l[i] *= inv;
            acc_r[i] *= inv;
        }
    }
    drop(weight_sum);

    // Phase-safe vocal-band stereo-to-mono at 44.1 kHz, then downsample cleanly to 16 kHz mono.
    let mono_44k = phase_safe_stereo_to_mono(&acc_l, &acc_r, DEMUCS_SAMPLE_RATE);
    drop(acc_l);
    drop(acc_r);

    let vocals_16k =
        resample_interleaved(&mono_44k.samples, 1, DEMUCS_SAMPLE_RATE, PASS1_SAMPLE_RATE)?;

    Ok((vocals_16k, offsets.len()))
}

/// Converts a shared-memory PCM buffer into planar stereo `(left, right)` vectors at 44.1 kHz.
pub fn shm_pcm_to_stereo_planar_44k(
    header: &ShmPcmHeader,
    samples: &[f32],
) -> Result<(Vec<f32>, Vec<f32>), SeparateError> {
    if header.sample_rate != DEMUCS_SAMPLE_RATE {
        return Err(SeparateError::UnexpectedSampleRate {
            actual: header.sample_rate,
        });
    }
    let frames = header.num_frames as usize;
    if frames == 0 || samples.is_empty() {
        return Err(SeparateError::EmptyInput);
    }

    match header.channels {
        1 => Ok((samples[..frames].to_vec(), samples[..frames].to_vec())),
        2 => match header.layout {
            ShmPcmLayout::Interleaved => {
                let mut left = Vec::with_capacity(frames);
                let mut right = Vec::with_capacity(frames);
                for pair in samples[..frames * 2].chunks_exact(2) {
                    left.push(pair[0]);
                    right.push(pair[1]);
                }
                Ok((left, right))
            }
            ShmPcmLayout::Planar => Ok((
                samples[..frames].to_vec(),
                samples[frames..frames * 2].to_vec(),
            )),
        },
        other => Err(SeparateError::UnsupportedChannels { channels: other }),
    }
}

/// Executes the full zero-disk Pass 2 subcommand (`lyricsync-worker separate`):
///
/// 1. Opens the parent-owned named pagefile mapping (`OpenFileMappingW` — zero SSD writes).
/// 2. Reads 44.1 kHz stereo PCM into RAM.
/// 3. Runs `htdemucs-ft-vocals-onnx` (`fp16weights`) keeping ONLY stem `3` (`vocals`) and
///    downsamples vocals to 16 kHz mono.
/// 4. Writes 16 kHz mono vocals into the output named `CreateFileMapping` section (`out_shm_override`
///    if provided, else `header.out_shm_name` if embedded, else in-place back into `in_shm_name`).
/// 5. Drops the ONNX model session immediately so the caller can exit and return ~0.9 GB RAM to Windows.
pub fn run_separate_shm(
    in_shm_name: &str,
    out_shm_override: Option<&str>,
    model_path: &Path,
    ort_cfg: &OrtRuntimeConfig,
    sep_cfg: &SeparateConfig,
) -> Result<SeparationReport, SeparateError> {
    let mut model = DemucsVocalsModel::load(model_path, ort_cfg)?;
    let report = run_separate_shm_with(
        in_shm_name,
        out_shm_override,
        sep_cfg,
        |chunk_planar, out_l, out_r| model.run_chunk_vocals_only(chunk_planar, out_l, out_r),
    )?;
    drop(model);
    Ok(report)
}

/// Testable core of [`run_separate_shm`] accepting an injectable chunk separator closure.
pub fn run_separate_shm_with<F>(
    in_shm_name: &str,
    out_shm_override: Option<&str>,
    sep_cfg: &SeparateConfig,
    run_chunk: F,
) -> Result<SeparationReport, SeparateError>
where
    F: FnMut(&[f32], &mut [f32], &mut [f32]) -> Result<(), SeparateError>,
{
    let in_shm = NamedShm::open(in_shm_name, ShmAccess::ReadOnly)?;
    let payload = in_shm.read_pcm()?;
    let target_out_name = out_shm_override
        .map(ToOwned::to_owned)
        .or_else(|| payload.header.out_shm_name.clone())
        .unwrap_or_else(|| in_shm_name.to_owned());

    let (left_44k, right_44k) = shm_pcm_to_stereo_planar_44k(&payload.header, &payload.samples)?;
    let input_frames_44k = left_44k.len();
    drop(payload);
    drop(in_shm);

    let (vocals_16k, chunks_processed) =
        separate_stereo_44k_to_16k_mono_with(&left_44k, &right_44k, sep_cfg, run_chunk)?;
    drop(left_44k);
    drop(right_44k);

    let out_header = ShmPcmHeader {
        version: SHM_HEADER_VERSION,
        stage: ShmPcmStage::SeparatedVocals16kMono,
        sample_rate: PASS1_SAMPLE_RATE,
        channels: 1,
        layout: ShmPcmLayout::Interleaved,
        num_frames: vocals_16k.len() as u64,
        payload_capacity_bytes: 0,
        out_shm_name: None,
    };

    let mut out_shm = NamedShm::open(&target_out_name, ShmAccess::ReadWrite)?;
    out_shm.write_pcm(&out_header, &vocals_16k)?;
    let output_frames_16k = vocals_16k.len();
    drop(out_shm);

    Ok(SeparationReport {
        input_frames_44k,
        output_frames_16k,
        chunks_processed,
        output_shm_name: target_out_name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_vocals_stem_selects_only_row_3_and_discards_stems_0_1_2() {
        let n = DEMUCS_CHUNK_SAMPLES;
        let mut fake_output = vec![0.0_f32; DEMUCS_NUM_STEMS * 2 * n];

        // Fill stems 0 (drums), 1 (bass), 2 (other) with distinct poison values
        fake_output[0..2 * n].fill(11.0);
        fake_output[2 * n..4 * n].fill(22.0);
        fake_output[4 * n..6 * n].fill(33.0);

        // Fill stem 3 (vocals) left = 0.5, right = -0.25
        let base = 3 * 2 * n;
        fake_output[base..base + n].fill(0.5);
        fake_output[base + n..base + 2 * n].fill(-0.25);

        let (vl, vr) =
            extract_vocals_stem_slices(&[1, 4, 2, n as i64], &fake_output).expect("valid 4-stem");
        assert_eq!(vl.len(), n);
        assert_eq!(vr.len(), n);
        assert!(vl.iter().all(|&x| (x - 0.5).abs() < 1e-6));
        assert!(vr.iter().all(|&x| (x + 0.25).abs() < 1e-6));
    }

    #[test]
    fn overlap_add_chunks_reconstruct_multi_chunk_signal_and_downsample_to_16k() {
        // 12 seconds at 44.1 kHz = 529,200 samples (> 343,980 -> requires 2 overlapping chunks)
        let total_44k = 44_100 * 12;
        let freq = 440.0_f64;
        let mut left = Vec::with_capacity(total_44k);
        let mut right = Vec::with_capacity(total_44k);
        for i in 0..total_44k {
            let s = (2.0 * PI * freq * (i as f64) / 44_100.0).sin() as f32 * 0.5;
            left.push(s);
            right.push(s);
        }

        for fade_window in [OverlapFadeWindow::Hann, OverlapFadeWindow::Triangular] {
            let cfg = SeparateConfig {
                overlap: 0.25,
                fade_window,
            };
            let (vocals_16k, chunks) =
                separate_stereo_44k_to_16k_mono_with(&left, &right, &cfg, |inp, out_l, out_r| {
                    assert_eq!(inp.len(), 2 * DEMUCS_CHUNK_SAMPLES);
                    // Identity vocal pass-through simulating isolated vocal stem 3
                    out_l.copy_from_slice(&inp[..DEMUCS_CHUNK_SAMPLES]);
                    out_r.copy_from_slice(&inp[DEMUCS_CHUNK_SAMPLES..2 * DEMUCS_CHUNK_SAMPLES]);
                    Ok(())
                })
                .unwrap();

            assert_eq!(chunks, 2);
            // 12 seconds at 16 kHz ≈ 192,000 samples (small rubato sinc filter edge tolerance)
            let expected_16k = 16_000 * 12;
            assert!(
                vocals_16k.len().abs_diff(expected_16k) <= 512,
                "unexpected 16k length {} vs ~{expected_16k}",
                vocals_16k.len()
            );

            // Check interior RMS matches input 0.5 * sin(wt) -> RMS ≈ 0.3535 (unity overlap-add gain!)
            let mid = &vocals_16k[16_000..vocals_16k.len() - 16_000];
            let rms = lyricsync_audio::compute_rms(mid);
            assert!(
                (rms - 0.3535).abs() < 0.02,
                "fade={fade_window:?} overlap-add gain drifted: rms={rms}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_shm_separate_zero_disk_roundtrip_writes_16k_mono_vocals() {
        let pid = std::process::id();
        let in_name = format!("Local\\LyricSync_test_{pid}_sep_in");
        let out_name = format!("Local\\LyricSync_test_{pid}_sep_out");

        // 1.5s stereo 44.1 kHz input
        let frames_44k = 66_150usize;
        let mut interleaved = Vec::with_capacity(frames_44k * 2);
        for i in 0..frames_44k {
            let v = (2.0 * PI * 300.0 * (i as f64) / 44_100.0).sin() as f32 * 0.4;
            interleaved.push(v);
            interleaved.push(v);
        }

        let in_bytes = ShmPcmHeader::total_mapping_bytes_for_samples(interleaved.len());
        let out_bytes = ShmPcmHeader::total_mapping_bytes_for_samples(32_000);

        let mut parent_in = NamedShm::create(&in_name, in_bytes).unwrap();
        let parent_out = NamedShm::create(&out_name, out_bytes).unwrap();

        let in_hdr = ShmPcmHeader {
            version: SHM_HEADER_VERSION,
            stage: ShmPcmStage::RawInput,
            sample_rate: DEMUCS_SAMPLE_RATE,
            channels: 2,
            layout: ShmPcmLayout::Interleaved,
            num_frames: frames_44k as u64,
            payload_capacity_bytes: 0,
            out_shm_name: Some(out_name.clone()),
        };
        parent_in.write_pcm(&in_hdr, &interleaved).unwrap();

        // Run zero-disk separator writing to parent-owned `out_name` section
        let report = run_separate_shm_with(
            &in_name,
            None,
            &SeparateConfig::default(),
            |inp, out_l, out_r| {
                out_l.copy_from_slice(&inp[..DEMUCS_CHUNK_SAMPLES]);
                out_r.copy_from_slice(&inp[DEMUCS_CHUNK_SAMPLES..2 * DEMUCS_CHUNK_SAMPLES]);
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(report.input_frames_44k, frames_44k);
        assert_eq!(report.chunks_processed, 1);
        assert_eq!(report.output_shm_name, out_name);

        let out_payload = parent_out.read_pcm().unwrap();
        assert_eq!(out_payload.header.stage, ShmPcmStage::SeparatedVocals16kMono);
        assert_eq!(out_payload.header.sample_rate, PASS1_SAMPLE_RATE);
        assert_eq!(out_payload.header.channels, 1);
        assert_eq!(out_payload.samples.len(), report.output_frames_16k);
        assert!(out_payload.samples.len().abs_diff(24_000) <= 512);
    }
}
