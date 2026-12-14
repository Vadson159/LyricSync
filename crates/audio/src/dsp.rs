//! DSP preparation for `Wav2Vec2` / `mms-300m-1130-forced-aligner-ONNX`.
//!
//! Pipeline stages:
//! 1. **Phase-safe stereo-to-mono** ([`phase_safe_stereo_to_mono`]): Measures `L/R` correlation in
//!    the `150–4000 Hz` vocal band using cascaded 2nd-order Butterworth biquads. If correlation is
//!    low or negative (anti-phase stereo wideners), selects the stronger single channel instead of
//!    `(L + R) / 2` to prevent vocal cancellation.
//! 2. **Noise-gated RMS leveling** ([`noise_gated_rms_level`]): Gently lifts quiet verses toward a
//!    comfortable alignment target RMS while leaving silent and vinyl-noise passages below
//!    `-45 dBFS` completely unboosted (`gain = 1.0`).
//! 3. **Global `Wav2Vec2FeatureExtractor` normalization** ([`normalize_wav2vec2`]): Computes whole-
//!    track mean and standard deviation (clamped `std >= 0.01`) and normalizes
//!    `(x - mean) / sqrt(var + 1e-7)`.
//! 4. **Zero-drift windowing & logit stitching** ([`slice_windows`], [`stitch_logits`]): Pads start
//!    and end with 3.2 seconds (`51,200` samples = 160 frames > 128-frame `pos_conv_embed` kernel)
//!    plus 320-sample tail alignment, and slices overlapping windows of 24.0s core + 3.2s left +
//!    3.2s right context using the exact 7-layer Wav2Vec2 CNN formula `N * 320 + 80` samples
//!    (`1520` frames = `486,480` samples, center `1200` frames = `[160..1360]`), guaranteeing
//!    **0 ms cumulative drift** across any song length.

use std::f64::consts::{FRAC_1_SQRT_2, PI};
use std::ops::Range;

use thiserror::Error;

use crate::decode::{DecodedPcm, PASS1_SAMPLE_RATE};

/// Lower cutoff frequency of the vocal correlation band (Hz).
pub const VOCAL_BAND_LOW_HZ: f64 = 150.0;

/// Upper cutoff frequency of the vocal correlation band (Hz).
pub const VOCAL_BAND_HIGH_HZ: f64 = 4_000.0;

/// Below this vocal-band `L/R` Pearson correlation, `(L + R) / 2` risks vocal cancellation and we
/// fall back to the stronger single channel.
pub const DEFAULT_PHASE_CORRELATION_THRESHOLD: f32 = 0.15;

/// Noise gate threshold in dBFS below which RMS leveling applies strictly unity gain (`1.0`).
pub const NOISE_GATE_DBFS: f32 = -45.0;

/// Width in dB of the soft gate transition strictly above [`NOISE_GATE_DBFS`] (`-45` to `-42 dBFS`).
pub const NOISE_GATE_KNEE_DB: f32 = 3.0;

/// Target RMS level in dBFS for gentle verse leveling.
pub const DEFAULT_TARGET_RMS_DBFS: f32 = -18.0;

/// Maximum upward boost (dB) allowed during RMS leveling.
pub const DEFAULT_MAX_BOOST_DB: f32 = 12.0;

/// Maximum downward cut (dB) allowed during RMS leveling.
pub const DEFAULT_MAX_CUT_DB: f32 = 6.0;

/// Gentle leveling ratio (`0.65` = move 65% of the gap toward target RMS).
pub const DEFAULT_LEVEL_STRENGTH: f32 = 0.65;

/// Minimum clamped standard deviation for global `Wav2Vec2FeatureExtractor` normalization.
pub const WAV2VEC2_MIN_STD: f64 = 0.01;

/// Numerical epsilon inside `sqrt(var + 1e-7)` for `Wav2Vec2FeatureExtractor` normalization.
pub const WAV2VEC2_NORM_EPS: f64 = 1e-7;

/// Expected sample rate (Hz) for Wav2Vec2 / MMS-300M-1130.
pub const WAV2VEC2_SAMPLE_RATE: usize = 16_000;

/// Exact cumulative CNN stride of Wav2Vec2 (`5 * 2 * 2 * 2 * 2 * 2 * 2 = 320` samples = 20 ms).
pub const WAV2VEC2_CNN_STRIDE: usize = 320;

/// Exact CNN boundary overhead in `samples = N * 320 + 80` for the 7-layer Wav2Vec2 feature encoder.
pub const WAV2VEC2_CNN_OVERHEAD: usize = 80;

/// Frame duration of one Wav2Vec2 CNN output frame in milliseconds (`320 / 16000 * 1000 = 20.0`).
pub const WAV2VEC2_FRAME_MS: f64 = 20.0;

/// Receptive field kernel size of `pos_conv_embed` in Wav2Vec2 (`128` frames).
pub const WAV2VEC2_POS_CONV_KERNEL: usize = 128;

/// Left/right overlap context in frames (`160` frames = `3.2s` > `128`-frame `pos_conv_embed`).
pub const WINDOW_CONTEXT_FRAMES: usize = 160;

/// Left/right overlap context in 16 kHz samples (`160 * 320 = 51,200` samples = `3.2s`).
pub const WINDOW_CONTEXT_SAMPLES: usize = WINDOW_CONTEXT_FRAMES * WAV2VEC2_CNN_STRIDE;

/// Core (kept) duration per full window in frames (`1,200` frames = `24.0s`).
pub const WINDOW_CORE_FRAMES: usize = 1_200;

/// Core (kept) duration per full window in 16 kHz samples (`1,200 * 320 = 384,000` samples).
pub const WINDOW_CORE_SAMPLES: usize = WINDOW_CORE_FRAMES * WAV2VEC2_CNN_STRIDE;

/// Total output frames of a full overlapping window (`160 + 1200 + 160 = 1520` frames).
pub const FULL_WINDOW_FRAMES: usize =
    WINDOW_CONTEXT_FRAMES + WINDOW_CORE_FRAMES + WINDOW_CONTEXT_FRAMES;

/// Exact 16 kHz input samples of a full overlapping window (`1520 * 320 + 80 = 486,480` samples).
pub const FULL_WINDOW_SAMPLES: usize =
    FULL_WINDOW_FRAMES * WAV2VEC2_CNN_STRIDE + WAV2VEC2_CNN_OVERHEAD;

/// Inclusive start frame kept from every window (`160`).
pub const WINDOW_KEEP_START_FRAME: usize = WINDOW_CONTEXT_FRAMES;

/// Exclusive end frame kept from a full window (`1360`; center 1200 frames = `[160..1360]`).
pub const FULL_WINDOW_KEEP_END_FRAME: usize = WINDOW_CONTEXT_FRAMES + WINDOW_CORE_FRAMES;

/// Errors returned by DSP preparation or logit stitching.
#[derive(Debug, Error)]
pub enum DspError {
    #[error("Wav2Vec2 DSP requires 16000 Hz audio, got {actual} Hz")]
    UnexpectedSampleRate { actual: u32 },

    #[error("unsupported channel count {channels} (expected 1 or 2)")]
    UnsupportedChannelCount { channels: u16 },

    #[error("vocab_size must be greater than zero")]
    ZeroVocabSize,

    #[error("window logit count mismatch: expected {expected} windows, got {actual}")]
    WindowCountMismatch { expected: usize, actual: usize },

    #[error(
        "window {window_index} logit length {actual_len} is not divisible by vocab_size {vocab_size}"
    )]
    UnalignedLogitLength {
        window_index: usize,
        actual_len: usize,
        vocab_size: usize,
    },

    #[error(
        "window {window_index} frame count mismatch: expected {expected_frames} frames (need >= {required_end}), got {actual_frames}"
    )]
    WindowFrameCountMismatch {
        window_index: usize,
        expected_frames: usize,
        required_end: usize,
        actual_frames: usize,
    },
}

// ---------------------------------------------------------------------------
// 1. Phase-Safe Stereo-to-Mono (`150–4000 Hz` Vocal Band Correlation)
// ---------------------------------------------------------------------------

/// Strategy chosen by [`phase_safe_stereo_to_mono`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonoMixStrategy {
    /// Input was already mono.
    PassthroughMono,
    /// `L/R` vocal-band correlation was healthy; mixed via `(L + R) * 0.5`.
    MidSum,
    /// Low/negative `L/R` vocal-band correlation; selected Left channel (stronger vocal energy).
    LeftOnly,
    /// Low/negative `L/R` vocal-band correlation; selected Right channel (stronger vocal energy).
    RightOnly,
}

/// Vocal-band `L/R` correlation and energy measurements.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VocalBandAnalysis {
    /// Pearson correlation in `[-1.0, 1.0]` over the `150–4000 Hz` band.
    pub correlation: f32,
    /// Sum of squared vocal-band samples in the left channel.
    pub left_energy: f64,
    /// Sum of squared vocal-band samples in the right channel.
    pub right_energy: f64,
}

/// Output of [`phase_safe_stereo_to_mono`] / [`phase_safe_interleaved_to_mono`].
#[derive(Debug, Clone)]
pub struct MonoMixReport {
    /// Resulting mono PCM waveform.
    pub samples: Vec<f32>,
    /// Selected downmix strategy.
    pub strategy: MonoMixStrategy,
    /// Measured vocal-band `L/R` correlation (`1.0` for passthrough mono).
    pub vocal_band_correlation: f32,
}

/// Second-order Direct Form II Transposed biquad filter (in `f64` for numerical stability).
#[derive(Debug, Clone, Copy)]
struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl Biquad {
    fn highpass_butterworth(sample_rate: f64, cutoff_hz: f64) -> Self {
        let fc = cutoff_hz.clamp(1.0, sample_rate * 0.45);
        let w0 = 2.0 * PI * fc / sample_rate;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * FRAC_1_SQRT_2);

        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 + cos_w0) * 0.5) / a0,
            b1: (-(1.0 + cos_w0)) / a0,
            b2: ((1.0 + cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    fn lowpass_butterworth(sample_rate: f64, cutoff_hz: f64) -> Self {
        let fc = cutoff_hz.clamp(1.0, sample_rate * 0.45);
        let w0 = 2.0 * PI * fc / sample_rate;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * FRAC_1_SQRT_2);

        let a0 = 1.0 + alpha;
        Self {
            b0: ((1.0 - cos_w0) * 0.5) / a0,
            b1: (1.0 - cos_w0) / a0,
            b2: ((1.0 - cos_w0) * 0.5) / a0,
            a1: (-2.0 * cos_w0) / a0,
            a2: (1.0 - alpha) / a0,
            z1: 0.0,
            z2: 0.0,
        }
    }

    #[inline]
    fn process(&mut self, x: f64) -> f64 {
        let y = self.b0 * x + self.z1;
        self.z1 = self.b1 * x - self.a1 * y + self.z2;
        self.z2 = self.b2 * x - self.a2 * y;
        y
    }
}

/// Computes `L/R` correlation and energy strictly within the `150–4000 Hz` vocal band.
#[must_use]
pub fn analyze_vocal_band(left: &[f32], right: &[f32], sample_rate: u32) -> VocalBandAnalysis {
    let n = left.len().min(right.len());
    if n == 0 || sample_rate == 0 {
        return VocalBandAnalysis {
            correlation: 1.0,
            left_energy: 0.0,
            right_energy: 0.0,
        };
    }

    let sr = f64::from(sample_rate);
    let mut hp_l = Biquad::highpass_butterworth(sr, VOCAL_BAND_LOW_HZ);
    let mut lp_l = Biquad::lowpass_butterworth(sr, VOCAL_BAND_HIGH_HZ);
    let mut hp_r = Biquad::highpass_butterworth(sr, VOCAL_BAND_LOW_HZ);
    let mut lp_r = Biquad::lowpass_butterworth(sr, VOCAL_BAND_HIGH_HZ);

    let mut e_l = 0.0f64;
    let mut e_r = 0.0f64;
    let mut cross = 0.0f64;

    for i in 0..n {
        let fl = lp_l.process(hp_l.process(f64::from(left[i])));
        let fr = lp_r.process(hp_r.process(f64::from(right[i])));
        e_l += fl * fl;
        e_r += fr * fr;
        cross += fl * fr;
    }

    let denom = (e_l * e_r).sqrt();
    let correlation = if e_l < 1e-12 && e_r < 1e-12 {
        // Pure silence in vocal band: safe to sum normally.
        1.0
    } else if denom < 1e-12 {
        // One channel is dead while the other carries signal: treat as uncorrelated so we pick
        // the active channel instead of attenuating by 6 dB.
        0.0
    } else {
        (cross / denom).clamp(-1.0, 1.0) as f32
    };

    VocalBandAnalysis {
        correlation,
        left_energy: e_l,
        right_energy: e_r,
    }
}

/// Converts stereo `(left, right)` PCM to mono safely without vocal cancellation.
///
/// If vocal-band (`150–4000 Hz`) correlation is below [`DEFAULT_PHASE_CORRELATION_THRESHOLD`],
/// selects the stronger single channel instead of `(L + R) / 2`.
#[must_use]
pub fn phase_safe_stereo_to_mono(
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
) -> MonoMixReport {
    phase_safe_stereo_to_mono_with_threshold(
        left,
        right,
        sample_rate,
        DEFAULT_PHASE_CORRELATION_THRESHOLD,
    )
}

/// Configurable-threshold version of [`phase_safe_stereo_to_mono`].
#[must_use]
pub fn phase_safe_stereo_to_mono_with_threshold(
    left: &[f32],
    right: &[f32],
    sample_rate: u32,
    correlation_threshold: f32,
) -> MonoMixReport {
    let n = left.len().min(right.len());
    let analysis = analyze_vocal_band(&left[..n], &right[..n], sample_rate);

    if analysis.correlation < correlation_threshold {
        if analysis.left_energy >= analysis.right_energy {
            MonoMixReport {
                samples: left[..n].to_vec(),
                strategy: MonoMixStrategy::LeftOnly,
                vocal_band_correlation: analysis.correlation,
            }
        } else {
            MonoMixReport {
                samples: right[..n].to_vec(),
                strategy: MonoMixStrategy::RightOnly,
                vocal_band_correlation: analysis.correlation,
            }
        }
    } else {
        let mut mono = Vec::with_capacity(n);
        for i in 0..n {
            mono.push(0.5 * (left[i] + right[i]));
        }
        MonoMixReport {
            samples: mono,
            strategy: MonoMixStrategy::MidSum,
            vocal_band_correlation: analysis.correlation,
        }
    }
}

/// Converts interleaved mono or stereo PCM to phase-safe mono.
pub fn phase_safe_interleaved_to_mono(
    interleaved: &[f32],
    channels: u16,
    sample_rate: u32,
) -> Result<MonoMixReport, DspError> {
    match channels {
        1 => Ok(MonoMixReport {
            samples: interleaved.to_vec(),
            strategy: MonoMixStrategy::PassthroughMono,
            vocal_band_correlation: 1.0,
        }),
        2 => {
            let frames = interleaved.len() / 2;
            let mut left = Vec::with_capacity(frames);
            let mut right = Vec::with_capacity(frames);
            for pair in interleaved.chunks_exact(2) {
                left.push(pair[0]);
                right.push(pair[1]);
            }
            Ok(phase_safe_stereo_to_mono(&left, &right, sample_rate))
        }
        other => Err(DspError::UnsupportedChannelCount { channels: other }),
    }
}

// ---------------------------------------------------------------------------
// 2. Noise-Gated RMS Leveling (`-45 dBFS`)
// ---------------------------------------------------------------------------

/// Configuration for [`noise_gated_rms_level_with_config`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RmsLevelConfig {
    /// Noise gate threshold in dBFS. Passages at or below this level receive strictly unity gain
    /// (`1.0`), preserving silent and vinyl-noise intros untouched.
    pub noise_gate_dbfs: f32,
    /// Soft gate transition width above `noise_gate_dbfs` in dB.
    pub gate_knee_db: f32,
    /// Target RMS level in dBFS for active audio.
    pub target_rms_dbfs: f32,
    /// Maximum upward gain boost in dB.
    pub max_boost_db: f32,
    /// Maximum downward attenuation in dB.
    pub max_cut_db: f32,
    /// Fractional leveling strength in `[0.0, 1.0]`.
    pub strength: f32,
    /// Analysis window duration in milliseconds.
    pub window_ms: f32,
    /// Gain update hop duration in milliseconds.
    pub hop_ms: f32,
    /// Peak safety ceiling (`0.98`) to prevent clipping.
    pub peak_ceiling: f32,
}

impl Default for RmsLevelConfig {
    fn default() -> Self {
        Self {
            noise_gate_dbfs: NOISE_GATE_DBFS,
            gate_knee_db: NOISE_GATE_KNEE_DB,
            target_rms_dbfs: DEFAULT_TARGET_RMS_DBFS,
            max_boost_db: DEFAULT_MAX_BOOST_DB,
            max_cut_db: DEFAULT_MAX_CUT_DB,
            strength: DEFAULT_LEVEL_STRENGTH,
            window_ms: 400.0,
            hop_ms: 50.0,
            peak_ceiling: 0.98,
        }
    }
}

/// Computes linear RMS of a slice in `f64` precision.
#[must_use]
pub fn compute_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let v = f64::from(s);
            v * v
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Converts a linear RMS amplitude to dBFS (returns `-160.0` for exact zero).
#[must_use]
pub fn rms_to_dbfs(rms: f32) -> f32 {
    if rms <= 1e-8 {
        -160.0
    } else {
        20.0 * rms.log10()
    }
}

/// Gently levels quiet verses while keeping silent / vinyl-noise intros below `-45 dBFS`
/// completely unboosted (`gain = 1.0`).
#[must_use]
pub fn noise_gated_rms_level(samples: &[f32], sample_rate: u32) -> Vec<f32> {
    noise_gated_rms_level_with_config(samples, sample_rate, RmsLevelConfig::default())
}

/// Configurable version of [`noise_gated_rms_level`].
#[must_use]
pub fn noise_gated_rms_level_with_config(
    samples: &[f32],
    sample_rate: u32,
    cfg: RmsLevelConfig,
) -> Vec<f32> {
    if samples.is_empty() || sample_rate == 0 {
        return samples.to_vec();
    }

    let n = samples.len();
    let hop_samples = ((f64::from(sample_rate) * f64::from(cfg.hop_ms) / 1000.0).round() as usize).max(1);
    let win_samples = ((f64::from(sample_rate) * f64::from(cfg.window_ms) / 1000.0).round() as usize)
        .max(hop_samples);
    let half_win = win_samples / 2;

    // Prefix sum of squared samples in `f64` for O(1) RMS lookup over any window.
    let mut prefix_sq = Vec::with_capacity(n + 1);
    prefix_sq.push(0.0f64);
    let mut acc = 0.0f64;
    for &s in samples {
        let v = f64::from(s);
        acc += v * v;
        prefix_sq.push(acc);
    }

    let range_rms = |start: usize, end: usize| -> f32 {
        let len = end.saturating_sub(start);
        if len == 0 {
            return 0.0;
        }
        let sq = (prefix_sq[end] - prefix_sq[start]).max(0.0);
        (sq / len as f64).sqrt() as f32
    };

    let num_hops = n.div_ceil(hop_samples);
    let mut hop_gains = Vec::with_capacity(num_hops);
    let mut smoothed_db = 0.0f32;

    // Smoothing coefficients per hop: gentle boost attack (~120 ms), faster drop back to 0 dB
    // (~50 ms) so silence transitions and loud chorus entries never pump or clip.
    let alpha_up = 0.35f32;
    let alpha_down = 0.65f32;

    for h in 0..num_hops {
        let h_start = h * hop_samples;
        let h_end = (h_start + hop_samples).min(n);
        let center = (h_start + h_end) / 2;
        let w_start = center.saturating_sub(half_win);
        let w_end = (center + half_win).min(n);

        let hop_rms = range_rms(h_start, h_end);
        let hop_dbfs = rms_to_dbfs(hop_rms);

        let desired_db = if hop_dbfs <= cfg.noise_gate_dbfs {
            // Strictly below `-45 dBFS`: zero boost (unity gain).
            0.0
        } else {
            let win_rms = range_rms(w_start, w_end);
            let win_dbfs = rms_to_dbfs(win_rms);
            let knee = cfg.gate_knee_db.max(0.1);
            let gate = ((hop_dbfs - cfg.noise_gate_dbfs) / knee).clamp(0.0, 1.0);
            let raw_db = ((cfg.target_rms_dbfs - win_dbfs) * cfg.strength)
                .clamp(-cfg.max_cut_db, cfg.max_boost_db);
            gate * raw_db
        };

        if desired_db > smoothed_db {
            smoothed_db += alpha_up * (desired_db - smoothed_db);
        } else {
            smoothed_db += alpha_down * (desired_db - smoothed_db);
        }

        // Snap microscopic residual gain drift to exact 0 dB while gated.
        if hop_dbfs <= cfg.noise_gate_dbfs && smoothed_db.abs() < 1e-4 {
            smoothed_db = 0.0;
        }

        let mut gain = if smoothed_db == 0.0 {
            1.0
        } else {
            10.0f32.powf(smoothed_db / 20.0)
        };

        // Peak-safe ceiling clamp on this hop.
        let hop_peak = samples[h_start..h_end]
            .iter()
            .fold(0.0f32, |m, &x| m.max(x.abs()));
        if hop_peak > 1e-6 && gain * hop_peak > cfg.peak_ceiling {
            gain = (cfg.peak_ceiling / hop_peak).max(0.0);
            smoothed_db = 20.0 * gain.max(1e-6).log10();
        }

        hop_gains.push(gain);
    }

    // Apply per-hop gain with linear interpolation across samples for click-free output.
    let mut out = Vec::with_capacity(n);
    let mut prev_gain = hop_gains[0];
    for (h, &target_gain) in hop_gains.iter().enumerate() {
        let h_start = h * hop_samples;
        let h_end = (h_start + hop_samples).min(n);
        let len = h_end - h_start;
        if (target_gain - prev_gain).abs() < 1e-6 {
            for &s in &samples[h_start..h_end] {
                out.push(s * target_gain);
            }
        } else {
            let inv_len = 1.0 / len as f32;
            for (i, &s) in samples[h_start..h_end].iter().enumerate() {
                let t = (i + 1) as f32 * inv_len;
                let g = prev_gain + (target_gain - prev_gain) * t;
                out.push(s * g);
            }
        }
        prev_gain = target_gain;
    }

    out
}

// ---------------------------------------------------------------------------
// 3. Global `Wav2Vec2FeatureExtractor` Normalization
// ---------------------------------------------------------------------------

/// Whole-track statistics computed during [`normalize_wav2vec2`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizationStats {
    /// Track-wide sample mean.
    pub mean: f64,
    /// Raw unclamped track standard deviation.
    pub raw_std: f64,
    /// Clamped standard deviation (`>= 0.01`).
    pub clamped_std: f64,
    /// Effective divisor `sqrt(clamped_std^2 + 1e-7)`.
    pub divisor: f64,
}

/// Output of [`normalize_wav2vec2`].
#[derive(Debug, Clone)]
pub struct NormalizedAudio {
    pub samples: Vec<f32>,
    pub stats: NormalizationStats,
}

/// Applies global `Wav2Vec2FeatureExtractor` normalization across the whole track:
///
/// - Computes whole-track `mean` and `raw_std` in `f64`.
/// - Clamps `std = raw_std.max(0.01)` so silent or ultra-quiet tracks never blow up noise.
/// - Normalizes each sample as `(x - mean) / sqrt(var + 1e-7)` where `var = std * std`.
#[must_use]
pub fn normalize_wav2vec2(samples: &[f32]) -> NormalizedAudio {
    if samples.is_empty() {
        let divisor = (WAV2VEC2_MIN_STD * WAV2VEC2_MIN_STD + WAV2VEC2_NORM_EPS).sqrt();
        return NormalizedAudio {
            samples: Vec::new(),
            stats: NormalizationStats {
                mean: 0.0,
                raw_std: 0.0,
                clamped_std: WAV2VEC2_MIN_STD,
                divisor,
            },
        };
    }

    let n = samples.len() as f64;
    let mean: f64 = samples.iter().map(|&x| f64::from(x)).sum::<f64>() / n;
    let raw_var: f64 = samples
        .iter()
        .map(|&x| {
            let d = f64::from(x) - mean;
            d * d
        })
        .sum::<f64>()
        / n;
    let raw_std = raw_var.sqrt();
    let clamped_std = raw_std.max(WAV2VEC2_MIN_STD);
    let var = clamped_std * clamped_std;
    let divisor = (var + WAV2VEC2_NORM_EPS).sqrt();
    let inv_divisor = 1.0 / divisor;

    let normalized = samples
        .iter()
        .map(|&x| ((f64::from(x) - mean) * inv_divisor) as f32)
        .collect();

    NormalizedAudio {
        samples: normalized,
        stats: NormalizationStats {
            mean,
            raw_std,
            clamped_std,
            divisor,
        },
    }
}

// ---------------------------------------------------------------------------
// 4. Zero-Drift Windowing (`slice_windows`) & Logit Stitching (`stitch_logits`)
// ---------------------------------------------------------------------------

/// Exact number of 16 kHz input samples required by the 7-layer Wav2Vec2 CNN feature encoder to
/// emit `num_frames` output frames: `num_frames * 320 + 80`.
#[must_use]
pub const fn wav2vec2_samples_for_frames(num_frames: usize) -> usize {
    if num_frames == 0 {
        0
    } else {
        num_frames * WAV2VEC2_CNN_STRIDE + WAV2VEC2_CNN_OVERHEAD
    }
}

/// Computes the exact number of CNN output frames emitted by Wav2Vec2 / MMS-300M-1130 for
/// `num_samples` input samples through its 7 unpadded 1D conv layers:
/// `(K=10,S=5), (3,2), (3,2), (3,2), (3,2), (2,2), (2,2)`.
#[must_use]
pub const fn wav2vec2_output_frames(num_samples: usize) -> usize {
    const LAYERS: [(usize, usize); 7] = [
        (10, 5),
        (3, 2),
        (3, 2),
        (3, 2),
        (3, 2),
        (2, 2),
        (2, 2),
    ];
    let mut len = num_samples;
    let mut i = 0;
    while i < LAYERS.len() {
        let (k, s) = LAYERS[i];
        if len < k {
            return 0;
        }
        len = (len - k) / s + 1;
        i += 1;
    }
    len
}

/// A single overlapping Wav2Vec2 inference window sliced by [`slice_windows`].
#[derive(Debug, Clone)]
pub struct AudioWindow {
    /// Zero-based window index.
    pub index: usize,
    /// Normalized 16 kHz mono samples (`samples.len() == expected_frames * 320 + 80`).
    /// Full windows have exactly `486,480` samples (`1520` frames).
    pub samples: Vec<f32>,
    /// Exact number of CNN output frames Wav2Vec2 will emit for `samples` (`1520` for full windows).
    pub expected_frames: usize,
    /// Inclusive first frame index within this window's logits to keep (`160`).
    pub keep_start_frame: usize,
    /// Exclusive end frame index within this window's logits to keep (`1360` for full windows).
    pub keep_end_frame: usize,
    /// Global frame index in the original track corresponding to `keep_start_frame` (`index * 1200`).
    pub global_start_frame: usize,
    /// Starting sample index of this window inside the left-padded buffer (`global_start_frame * 320`).
    pub padded_sample_start: usize,
}

impl AudioWindow {
    /// Number of kept center (core) frames contributed by this window (`1200` for full windows).
    #[must_use]
    pub const fn core_frames(&self) -> usize {
        self.keep_end_frame - self.keep_start_frame
    }

    /// Frame range `[keep_start_frame..keep_end_frame)` to extract during stitching.
    #[must_use]
    pub const fn keep_range(&self) -> Range<usize> {
        self.keep_start_frame..self.keep_end_frame
    }

    /// Exact start timestamp of this window's kept core region in milliseconds (`global_start_frame * 20.0`).
    #[must_use]
    pub fn global_start_ms(&self) -> f64 {
        self.global_start_frame as f64 * WAV2VEC2_FRAME_MS
    }
}

/// Complete zero-drift windowing plan produced by [`slice_windows`].
#[derive(Debug, Clone)]
pub struct WindowedTrack {
    /// Exact original audio length in 16 kHz samples before any padding.
    pub original_samples: usize,
    /// Exact original audio frame count (`ceil(original_samples / 320)`).
    pub original_frames: usize,
    /// Tail silence samples appended to align `original_samples` to a 320-sample stride.
    pub tail_align_samples: usize,
    /// Leading silence padding (`51,200` samples = `3.2s` = `160` frames).
    pub left_pad_samples: usize,
    /// Trailing silence padding (`51,200` context + `80` CNN receptive-field overhead).
    pub right_pad_samples: usize,
    /// Ordered overlapping windows covering `0..original_frames` with 0 ms cumulative drift.
    pub windows: Vec<AudioWindow>,
}

/// Stitched track-wide frame logits produced by [`stitch_logits`].
#[derive(Debug, Clone, PartialEq)]
pub struct StitchedLogits {
    /// Exact original frame count (`== WindowedTrack::original_frames`).
    pub num_frames: usize,
    /// Vocabulary dimension per frame.
    pub vocab_size: usize,
    /// Flattened `[num_frames, vocab_size]` row-major logit buffer.
    pub data: Vec<f32>,
}

impl StitchedLogits {
    /// Returns the `vocab_size` logits for frame `frame_idx`.
    #[must_use]
    pub fn frame(&self, frame_idx: usize) -> Option<&[f32]> {
        if frame_idx >= self.num_frames {
            return None;
        }
        let start = frame_idx * self.vocab_size;
        Some(&self.data[start..start + self.vocab_size])
    }

    /// Exact timestamp in milliseconds for `frame_idx` (`frame_idx * 20.0`).
    #[must_use]
    pub fn frame_timestamp_ms(frame_idx: usize) -> f64 {
        frame_idx as f64 * WAV2VEC2_FRAME_MS
    }
}

/// Pads normalized 16 kHz mono audio and slices zero-drift overlapping Wav2Vec2 windows.
///
/// Layout of the padded track:
/// ```text
/// [ 3.2s left silence (51,200) | original audio | tail align (0..319) | 3.2s right silence (51,200) | CNN overhead (80) ]
/// ```
///
/// Every window `w` advances by exactly `1200` frames (`384,000` samples = `24.0s`) and has exact
/// sample length `expected_frames * 320 + 80`:
/// - Full windows: `1520` frames (`486,480` samples), keeping center `1200` frames `[160..1360)`.
/// - Final window: `160 + remaining + 160` frames (`(320 + remaining) * 320 + 80` samples),
///   keeping `[160..160 + remaining)`.
#[must_use]
pub fn slice_windows(normalized_mono_16k: &[f32]) -> WindowedTrack {
    let original_samples = normalized_mono_16k.len();
    if original_samples == 0 {
        return WindowedTrack {
            original_samples: 0,
            original_frames: 0,
            tail_align_samples: 0,
            left_pad_samples: WINDOW_CONTEXT_SAMPLES,
            right_pad_samples: WINDOW_CONTEXT_SAMPLES + WAV2VEC2_CNN_OVERHEAD,
            windows: Vec::new(),
        };
    }

    let tail_align_samples =
        (WAV2VEC2_CNN_STRIDE - (original_samples % WAV2VEC2_CNN_STRIDE)) % WAV2VEC2_CNN_STRIDE;
    let aligned_samples = original_samples + tail_align_samples;
    let original_frames = aligned_samples / WAV2VEC2_CNN_STRIDE;
    debug_assert_eq!(original_frames, original_samples.div_ceil(WAV2VEC2_CNN_STRIDE));

    let left_pad_samples = WINDOW_CONTEXT_SAMPLES;
    let right_pad_samples = WINDOW_CONTEXT_SAMPLES + WAV2VEC2_CNN_OVERHEAD;
    let total_padded = left_pad_samples + aligned_samples + right_pad_samples;

    let mut padded = vec![0.0f32; total_padded];
    padded[left_pad_samples..left_pad_samples + original_samples]
        .copy_from_slice(normalized_mono_16k);

    let num_windows = original_frames.div_ceil(WINDOW_CORE_FRAMES);
    let mut windows = Vec::with_capacity(num_windows);

    for index in 0..num_windows {
        let global_start_frame = index * WINDOW_CORE_FRAMES;
        let core_frames = (original_frames - global_start_frame).min(WINDOW_CORE_FRAMES);
        let expected_frames = WINDOW_CONTEXT_FRAMES + core_frames + WINDOW_CONTEXT_FRAMES;
        let sample_len = wav2vec2_samples_for_frames(expected_frames);
        let padded_sample_start = global_start_frame * WAV2VEC2_CNN_STRIDE;

        debug_assert_eq!(wav2vec2_output_frames(sample_len), expected_frames);
        debug_assert!(padded_sample_start + sample_len <= padded.len());

        windows.push(AudioWindow {
            index,
            samples: padded[padded_sample_start..padded_sample_start + sample_len].to_vec(),
            expected_frames,
            keep_start_frame: WINDOW_KEEP_START_FRAME,
            keep_end_frame: WINDOW_KEEP_START_FRAME + core_frames,
            global_start_frame,
            padded_sample_start,
        });
    }

    WindowedTrack {
        original_samples,
        original_frames,
        tail_align_samples,
        left_pad_samples,
        right_pad_samples,
        windows,
    }
}

/// Stitches per-window Wav2Vec2 logit buffers back into a single contiguous `[original_frames, vocab_size]`
/// matrix, discarding all left/right context overlap and trimming any padding back to the exact
/// original audio frame count.
pub fn stitch_logits<S: AsRef<[f32]>>(
    plan: &WindowedTrack,
    window_logits: &[S],
    vocab_size: usize,
) -> Result<StitchedLogits, DspError> {
    if vocab_size == 0 {
        return Err(DspError::ZeroVocabSize);
    }
    if window_logits.len() != plan.windows.len() {
        return Err(DspError::WindowCountMismatch {
            expected: plan.windows.len(),
            actual: window_logits.len(),
        });
    }

    let mut data = Vec::with_capacity(plan.original_frames * vocab_size);

    for (window, logits_ref) in plan.windows.iter().zip(window_logits.iter()) {
        let logits = logits_ref.as_ref();
        if logits.len() % vocab_size != 0 {
            return Err(DspError::UnalignedLogitLength {
                window_index: window.index,
                actual_len: logits.len(),
                vocab_size,
            });
        }
        let actual_frames = logits.len() / vocab_size;
        if actual_frames < window.keep_end_frame || actual_frames != window.expected_frames {
            return Err(DspError::WindowFrameCountMismatch {
                window_index: window.index,
                expected_frames: window.expected_frames,
                required_end: window.keep_end_frame,
                actual_frames,
            });
        }

        let start = window.keep_start_frame * vocab_size;
        let end = window.keep_end_frame * vocab_size;
        data.extend_from_slice(&logits[start..end]);
    }

    // Trim strictly to the exact original audio frame count.
    data.truncate(plan.original_frames * vocab_size);

    Ok(StitchedLogits {
        num_frames: plan.original_frames,
        vocab_size,
        data,
    })
}

// ---------------------------------------------------------------------------
// End-to-End Convenience Pipeline
// ---------------------------------------------------------------------------

/// Complete DSP output prepared for Pass 1 (`Wav2Vec2` / `mms-300m-1130`) forced alignment.
#[derive(Debug, Clone)]
pub struct PreparedWav2Vec2 {
    /// Phase-safe mono mix diagnostics.
    pub mono_strategy: MonoMixStrategy,
    /// Measured vocal-band `L/R` correlation (`1.0` if input was mono).
    pub vocal_band_correlation: f32,
    /// Whole-track global normalization statistics.
    pub normalization: NormalizationStats,
    /// Zero-drift overlapping windows ready for ONNX inference.
    pub windowed: WindowedTrack,
}

/// Runs the complete Pass 1 DSP pipeline on a 16 kHz [`DecodedPcm`] buffer:
/// 1. Phase-safe stereo-to-mono (`150–4000 Hz` vocal band correlation)
/// 2. Noise-gated RMS leveling (`-45 dBFS`)
/// 3. Global `Wav2Vec2FeatureExtractor` normalization (`std >= 0.01`, `(x - mean) / sqrt(var + 1e-7)`)
/// 4. Zero-drift overlapping window slicing (`3.2s + 24.0s + 3.2s`, `N * 320 + 80` samples)
pub fn prepare_for_wav2vec2(pcm: &DecodedPcm) -> Result<PreparedWav2Vec2, DspError> {
    if pcm.sample_rate != PASS1_SAMPLE_RATE {
        return Err(DspError::UnexpectedSampleRate {
            actual: pcm.sample_rate,
        });
    }

    let mono_report = phase_safe_interleaved_to_mono(&pcm.interleaved, pcm.channels, pcm.sample_rate)?;
    let leveled = noise_gated_rms_level(&mono_report.samples, pcm.sample_rate);
    let normalized = normalize_wav2vec2(&leveled);
    let windowed = slice_windows(&normalized.samples);

    Ok(PreparedWav2Vec2 {
        mono_strategy: mono_report.strategy,
        vocal_band_correlation: mono_report.vocal_band_correlation,
        normalization: normalized.stats,
        windowed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_wav2vec2_n_times_320_plus_80_frame_counts() {
        assert_eq!(WAV2VEC2_CNN_STRIDE, 320);
        assert_eq!(WAV2VEC2_CNN_OVERHEAD, 80);
        assert_eq!(WINDOW_CONTEXT_FRAMES, 160);
        const { assert!(WINDOW_CONTEXT_FRAMES > WAV2VEC2_POS_CONV_KERNEL) };
        assert_eq!(WINDOW_CONTEXT_SAMPLES, 51_200);
        assert_eq!(WINDOW_CORE_FRAMES, 1_200);
        assert_eq!(FULL_WINDOW_FRAMES, 1_520);
        assert_eq!(FULL_WINDOW_SAMPLES, 486_480);
        assert_eq!(WINDOW_KEEP_START_FRAME, 160);
        assert_eq!(FULL_WINDOW_KEEP_END_FRAME, 1_360);

        // Verify the exact 7-layer CNN output length matches `N * 320 + 80` across 1..=2000.
        for n in 1..=2_000usize {
            let exact_samples = wav2vec2_samples_for_frames(n);
            assert_eq!(exact_samples, n * 320 + 80);
            assert_eq!(
                wav2vec2_output_frames(exact_samples),
                n,
                "N={n} frames must require exact N*320+80={exact_samples} samples"
            );
            // One sample fewer must drop down to `n - 1` frames.
            assert_eq!(
                wav2vec2_output_frames(exact_samples - 1),
                n - 1,
                "N*320+79 must emit N-1 frames for N={n}"
            );
        }

        // Verify sliced window dimensions across diverse aligned and unaligned track lengths.
        for &len in &[
            1usize,
            160,
            320,
            321,
            48_100,
            384_000,
            384_001,
            768_000,
            4_800_000,
            4_800_113,
        ] {
            let audio = vec![0.0f32; len];
            let plan = slice_windows(&audio);
            assert_eq!(plan.original_samples, len);
            assert_eq!(plan.original_frames, len.div_ceil(320));
            assert_eq!(plan.left_pad_samples, 51_200);

            let mut total_core = 0usize;
            for (idx, win) in plan.windows.iter().enumerate() {
                assert_eq!(win.index, idx);
                assert_eq!(
                    win.samples.len(),
                    win.expected_frames * 320 + 80,
                    "window {idx} must obey N*320+80"
                );
                assert_eq!(wav2vec2_output_frames(win.samples.len()), win.expected_frames);
                assert!(
                    win.expected_frames > WAV2VEC2_POS_CONV_KERNEL,
                    "every window must exceed 128-frame pos_conv_embed kernel"
                );
                assert_eq!(win.keep_start_frame, 160);
                if idx + 1 < plan.windows.len() {
                    assert_eq!(win.expected_frames, 1_520);
                    assert_eq!(win.samples.len(), 486_480);
                    assert_eq!(win.keep_range(), 160..1_360);
                }
                total_core += win.core_frames();
            }
            assert_eq!(total_core, plan.original_frames);
        }
    }

    #[test]
    fn zero_drift_across_five_minute_synthetic_audio() {
        // 5 minutes = 300.000 seconds at 16 kHz = 4,800,000 samples = 15,000 exact 20 ms frames.
        let five_min_samples = 5 * 60 * WAV2VEC2_SAMPLE_RATE;
        assert_eq!(five_min_samples, 4_800_000);

        // Encode exact frame index (+1.0 offset so frame 0 is distinguishable from 0.0 padding)
        // at the exact start sample `f * 320` of every frame in the 5-minute track.
        let mut synthetic = vec![0.0f32; five_min_samples];
        for f in 0..(five_min_samples / WAV2VEC2_CNN_STRIDE) {
            synthetic[f * WAV2VEC2_CNN_STRIDE] = (f + 1) as f32;
        }

        let plan = slice_windows(&synthetic);
        assert_eq!(plan.original_frames, 15_000);
        assert_eq!(plan.tail_align_samples, 0);
        // 15,000 / 1,200 = 12.5 -> 12 full windows + 1 half window = 13 windows.
        assert_eq!(plan.windows.len(), 13);

        // Simulate the 7-layer Wav2Vec2 CNN over each window: frame `t` observes receptive field
        // starting at `win.samples[t * 320]`. Emit 2-dim logits `[tag, global_ms_from_window]`.
        let vocab_size = 2usize;
        let window_logits: Vec<Vec<f32>> = plan
            .windows
            .iter()
            .map(|win| {
                let n_frames = wav2vec2_output_frames(win.samples.len());
                assert_eq!(n_frames, win.expected_frames);
                let mut logits = Vec::with_capacity(n_frames * vocab_size);
                for t in 0..n_frames {
                    let observed_tag = win.samples[t * WAV2VEC2_CNN_STRIDE];
                    let frame_ts_ms = (win.padded_sample_start as f64 / 320.0
                        - WINDOW_CONTEXT_FRAMES as f64
                        + t as f64)
                        * WAV2VEC2_FRAME_MS;
                    logits.push(observed_tag);
                    logits.push(frame_ts_ms as f32);
                }
                logits
            })
            .collect();

        let stitched = stitch_logits(&plan, &window_logits, vocab_size)
            .expect("stitch_logits must succeed for 5-minute track");
        assert_eq!(stitched.num_frames, 15_000);
        assert_eq!(stitched.data.len(), 15_000 * vocab_size);

        // Verify EVERY SINGLE ONE of the 15,000 frames has 0.000 ms drift!
        for f in 0..15_000 {
            let frame = stitched.frame(f).unwrap();
            let expected_tag = (f + 1) as f32;
            let expected_ms = StitchedLogits::frame_timestamp_ms(f) as f32;
            assert_eq!(
                frame[0], expected_tag,
                "frame {f} (window boundary check) shifted: got tag {}, expected {expected_tag}",
                frame[0]
            );
            assert!(
                (frame[1] - expected_ms).abs() < 1e-3,
                "frame {f} drifted in time: got {} ms, expected {expected_ms} ms",
                frame[1]
            );
        }

        // Also test a non-320-aligned 5m + 113 samples track to verify tail padding trimming.
        let unaligned_len = five_min_samples + 113;
        let unaligned = vec![0.25f32; unaligned_len];
        let unaligned_plan = slice_windows(&unaligned);
        assert_eq!(unaligned_plan.original_frames, 15_001);
        assert_eq!(unaligned_plan.tail_align_samples, 320 - 113);
        let dummy_logits: Vec<Vec<f32>> = unaligned_plan
            .windows
            .iter()
            .map(|w| vec![1.0f32; w.expected_frames * 4])
            .collect();
        let stitched_unaligned = stitch_logits(&unaligned_plan, &dummy_logits, 4).unwrap();
        assert_eq!(stitched_unaligned.num_frames, 15_001);
    }

    #[test]
    fn lr_anti_phase_detection_prevents_vocal_cancellation() {
        let sr = 16_000u32;
        let n = 16_000usize; // 1.0s

        // Helper: 1000 Hz vocal-band sine wave.
        let sine = |freq: f64, amp: f32, phase: f64| -> Vec<f32> {
            (0..n)
                .map(|i| {
                    let t = i as f64 / f64::from(sr);
                    (2.0 * PI * freq * t + phase).sin() as f32 * amp
                })
                .collect()
        };

        // 1. In-phase vocal -> MidSum.
        let l_in = sine(1000.0, 0.5, 0.0);
        let r_in = sine(1000.0, 0.5, 0.0);
        let in_phase = phase_safe_stereo_to_mono(&l_in, &r_in, sr);
        assert_eq!(in_phase.strategy, MonoMixStrategy::MidSum);
        assert!(in_phase.vocal_band_correlation > 0.99);
        assert!((compute_rms(&in_phase.samples) - compute_rms(&l_in)).abs() < 1e-3);

        // 2. Anti-phase stereo widener (L = +0.8, R = -0.6) -> selects stronger Left channel!
        let l_anti = sine(800.0, 0.8, 0.0);
        let r_anti: Vec<f32> = sine(800.0, 0.6, 0.0).into_iter().map(|v| -v).collect();
        let anti_l = phase_safe_stereo_to_mono(&l_anti, &r_anti, sr);
        assert_eq!(anti_l.strategy, MonoMixStrategy::LeftOnly);
        assert!(anti_l.vocal_band_correlation < -0.95);
        assert!(
            compute_rms(&anti_l.samples) > 0.5,
            "anti-phase vocal must NOT cancel out"
        );

        // 3. Anti-phase with stronger Right channel -> selects RightOnly!
        let l_weak = sine(800.0, 0.35, 0.0);
        let r_strong: Vec<f32> = sine(800.0, 0.9, 0.0).into_iter().map(|v| -v).collect();
        let anti_r = phase_safe_stereo_to_mono(&l_weak, &r_strong, sr);
        assert_eq!(anti_r.strategy, MonoMixStrategy::RightOnly);
        assert!(anti_r.vocal_band_correlation < -0.95);
        assert!((compute_rms(&anti_r.samples) - compute_rms(&r_strong)).abs() < 1e-4);

        // 4. Band selectivity (150-4000 Hz): anti-phase 40 Hz sub-bass + in-phase 1000 Hz vocal
        // must still detect positive vocal-band correlation and choose MidSum!
        let sub_l = sine(40.0, 0.9, 0.0);
        let sub_r: Vec<f32> = sub_l.iter().map(|v| -v).collect();
        let voc = sine(1000.0, 0.3, 0.0);
        let l_mix: Vec<f32> = sub_l.iter().zip(&voc).map(|(a, b)| a + b).collect();
        let r_mix: Vec<f32> = sub_r.iter().zip(&voc).map(|(a, b)| a + b).collect();
        let band_report = phase_safe_stereo_to_mono(&l_mix, &r_mix, sr);
        assert_eq!(
            band_report.strategy,
            MonoMixStrategy::MidSum,
            "sub-bass anti-phase outside 150-4000 Hz must not fool vocal correlation (corr={})",
            band_report.vocal_band_correlation
        );
        assert!(band_report.vocal_band_correlation > 0.8);
    }

    #[test]
    fn noise_gated_rms_preserves_silent_and_vinyl_noise_intros_while_leveling_quiet_verses() {
        let sr = 16_000u32;
        let sec = sr as usize;

        // Deterministic PRNG for vinyl noise floor at -52 dBFS (well below -45 dBFS gate).
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next_noise = || -> f32 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((seed >> 33) as f32) / (u32::MAX as f32 * 0.5) - 1.0
        };

        // 3.0s vinyl noise intro at ~-52 dBFS (target linear RMS ≈ 0.00251).
        let mut vinyl_intro: Vec<f32> = (0..3 * sec).map(|_| next_noise()).collect();
        let raw_rms = compute_rms(&vinyl_intro);
        let target_intro_rms = 10.0f32.powf(-52.0 / 20.0);
        for s in &mut vinyl_intro {
            *s *= target_intro_rms / raw_rms;
        }
        assert!(rms_to_dbfs(compute_rms(&vinyl_intro)) < -50.0);

        // 2.0s pure silence.
        let silence = vec![0.0f32; 2 * sec];

        // 4.0s quiet verse at -34 dBFS (sine wave, well above -45 dBFS gate).
        let verse_amp = 10.0f32.powf(-34.0 / 20.0) * std::f32::consts::SQRT_2;
        let quiet_verse: Vec<f32> = (0..4 * sec)
            .map(|i| (2.0 * PI * 440.0 * i as f64 / f64::from(sr)).sin() as f32 * verse_amp)
            .collect();

        // 4.0s loud chorus at -10 dBFS.
        let chorus_amp = 10.0f32.powf(-10.0 / 20.0) * std::f32::consts::SQRT_2;
        let loud_chorus: Vec<f32> = (0..4 * sec)
            .map(|i| (2.0 * PI * 440.0 * i as f64 / f64::from(sr)).sin() as f32 * chorus_amp)
            .collect();

        let mut track = Vec::with_capacity(13 * sec);
        track.extend_from_slice(&vinyl_intro);
        track.extend_from_slice(&silence);
        track.extend_from_slice(&quiet_verse);
        track.extend_from_slice(&loud_chorus);

        let leveled = noise_gated_rms_level(&track, sr);
        assert_eq!(leveled.len(), track.len());

        // 1. Vinyl-noise intro below -45 dBFS must be completely preserved (zero boost!).
        let intro_in_rms = compute_rms(&track[0..3 * sec]);
        let intro_out_rms = compute_rms(&leveled[0..3 * sec]);
        let intro_diff_db = (rms_to_dbfs(intro_out_rms) - rms_to_dbfs(intro_in_rms)).abs();
        assert!(
            intro_diff_db < 0.05,
            "vinyl-noise intro below -45 dBFS must not be boosted (diff={intro_diff_db:.4} dB)"
        );

        // 2. Pure silence stays exact zero.
        assert!(
            leveled[3 * sec..5 * sec].iter().all(|&x| x == 0.0),
            "pure silence must remain exact 0.0"
        );

        // 3. Quiet verse (-34 dBFS) is gently boosted (measure steady middle 2s of verse).
        let verse_in_dbfs = rms_to_dbfs(compute_rms(&track[6 * sec..8 * sec]));
        let verse_out_dbfs = rms_to_dbfs(compute_rms(&leveled[6 * sec..8 * sec]));
        let boost_db = verse_out_dbfs - verse_in_dbfs;
        assert!(
            boost_db > 6.0 && boost_db <= DEFAULT_MAX_BOOST_DB + 0.5,
            "quiet verse should be gently lifted toward target RMS (boost={boost_db:.2} dB)"
        );

        // 4. Peak safety ceiling respected across entire track.
        let peak = leveled.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(peak <= 0.985, "output peak {peak} exceeded ceiling");
    }

    #[test]
    fn global_wav2vec2_normalization_clamps_std_and_matches_exact_formula() {
        // Normal signal: verify zero mean, unit variance, and exact `(x - mean) / sqrt(var + 1e-7)`.
        let signal: Vec<f32> = (0..16_000)
            .map(|i| 0.25 + 0.4 * (2.0 * PI * 300.0 * i as f64 / 16_000.0).sin() as f32)
            .collect();
        let norm = normalize_wav2vec2(&signal);
        assert!((norm.stats.mean - 0.25).abs() < 1e-3);
        assert!(norm.stats.raw_std > 0.2);
        assert!((norm.stats.clamped_std - norm.stats.raw_std).abs() < 1e-12);

        let out_mean: f64 =
            norm.samples.iter().map(|&x| f64::from(x)).sum::<f64>() / norm.samples.len() as f64;
        let out_std = (norm
            .samples
            .iter()
            .map(|&x| {
                let d = f64::from(x) - out_mean;
                d * d
            })
            .sum::<f64>()
            / norm.samples.len() as f64)
            .sqrt();
        assert!(out_mean.abs() < 1e-5);
        assert!((out_std - 1.0).abs() < 1e-4);

        // Near-silent signal with `raw_std < 0.01`: std must be clamped to `0.01`.
        let tiny: Vec<f32> = (0..4_000)
            .map(|i| 1e-4 * (2.0 * PI * 200.0 * i as f64 / 16_000.0).sin() as f32)
            .collect();
        let tiny_norm = normalize_wav2vec2(&tiny);
        assert!(tiny_norm.stats.raw_std < WAV2VEC2_MIN_STD);
        assert_eq!(tiny_norm.stats.clamped_std, WAV2VEC2_MIN_STD);
        let expected_div = (0.01f64 * 0.01 + 1e-7).sqrt();
        assert!((tiny_norm.stats.divisor - expected_div).abs() < 1e-12);
        let max_abs = tiny_norm.samples.iter().fold(0.0f32, |m, &x| m.max(x.abs()));
        assert!(
            max_abs < 0.02,
            "clamping std >= 0.01 must prevent blowing up ultra-quiet audio (max={max_abs})"
        );
    }

    #[test]
    fn stitch_logits_validates_window_and_frame_dimensions() {
        let plan = slice_windows(&vec![0.0f32; 32_000]);
        assert_eq!(plan.windows.len(), 1);
        assert!(matches!(
            stitch_logits(&plan, &[vec![0.0; 10]], 0),
            Err(DspError::ZeroVocabSize)
        ));
        assert!(matches!(
            stitch_logits::<Vec<f32>>(&plan, &[], 32),
            Err(DspError::WindowCountMismatch {
                expected: 1,
                actual: 0
            })
        ));
        assert!(matches!(
            stitch_logits(&plan, &[vec![0.0; 17]], 4),
            Err(DspError::UnalignedLogitLength { .. })
        ));
        assert!(matches!(
            stitch_logits(&plan, &[vec![0.0; 100 * 4]], 4),
            Err(DspError::WindowFrameCountMismatch { .. })
        ));
    }
}
