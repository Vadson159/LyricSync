//! Pure-Rust audio demuxing, decoding, and resampling with zero `ffmpeg` and zero C/FFI codecs.
//!
//! Architecture:
//! - **Container demuxing**: `symphonia` 0.6 (`mkv`/WebM, `ogg`, `isomp4`/M4A, `mp3`, `flac`,
//!   `wav`), explicitly compiled **without** `symphonia-codec-aac`.
//! - **Opus (`rusty-opus`)**: Demuxes raw Opus packets from WebM/Ogg via `symphonia` and decodes
//!   directly in pure Rust (RFC 6716 / RFC 8251), using **native 16 kHz** output for Pass 1 (zero
//!   resampling overhead) and 48 kHz -> `rubato` 44.1 kHz stereo for Pass 2. Handles `OpusHead`
//!   pre-skip, output gain, multistream layouts, and guards against the MP4 `dOps` endianness bug.
//! - **AAC / HE-AAC v1/v2 (`rusty_aac`)**: Decodes raw MP4 access units (configured from raw
//!   `esds` `AudioSpecificConfig` bytes) and standalone/HLS ADTS streams (with automatic ID3v2
//!   skipping and full SBR/PS reconstruction so HE-AAC streams decode at full `44.1 kHz` / `48 kHz`
//!   instead of half rate `22.05 kHz`).
//! - **MP3 / FLAC / WAV / Vorbis**: Decoded directly via `symphonia`.
//! - **Resampling (`rubato`)**: High-quality FFT / Sinc resampling invoked **only** when the
//!   decoded sample rate differs from the target rate (`16 kHz` for Pass 1, `44.1 kHz` stereo for
//!   Pass 2).

use std::io::Cursor;

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, Fft, FixedAsync, FixedSync, Resampler, SincInterpolationParameters,
    SincInterpolationType, WindowFunction,
};
use rusty_aac::{AacDecoder, AudioSpecificConfig, Error as AacError, is_adts, parse_adts};
use rusty_opus::multistream::{ChannelLayout, OpusMSDecoder};
use rusty_opus::OpusDecoder;
use symphonia::core::audio::sample::Sample;
use symphonia::core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_OPUS};
use symphonia::core::codecs::audio::{AudioCodecParameters, AudioDecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use thiserror::Error;

use crate::download::strip_leading_id3v2;

/// Target sample rate for Pass 1 (`mms-300m-1130-forced-aligner-ONNX` / Wav2Vec2): 16 kHz.
pub const PASS1_SAMPLE_RATE: u32 = 16_000;

/// Target sample rate for Pass 2 (`htdemucs-ft-vocals-onnx` vocal separation): 44.1 kHz.
pub const PASS2_SAMPLE_RATE: u32 = 44_100;

/// Hard maximum decoded audio duration permitted in RAM: 12 minutes (`720.0` seconds).
pub const MAX_DECODE_DURATION_SECS: f64 = 12.0 * 60.0;

/// RFC 6716 native Opus output sample rates.
pub const OPUS_NATIVE_RATES: [u32; 5] = [8_000, 12_000, 16_000, 24_000, 48_000];

/// Errors produced during pure-Rust audio demuxing, decoding, or resampling.
#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("empty audio buffer")]
    EmptyInput,

    #[error("unsupported or unrecognized audio container: {0}")]
    UnsupportedContainer(String),

    #[error("no playable audio track found in container")]
    NoAudioTrack,

    #[error("audio track is missing codec parameters")]
    MissingCodecParams,

    #[error("unsupported audio codec ({0})")]
    UnsupportedCodec(String),

    #[error("Opus decode error: {0}")]
    Opus(String),

    #[error("AAC / HE-AAC decode error: {0}")]
    Aac(String),

    #[error("Symphonia decode error: {0}")]
    Symphonia(String),

    #[error("resampler error: {0}")]
    Resample(String),

    #[error(
        "decoded audio duration {duration_secs:.2}s exceeds {max_secs:.0}s (12-minute) safety cap"
    )]
    DurationExceeded { duration_secs: f64, max_secs: f64 },

    #[error("no audio samples could be decoded from stream")]
    NoDecodedSamples,
}

/// Decoded interleaved floating-point PCM audio buffer in nominal `[-1.0, 1.0]` range.
#[derive(Debug, Clone)]
pub struct DecodedPcm {
    /// Sample rate in Hz.
    pub sample_rate: u32,
    /// Number of interleaved channels (`1` = mono, `2` = stereo).
    pub channels: u16,
    /// Interleaved `f32` PCM samples (`len == frames * channels`).
    pub interleaved: Vec<f32>,
    /// Native sample rate produced by the codec before any `rubato` resampling.
    pub native_sample_rate: u32,
    /// Whether `rubato` resampling was invoked (false when `native_sample_rate == sample_rate`).
    pub was_resampled: bool,
}

impl DecodedPcm {
    /// Number of PCM frames (samples per channel).
    #[must_use]
    pub fn frames(&self) -> usize {
        self.interleaved.len() / self.channels.max(1) as usize
    }

    /// Total duration of this decoded PCM buffer in seconds.
    #[must_use]
    pub fn duration_secs(&self) -> f64 {
        if self.sample_rate == 0 {
            return 0.0;
        }
        self.frames() as f64 / f64::from(self.sample_rate)
    }

    /// Splits interleaved stereo (or duplicates mono) into planar `(left, right)` vectors.
    #[must_use]
    pub fn to_stereo_planar(&self) -> (Vec<f32>, Vec<f32>) {
        let frames = self.frames();
        let mut left = Vec::with_capacity(frames);
        let mut right = Vec::with_capacity(frames);
        if self.channels == 1 {
            left.extend_from_slice(&self.interleaved);
            right.extend_from_slice(&self.interleaved);
        } else {
            let ch = self.channels as usize;
            for frame in self.interleaved.chunks_exact(ch) {
                left.push(frame[0]);
                right.push(frame[1]);
            }
        }
        (left, right)
    }
}

/// Decodes in-RAM audio bytes for **Pass 1** (`16 kHz`, preserving mono or stereo so
/// [`crate::dsp::phase_safe_stereo_to_mono`] can run vocal-band L/R phase correlation).
///
/// - Opus streams decode natively at `16 kHz` with **zero resampling**.
/// - AAC / HE-AAC v1/v2 streams decode via `rusty_aac` at full SBR output rate (never half-rate),
///   then resample to `16 kHz` via `rubato`.
/// - MP3 / FLAC / WAV / Vorbis decode via `symphonia` and resample to `16 kHz` only if needed.
pub fn decode_for_pass1(
    data: Cursor<Vec<u8>>,
    container_hint: Option<&str>,
) -> Result<DecodedPcm, DecodeError> {
    decode_to_target(
        data,
        container_hint,
        PASS1_SAMPLE_RATE,
        false,
        MAX_DECODE_DURATION_SECS,
    )
}

/// Decodes in-RAM audio bytes for **Pass 2** (`44.1 kHz` **stereo**, ready for
/// `htdemucs-ft-vocals-onnx`).
///
/// - Opus streams decode at `48 kHz` stereo and resample via `rubato` to `44.1 kHz` stereo.
/// - AAC / HE-AAC v1/v2 streams decode via `rusty_aac` at full `44.1 kHz` (SBR + PS) with **zero
///   resampling** when already `44.1 kHz`.
/// - Mono inputs are cleanly duplicated to stereo; surround (>2ch) is downmixed to stereo.
pub fn decode_for_pass2(
    data: Cursor<Vec<u8>>,
    container_hint: Option<&str>,
) -> Result<DecodedPcm, DecodeError> {
    decode_to_target(
        data,
        container_hint,
        PASS2_SAMPLE_RATE,
        true,
        MAX_DECODE_DURATION_SECS,
    )
}

/// Decodes in-RAM audio bytes to an arbitrary `target_sample_rate` with configurable stereo
/// enforcement and duration safety cap.
pub fn decode_to_target(
    data: Cursor<Vec<u8>>,
    container_hint: Option<&str>,
    target_sample_rate: u32,
    force_stereo: bool,
    max_duration_secs: f64,
) -> Result<DecodedPcm, DecodeError> {
    let raw = data.into_inner();
    if raw.is_empty() {
        return Err(DecodeError::EmptyInput);
    }

    let mut decoded = if is_standalone_adts(&raw, container_hint) {
        decode_adts_stream(&raw, max_duration_secs)?
    } else {
        decode_container_stream(raw, container_hint, target_sample_rate, max_duration_secs)?
    };

    if decoded.interleaved.is_empty() {
        return Err(DecodeError::NoDecodedSamples);
    }

    // Normalize surround (>2ch) down to stereo before resampling.
    if decoded.channels > 2 {
        decoded.interleaved = downmix_to_stereo(&decoded.interleaved, decoded.channels as usize);
        decoded.channels = 2;
    }

    // Duplicate mono to stereo when Pass 2 (HTDemucs) requires stereo.
    if force_stereo && decoded.channels == 1 {
        decoded.interleaved = mono_to_stereo(&decoded.interleaved);
        decoded.channels = 2;
    }

    let native_rate = decoded.sample_rate;
    if native_rate != target_sample_rate {
        let resampled = resample_interleaved(
            &decoded.interleaved,
            decoded.channels as usize,
            native_rate,
            target_sample_rate,
        )?;
        decoded.interleaved = resampled;
        decoded.sample_rate = target_sample_rate;
        decoded.was_resampled = true;
    } else {
        decoded.was_resampled = false;
    }
    decoded.native_sample_rate = native_rate;

    Ok(decoded)
}

/// Probes approximate track duration in seconds from container headers (or ADTS frame scan)
/// without performing a full decode. Returns `None` if the container omits duration metadata.
#[must_use]
pub fn probe_duration_secs(bytes: &[u8], container_hint: Option<&str>) -> Option<f64> {
    if bytes.is_empty() {
        return None;
    }

    if is_standalone_adts(bytes, container_hint) {
        return probe_adts_duration_secs(bytes);
    }

    let mss = MediaSourceStream::new(Box::new(Cursor::new(bytes.to_vec())), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = container_hint {
        hint.with_extension(ext);
    }
    let format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .ok()?;
    let track = format.default_track(TrackType::Audio)?;

    if let (Some(tb), Some(dur)) = (track.time_base, track.duration) {
        if let Some(t) = tb.calc_duration(dur) {
            return Some(t.as_secs_f64());
        }
    }
    if let (Some(num_frames), Some(sr)) = (
        track.num_frames,
        track
            .codec_params
            .as_ref()
            .and_then(|cp| cp.audio())
            .and_then(|ap| ap.sample_rate),
    ) {
        if sr > 0 {
            return Some(num_frames as f64 / f64::from(sr));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Standalone / HLS ADTS AAC & HE-AAC v1/v2 Decoding via `rusty_aac`
// ---------------------------------------------------------------------------

/// Detects raw ADTS `.aac` streams (including concatenated SoundCloud HLS segments with optional
/// ID3v2 headers).
#[must_use]
pub fn is_standalone_adts(bytes: &[u8], container_hint: Option<&str>) -> bool {
    let trimmed = strip_leading_id3v2(bytes);
    if !is_adts(trimmed) {
        return false;
    }
    let Ok(hdr) = parse_adts(trimmed) else {
        return false;
    };
    if hdr.frame_length < hdr.header_len || hdr.frame_length > trimmed.len() {
        return false;
    }
    if hdr.frame_length == trimmed.len() {
        return true;
    }
    // Verify a second ADTS syncword (or an inter-segment ID3v2 tag followed by ADTS) follows.
    let next = strip_leading_id3v2(&trimmed[hdr.frame_length..]);
    if is_adts(next) {
        return true;
    }
    matches!(container_hint, Some("aac" | "adts"))
}

fn probe_adts_duration_secs(bytes: &[u8]) -> Option<f64> {
    let mut pos = 0usize;
    let mut total_secs = 0.0f64;
    let mut frames = 0usize;

    while pos < bytes.len() {
        let rest = strip_leading_id3v2(&bytes[pos..]);
        let skipped = bytes.len() - pos - rest.len();
        pos += skipped;
        if pos + 7 > bytes.len() {
            break;
        }
        let Ok(hdr) = parse_adts(&bytes[pos..]) else {
            pos += 1;
            continue;
        };
        if hdr.frame_length < hdr.header_len || pos + hdr.frame_length > bytes.len() {
            break;
        }
        let blocks = (rusty_aac::adts_raw_blocks(&bytes[pos..]) as usize) + 1;
        // Core AAC frame is 1024 samples per raw_data_block (for dual-rate SBR, both core samples
        // and core sample_rate double together, so duration `1024 / core_sr` is invariant!).
        total_secs += (blocks * 1024) as f64 / f64::from(hdr.sample_rate);
        frames += 1;
        pos += hdr.frame_length;
    }

    (frames > 0).then_some(total_secs)
}

/// Decodes a standalone or concatenated-HLS ADTS AAC / HE-AAC v1/v2 stream with `rusty_aac`.
fn decode_adts_stream(bytes: &[u8], max_duration_secs: f64) -> Result<DecodedPcm, DecodeError> {
    let mut decoder = AacDecoder::new();
    let mut acc = AacFrameAccumulator::new(max_duration_secs);
    let mut pos = 0usize;

    while pos < bytes.len() {
        let rest = strip_leading_id3v2(&bytes[pos..]);
        let skipped = bytes.len() - pos - rest.len();
        pos += skipped;
        if pos + 7 > bytes.len() {
            break;
        }
        if !is_adts(&bytes[pos..]) {
            // Resync to the next ADTS syncword if trailing garbage exists between HLS segments.
            if let Some(rel) = find_next_adts_sync(&bytes[pos + 1..]) {
                pos += 1 + rel;
                continue;
            }
            break;
        }
        let hdr = match parse_adts(&bytes[pos..]) {
            Ok(h) if h.frame_length >= h.header_len && pos + h.frame_length <= bytes.len() => h,
            _ => {
                pos += 1;
                continue;
            }
        };
        let frame_bytes = &bytes[pos..pos + hdr.frame_length];
        pos += hdr.frame_length;

        match decoder.decode(frame_bytes, None) {
            Ok(decoded) => acc.push(decoded.sample_rate, decoded.channels, &decoded.samples)?,
            Err(AacError::Again) => continue,
            Err(err) => {
                // Tolerate a single corrupt edge packet if we already decoded audio, otherwise err.
                if acc.total_frames() == 0 {
                    return Err(DecodeError::Aac(err.to_string()));
                }
            }
        }
    }

    acc.finish()
}

fn find_next_adts_sync(slice: &[u8]) -> Option<usize> {
    for i in 0..slice.len().saturating_sub(1) {
        if is_adts(&slice[i..]) {
            return Some(i);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Container Demuxing via Symphonia 0.6 + Pure-Rust Codec Dispatch
// ---------------------------------------------------------------------------

fn decode_container_stream(
    raw: Vec<u8>,
    container_hint: Option<&str>,
    target_sample_rate: u32,
    max_duration_secs: f64,
) -> Result<DecodedPcm, DecodeError> {
    let mss = MediaSourceStream::new(Box::new(Cursor::new(raw)), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = container_hint {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| DecodeError::UnsupportedContainer(e.to_string()))?;

    let track = format
        .default_track(TrackType::Audio)
        .ok_or(DecodeError::NoAudioTrack)?
        .clone();

    // Fast-fail on container duration metadata exceeding the 12-minute safety ceiling.
    if let (Some(tb), Some(dur)) = (track.time_base, track.duration) {
        if let Some(t) = tb.calc_duration(dur) {
            let secs = t.as_secs_f64();
            if secs > max_duration_secs {
                return Err(DecodeError::DurationExceeded {
                    duration_secs: secs,
                    max_secs: max_duration_secs,
                });
            }
        }
    }

    let audio_params = track
        .codec_params
        .as_ref()
        .and_then(|cp| cp.audio())
        .ok_or(DecodeError::MissingCodecParams)?
        .clone();

    let track_id = track.id;

    if audio_params.codec == CODEC_ID_OPUS {
        return decode_opus_packets(
            format.as_mut(),
            track_id,
            &audio_params,
            track.delay,
            target_sample_rate,
            max_duration_secs,
        );
    }

    if audio_params.codec == CODEC_ID_AAC {
        return decode_aac_packets(
            format.as_mut(),
            track_id,
            &audio_params,
            track.delay,
            max_duration_secs,
        );
    }

    decode_symphonia_native(
        format.as_mut(),
        track_id,
        &audio_params,
        max_duration_secs,
    )
}

// ---------------------------------------------------------------------------
// Opus Decoding via `rusty-opus` (Native 16 kHz for Pass 1, 48 kHz for Pass 2)
// ---------------------------------------------------------------------------

/// Parsed `OpusHead` metadata with defensive handling for MP4 `dOps` endianness.
#[derive(Debug, Clone)]
struct ParsedOpusHeader {
    channels: usize,
    pre_skip_48k: u32,
    output_gain_linear: f32,
    multistream_layout: Option<ChannelLayout>,
}

fn parse_opus_extra_data(
    extra: Option<&[u8]>,
    fallback_channels: usize,
    track_delay: Option<u32>,
) -> Result<ParsedOpusHeader, DecodeError> {
    let Some(data) = extra else {
        return Ok(ParsedOpusHeader {
            channels: fallback_channels.max(1),
            pre_skip_48k: track_delay.unwrap_or(0),
            output_gain_linear: 1.0,
            multistream_layout: None,
        });
    };

    if data.len() >= 19 && &data[..8] == b"OpusHead" {
        let version = data[8];
        let channels = (data[9] as usize).max(1);

        // Guard against Symphonia's MP4 `dOps` atom bug: MP4 `dOps` stores version 0 and
        // big-endian pre_skip / input_sample_rate / output_gain, whereas RFC 7845 Ogg/WebM
        // `OpusHead` stores version 1 and little-endian integers.
        let is_mp4_dops = version == 0;
        let pre_skip_48k = if is_mp4_dops {
            u32::from(u16::from_be_bytes([data[10], data[11]]))
        } else {
            u32::from(u16::from_le_bytes([data[10], data[11]]))
        };
        let gain_q78 = if is_mp4_dops {
            i16::from_be_bytes([data[16], data[17]])
        } else {
            i16::from_le_bytes([data[16], data[17]])
        };
        let output_gain_linear = if gain_q78 == 0 {
            1.0
        } else {
            10.0f32.powf(f32::from(gain_q78) / (20.0 * 256.0))
        };

        let mapping_family = data[18];
        let multistream_layout = if mapping_family != 0 || channels > 2 {
            // Normalize header version byte to 1 if it came from MP4 `dOps` so
            // `ChannelLayout::from_opus_head` parses the mapping table cleanly.
            let mut normalized = data.to_vec();
            if is_mp4_dops {
                normalized[8] = 1;
            }
            Some(
                ChannelLayout::from_opus_head(&normalized)
                    .map_err(|e| DecodeError::Opus(e.to_string()))?,
            )
        } else {
            None
        };

        return Ok(ParsedOpusHeader {
            channels,
            pre_skip_48k: track_delay.unwrap_or(pre_skip_48k),
            output_gain_linear,
            multistream_layout,
        });
    }

    Ok(ParsedOpusHeader {
        channels: fallback_channels.max(1),
        pre_skip_48k: track_delay.unwrap_or(0),
        output_gain_linear: 1.0,
        multistream_layout: None,
    })
}

/// Picks the optimal RFC 6716 native Opus decode rate for `target_sample_rate`.
///
/// For Pass 1 (`16_000` Hz), returns `16_000` Hz directly (avoiding any resampling step).
/// For Pass 2 (`44_100` Hz), returns `48_000` Hz (resampled cleanly via `rubato`).
#[must_use]
pub fn choose_opus_decode_rate(target_sample_rate: u32) -> u32 {
    if OPUS_NATIVE_RATES.contains(&target_sample_rate) {
        target_sample_rate
    } else {
        48_000
    }
}

enum OpusBackend {
    Single(Box<OpusDecoder>),
    Multi(OpusMSDecoder),
}

impl OpusBackend {
    fn decode(&mut self, packet: &[u8], max_frames: usize, out: &mut [f32]) -> Result<usize, DecodeError> {
        match self {
            Self::Single(dec) => dec
                .decode(packet, max_frames, out)
                .map_err(|e| DecodeError::Opus(e.to_string())),
            Self::Multi(dec) => dec
                .decode(packet, max_frames, out)
                .map_err(|e| DecodeError::Opus(e.to_string())),
        }
    }
}

fn decode_opus_packets(
    format: &mut dyn FormatReader,
    track_id: u32,
    audio_params: &AudioCodecParameters,
    track_delay: Option<u32>,
    target_sample_rate: u32,
    max_duration_secs: f64,
) -> Result<DecodedPcm, DecodeError> {
    let fallback_channels = audio_params
        .channels
        .as_ref()
        .map_or(2, |c| c.count())
        .max(1);
    let head = parse_opus_extra_data(
        audio_params.extra_data.as_deref(),
        fallback_channels,
        track_delay,
    )?;

    let opus_rate = choose_opus_decode_rate(target_sample_rate);
    let channels = head.channels;

    let mut backend = if let Some(layout) = head.multistream_layout {
        OpusBackend::Multi(
            OpusMSDecoder::with_layout(opus_rate as i32, layout)
                .map_err(|e| DecodeError::Opus(e.to_string()))?,
        )
    } else {
        OpusBackend::Single(Box::new(
            OpusDecoder::new(opus_rate as i32, channels)
                .map_err(|e| DecodeError::Opus(e.to_string()))?,
        ))
    };

    // Scale 48 kHz pre-skip to the chosen native Opus decode rate (e.g. /3 at 16 kHz).
    let scale_from_48k = |samples_48k: u64| -> usize {
        ((samples_48k * u64::from(opus_rate) + 24_000) / 48_000) as usize
    };
    let mut remaining_pre_skip = scale_from_48k(u64::from(head.pre_skip_48k));
    let mut saw_packet_trim_start = false;

    // Max Opus packet duration per RFC 6716 is 120 ms.
    let max_frame_samples = (opus_rate as usize * 120) / 1000;
    let mut pkt_pcm = vec![0.0f32; max_frame_samples * channels];
    let max_frames_cap = (max_duration_secs * f64::from(opus_rate)).ceil() as usize;
    let mut out_interleaved = Vec::new();

    while let Some(packet) = format
        .next_packet()
        .map_err(|e| DecodeError::Symphonia(e.to_string()))?
    {
        if packet.track_id != track_id {
            continue;
        }
        if packet.data.is_empty() {
            continue;
        }

        let frames_decoded = backend.decode(&packet.data, max_frame_samples, &mut pkt_pcm)?;
        if frames_decoded == 0 {
            continue;
        }

        let mut start_frame = 0usize;
        let mut end_frame = frames_decoded;

        let pkt_trim_start = packet.trim_start.get();
        if pkt_trim_start > 0 {
            saw_packet_trim_start = true;
            remaining_pre_skip = 0;
            start_frame = scale_from_48k(pkt_trim_start).min(end_frame);
        } else if !saw_packet_trim_start && remaining_pre_skip > 0 {
            let skip = remaining_pre_skip.min(end_frame);
            start_frame = skip;
            remaining_pre_skip -= skip;
        }

        let pkt_trim_end = packet.trim_end.get();
        if pkt_trim_end > 0 {
            let trim_end = scale_from_48k(pkt_trim_end);
            end_frame = end_frame.saturating_sub(trim_end).max(start_frame);
        }

        if end_frame > start_frame {
            let slice = &mut pkt_pcm[start_frame * channels..end_frame * channels];
            if (head.output_gain_linear - 1.0).abs() > 1e-6 {
                for s in slice.iter_mut() {
                    *s *= head.output_gain_linear;
                }
            }
            out_interleaved.extend_from_slice(slice);

            let total_frames = out_interleaved.len() / channels;
            if total_frames > max_frames_cap {
                return Err(DecodeError::DurationExceeded {
                    duration_secs: total_frames as f64 / f64::from(opus_rate),
                    max_secs: max_duration_secs,
                });
            }
        }
    }

    Ok(DecodedPcm {
        sample_rate: opus_rate,
        channels: channels as u16,
        interleaved: out_interleaved,
        native_sample_rate: opus_rate,
        was_resampled: false,
    })
}

// ---------------------------------------------------------------------------
// Container AAC / HE-AAC v1/v2 Decoding via `rusty_aac`
// ---------------------------------------------------------------------------

fn decode_aac_packets(
    format: &mut dyn FormatReader,
    track_id: u32,
    audio_params: &AudioCodecParameters,
    track_delay: Option<u32>,
    max_duration_secs: f64,
) -> Result<DecodedPcm, DecodeError> {
    // Prefer raw `AudioSpecificConfig` bytes (`esds` payload) so explicit HE-AAC v1 (SBR) and
    // HE-AAC v2 (PS) signalling is parsed completely.
    let mut decoder = if let Some(extra) = audio_params.extra_data.as_deref() {
        if !extra.is_empty() {
            AacDecoder::with_config_bytes(extra).map_err(|e| DecodeError::Aac(e.to_string()))?
        } else {
            build_fallback_aac_decoder(audio_params)?
        }
    } else {
        build_fallback_aac_decoder(audio_params)?
    };

    let mut acc = AacFrameAccumulator::new(max_duration_secs);
    let mut remaining_delay = track_delay.unwrap_or(0) as usize;

    while let Some(packet) = format
        .next_packet()
        .map_err(|e| DecodeError::Symphonia(e.to_string()))?
    {
        if packet.track_id != track_id {
            continue;
        }
        if packet.data.is_empty() {
            continue;
        }

        match decoder.decode(&packet.data, Some(packet.pts.get())) {
            Ok(decoded) => {
                let ch = decoded.channels.max(1) as usize;
                let total_frames = decoded.frames();
                let mut start_frame = 0usize;
                let mut end_frame = total_frames;

                let pkt_trim_start = packet.trim_start.get() as usize;
                if pkt_trim_start > 0 {
                    remaining_delay = 0;
                    start_frame = pkt_trim_start.min(end_frame);
                } else if remaining_delay > 0 {
                    let skip = remaining_delay.min(end_frame);
                    start_frame = skip;
                    remaining_delay -= skip;
                }

                let pkt_trim_end = packet.trim_end.get() as usize;
                if pkt_trim_end > 0 {
                    end_frame = end_frame.saturating_sub(pkt_trim_end).max(start_frame);
                }

                if end_frame > start_frame {
                    let slice = &decoded.samples[start_frame * ch..end_frame * ch];
                    acc.push(decoded.sample_rate, decoded.channels, slice)?;
                }
            }
            Err(AacError::Again) => continue,
            Err(err) => {
                if acc.total_frames() == 0 {
                    return Err(DecodeError::Aac(err.to_string()));
                }
            }
        }
    }

    acc.finish()
}

fn build_fallback_aac_decoder(audio_params: &AudioCodecParameters) -> Result<AacDecoder, DecodeError> {
    let sample_rate = audio_params
        .sample_rate
        .ok_or_else(|| DecodeError::Aac("missing AAC sample rate".to_owned()))?;
    let channels = audio_params
        .channels
        .as_ref()
        .map_or(2, |c| c.count()) as u16;
    Ok(AacDecoder::with_config(AudioSpecificConfig {
        object_type: 2, // AAC-LC core (implicit SBR in fill elements is still auto-detected)
        sample_rate,
        channels,
    }))
}

/// Accumulates decoded `rusty_aac` frames and seamlessly normalizes implicit HE-AAC v1 (SBR) /
/// HE-AAC v2 (PS) mid-stream sample-rate doubling or mono->stereo upgrades.
struct AacFrameAccumulator {
    max_duration_secs: f64,
    sample_rate: u32,
    channels: u16,
    samples: Vec<f32>,
}

impl AacFrameAccumulator {
    fn new(max_duration_secs: f64) -> Self {
        Self {
            max_duration_secs,
            sample_rate: 0,
            channels: 0,
            samples: Vec::new(),
        }
    }

    fn total_frames(&self) -> usize {
        if self.channels == 0 {
            return 0;
        }
        self.samples.len() / self.channels as usize
    }

    fn push(&mut self, sr: u32, ch: u16, frame_samples: &[f32]) -> Result<(), DecodeError> {
        if frame_samples.is_empty() || sr == 0 || ch == 0 {
            return Ok(());
        }

        if self.sample_rate == 0 {
            self.sample_rate = sr;
            self.channels = ch;
            self.samples.extend_from_slice(frame_samples);
        } else {
            // Handle implicit HE-AAC v1 (SBR) sample-rate doubling (e.g. 22050 -> 44100 Hz)
            // or implicit HE-AAC v2 (PS) mono -> stereo upgrade on early frames.
            if ch != self.channels {
                if self.channels == 1 && ch == 2 {
                    self.samples = mono_to_stereo(&self.samples);
                    self.channels = 2;
                } else if self.channels == 2 && ch == 1 {
                    let stereo = mono_to_stereo(frame_samples);
                    self.append_at_rate(sr, &stereo)?;
                    return self.check_duration();
                } else {
                    self.samples = downmix_to_stereo(&self.samples, self.channels as usize);
                    self.channels = 2;
                    let norm = if ch > 2 {
                        downmix_to_stereo(frame_samples, ch as usize)
                    } else if ch == 1 {
                        mono_to_stereo(frame_samples)
                    } else {
                        frame_samples.to_vec()
                    };
                    self.append_at_rate(sr, &norm)?;
                    return self.check_duration();
                }
            }

            if sr > self.sample_rate {
                // Upgrade any tiny leading core-rate prefix up to the full SBR output rate.
                self.samples = resample_interleaved(
                    &self.samples,
                    self.channels as usize,
                    self.sample_rate,
                    sr,
                )?;
                self.sample_rate = sr;
                self.samples.extend_from_slice(frame_samples);
            } else if sr < self.sample_rate {
                self.append_at_rate(sr, frame_samples)?;
            } else {
                self.samples.extend_from_slice(frame_samples);
            }
        }

        self.check_duration()
    }

    fn append_at_rate(&mut self, sr: u32, data: &[f32]) -> Result<(), DecodeError> {
        if sr == self.sample_rate {
            self.samples.extend_from_slice(data);
        } else {
            let resampled = resample_interleaved(data, self.channels as usize, sr, self.sample_rate)?;
            self.samples.extend_from_slice(&resampled);
        }
        Ok(())
    }

    fn check_duration(&self) -> Result<(), DecodeError> {
        if self.sample_rate == 0 || self.channels == 0 {
            return Ok(());
        }
        let dur = self.total_frames() as f64 / f64::from(self.sample_rate);
        if dur > self.max_duration_secs {
            return Err(DecodeError::DurationExceeded {
                duration_secs: dur,
                max_secs: self.max_duration_secs,
            });
        }
        Ok(())
    }

    fn finish(self) -> Result<DecodedPcm, DecodeError> {
        if self.samples.is_empty() || self.sample_rate == 0 || self.channels == 0 {
            return Err(DecodeError::NoDecodedSamples);
        }
        Ok(DecodedPcm {
            sample_rate: self.sample_rate,
            channels: self.channels,
            interleaved: self.samples,
            native_sample_rate: self.sample_rate,
            was_resampled: false,
        })
    }
}

// ---------------------------------------------------------------------------
// Symphonia Native Decoding (MP3 / FLAC / WAV / PCM / ADPCM / Vorbis)
// ---------------------------------------------------------------------------

fn decode_symphonia_native(
    format: &mut dyn FormatReader,
    track_id: u32,
    audio_params: &AudioCodecParameters,
    max_duration_secs: f64,
) -> Result<DecodedPcm, DecodeError> {
    let dec_opts = AudioDecoderOptions::default();
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(audio_params, &dec_opts)
        .map_err(|e| DecodeError::UnsupportedCodec(format!("{}: {e}", audio_params.codec)))?;

    let mut sample_rate = audio_params.sample_rate.unwrap_or(0);
    let mut channels = audio_params.channels.as_ref().map_or(0, |c| c.count()) as u16;
    let mut out_interleaved = Vec::new();
    let mut scratch: Vec<f32> = Vec::new();

    while let Some(packet) = format
        .next_packet()
        .map_err(|e| DecodeError::Symphonia(e.to_string()))?
    {
        if packet.track_id != track_id {
            continue;
        }

        match decoder.decode(&packet) {
            Ok(audio_buf) => {
                let spec = audio_buf.spec();
                let buf_sr = spec.rate();
                let buf_ch = spec.channels().count() as u16;
                if buf_sr == 0 || buf_ch == 0 {
                    continue;
                }
                if sample_rate == 0 {
                    sample_rate = buf_sr;
                }
                if channels == 0 {
                    channels = buf_ch;
                }

                let needed = audio_buf.samples_interleaved();
                scratch.resize(needed, f32::MID);
                audio_buf.copy_to_slice_interleaved(&mut scratch);

                if buf_ch == channels {
                    out_interleaved.extend_from_slice(&scratch);
                } else if buf_ch == 1 && channels == 2 {
                    out_interleaved.extend_from_slice(&mono_to_stereo(&scratch));
                } else {
                    // Normalize channel mismatch to stereo.
                    if channels != 2 {
                        out_interleaved = downmix_to_stereo(&out_interleaved, channels as usize);
                        channels = 2;
                    }
                    let norm = if buf_ch == 1 {
                        mono_to_stereo(&scratch)
                    } else {
                        downmix_to_stereo(&scratch, buf_ch as usize)
                    };
                    out_interleaved.extend_from_slice(&norm);
                }

                let frames = out_interleaved.len() / channels as usize;
                let dur = frames as f64 / f64::from(sample_rate);
                if dur > max_duration_secs {
                    return Err(DecodeError::DurationExceeded {
                        duration_secs: dur,
                        max_secs: max_duration_secs,
                    });
                }
            }
            Err(SymphoniaError::DecodeError(_)) | Err(SymphoniaError::IoError(_)) => continue,
            Err(SymphoniaError::ResetRequired) => break,
            Err(err) => return Err(DecodeError::Symphonia(err.to_string())),
        }
    }

    if out_interleaved.is_empty() || sample_rate == 0 || channels == 0 {
        return Err(DecodeError::NoDecodedSamples);
    }

    Ok(DecodedPcm {
        sample_rate,
        channels,
        interleaved: out_interleaved,
        native_sample_rate: sample_rate,
        was_resampled: false,
    })
}

// ---------------------------------------------------------------------------
// High-Quality Resampling via `rubato` (Only when `in_rate != out_rate`)
// ---------------------------------------------------------------------------

/// High-quality resampling of interleaved `f32` PCM via `rubato`.
///
/// Uses synchronous FFT resampling (`rubato::Fft` with BlackmanHarris2 window) for standard audio
/// rate pairs (e.g. `48000 <-> 44100`, `44100 -> 16000`, `48000 -> 16000`) and falls back to
/// `rubato::Async::new_sinc` for exotic non-rational/prime sample rate pairs.
///
/// Automatically strips resampler startup delay via `Resampler::process_all`.
pub fn resample_interleaved(
    interleaved: &[f32],
    channels: usize,
    in_rate: u32,
    out_rate: u32,
) -> Result<Vec<f32>, DecodeError> {
    if channels == 0 || in_rate == 0 || out_rate == 0 {
        return Err(DecodeError::Resample(format!(
            "invalid resample params: ch={channels}, in_rate={in_rate}, out_rate={out_rate}"
        )));
    }
    if in_rate == out_rate || interleaved.is_empty() {
        return Ok(interleaved.to_vec());
    }

    let num_frames = interleaved.len() / channels;
    if num_frames == 0 {
        return Ok(Vec::new());
    }

    let input_adapter = InterleavedSlice::new(&interleaved[..num_frames * channels], channels, num_frames)
        .map_err(|e| DecodeError::Resample(e.to_string()))?;

    let g = gcd_usize(in_rate as usize, out_rate as usize);
    let min_in = in_rate as usize / g;
    let min_out = out_rate as usize / g;

    let resampled = if min_in <= 2048 && min_out <= 2048 {
        let chunk_size = 1024usize.max(min_in);
        let mut resampler = Fft::<f32>::new(
            in_rate as usize,
            out_rate as usize,
            chunk_size,
            channels,
            FixedSync::Input,
        )
        .map_err(|e| DecodeError::Resample(e.to_string()))?;
        resampler
            .process_all(&input_adapter, num_frames, None)
            .map_err(|e| DecodeError::Resample(e.to_string()))?
    } else {
        let params = SincInterpolationParameters {
            sinc_len: 128,
            f_cutoff: Some(0.95),
            interpolation: SincInterpolationType::Cubic,
            oversampling_factor: 128,
            window: WindowFunction::BlackmanHarris2,
        };
        let mut resampler = Async::<f32>::new_sinc(
            f64::from(out_rate) / f64::from(in_rate),
            1.1,
            &params,
            1024,
            channels,
            FixedAsync::Input,
        )
        .map_err(|e| DecodeError::Resample(e.to_string()))?;
        resampler
            .process_all(&input_adapter, num_frames, None)
            .map_err(|e| DecodeError::Resample(e.to_string()))?
    };

    Ok(resampled.take_data())
}

fn gcd_usize(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

fn mono_to_stereo(mono: &[f32]) -> Vec<f32> {
    let mut out = Vec::with_capacity(mono.len() * 2);
    for &s in mono {
        out.push(s);
        out.push(s);
    }
    out
}

/// Downmixes multi-channel interleaved PCM (`channels >= 2`) cleanly to 2-channel stereo.
fn downmix_to_stereo(interleaved: &[f32], channels: usize) -> Vec<f32> {
    if channels == 2 {
        return interleaved.to_vec();
    }
    if channels == 1 {
        return mono_to_stereo(interleaved);
    }
    let frames = interleaved.len() / channels;
    let mut out = Vec::with_capacity(frames * 2);
    const SQRT_HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;

    for frame in interleaved.chunks_exact(channels) {
        let (l, r) = match channels {
            // Standard 5.1 (FL, FR, FC, LFE, BL, BR)
            6 => {
                let fl = frame[0];
                let fr = frame[1];
                let fc = frame[2];
                let bl = frame[4];
                let br = frame[5];
                let norm = 1.0 / (1.0 + SQRT_HALF + SQRT_HALF);
                (
                    (fl + SQRT_HALF * fc + SQRT_HALF * bl) * norm,
                    (fr + SQRT_HALF * fc + SQRT_HALF * br) * norm,
                )
            }
            // Standard 7.1 (FL, FR, FC, LFE, BL, BR, SL, SR)
            8 => {
                let fl = frame[0];
                let fr = frame[1];
                let fc = frame[2];
                let bl = frame[4];
                let br = frame[5];
                let sl = frame[6];
                let sr = frame[7];
                let norm = 1.0 / (1.0 + 3.0 * SQRT_HALF);
                (
                    (fl + SQRT_HALF * (fc + bl + sl)) * norm,
                    (fr + SQRT_HALF * (fc + br + sr)) * norm,
                )
            }
            // Generic multi-channel: fold even channels into L, odd into R.
            _ => {
                let mut l_sum = 0.0f32;
                let mut r_sum = 0.0f32;
                let mut l_cnt = 0.0f32;
                let mut r_cnt = 0.0f32;
                for (idx, &v) in frame.iter().enumerate() {
                    if idx % 2 == 0 {
                        l_sum += v;
                        l_cnt += 1.0;
                    } else {
                        r_sum += v;
                        r_cnt += 1.0;
                    }
                }
                (l_sum / l_cnt.max(1.0), r_sum / r_cnt.max(1.0))
            }
        };
        out.push(l);
        out.push(r);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthesize_wav(sample_rate: u32, channels: u16, frames: usize, freq_hz: f64) -> Vec<u8> {
        let data_bytes = (frames * channels as usize * 2) as u32;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM s16le
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * u32::from(channels) * 2).to_le_bytes());
        out.extend_from_slice(&(channels * 2).to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..frames {
            let t = i as f64 / f64::from(sample_rate);
            let sample = ((2.0 * std::f64::consts::PI * freq_hz * t).sin() * 0.5 * 32767.0) as i16;
            for _ in 0..channels {
                out.extend_from_slice(&sample.to_le_bytes());
            }
        }
        out
    }

    /// Minimal RFC 3533 Ogg page writer with exact Ogg CRC-32 (polynomial `0x04C11DB7`) for
    /// real end-to-end Ogg Opus demuxing + `rusty-opus` decoding tests.
    fn ogg_crc32(data: &[u8]) -> u32 {
        let mut crc = 0u32;
        for &b in data {
            crc ^= u32::from(b) << 24;
            for _ in 0..8 {
                if (crc & 0x8000_0000) != 0 {
                    crc = (crc << 1) ^ 0x04C1_1DB7;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    fn write_ogg_page(
        out: &mut Vec<u8>,
        header_type: u8,
        granule_pos: u64,
        serial: u32,
        seq_no: u32,
        packets: &[&[u8]],
    ) {
        let mut lacing = Vec::new();
        for pkt in packets {
            let mut rem = pkt.len();
            while rem >= 255 {
                lacing.push(255u8);
                rem -= 255;
            }
            lacing.push(rem as u8);
        }

        let start = out.len();
        out.extend_from_slice(b"OggS");
        out.push(0); // stream structure version
        out.push(header_type);
        out.extend_from_slice(&granule_pos.to_le_bytes());
        out.extend_from_slice(&serial.to_le_bytes());
        out.extend_from_slice(&seq_no.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // CRC placeholder
        out.push(lacing.len() as u8);
        out.extend_from_slice(&lacing);
        for pkt in packets {
            out.extend_from_slice(pkt);
        }

        let crc = ogg_crc32(&out[start..]);
        out[start + 22..start + 26].copy_from_slice(&crc.to_le_bytes());
    }

    fn synthesize_ogg_opus_stereo(duration_ms: usize, freq_hz: f64) -> Vec<u8> {
        let sr = 48_000i32;
        let frame_samples = 960usize; // 20 ms at 48 kHz
        let num_packets = duration_ms / 20;
        let pre_skip: u16 = 312;

        let mut enc = rusty_opus::OpusEncoder::new(sr, 2, rusty_opus::Application::Audio).unwrap();
        enc.bitrate_bps = 96_000;

        let mut encoded_packets: Vec<Vec<u8>> = Vec::with_capacity(num_packets);
        let mut pkt_buf = [0u8; 1500];
        let mut pcm = vec![0.0f32; frame_samples * 2];

        for p in 0..num_packets {
            for i in 0..frame_samples {
                let sample_idx = p * frame_samples + i;
                let t = sample_idx as f64 / f64::from(sr);
                let val = (2.0 * std::f64::consts::PI * freq_hz * t).sin() as f32 * 0.5;
                pcm[2 * i] = val;
                pcm[2 * i + 1] = val;
            }
            let len = enc.encode(&pcm, frame_samples, &mut pkt_buf).unwrap();
            encoded_packets.push(pkt_buf[..len].to_vec());
        }

        let mut ogg = Vec::new();
        let serial = 0x1234_5678u32;

        // Page 0: OpusHead (BOS)
        let mut opus_head = Vec::with_capacity(19);
        opus_head.extend_from_slice(b"OpusHead");
        opus_head.push(1); // version
        opus_head.push(2); // stereo channels
        opus_head.extend_from_slice(&pre_skip.to_le_bytes());
        opus_head.extend_from_slice(&48_000u32.to_le_bytes());
        opus_head.extend_from_slice(&0i16.to_le_bytes()); // output gain
        opus_head.push(0); // mapping family 0
        write_ogg_page(&mut ogg, 0x02, 0, serial, 0, &[&opus_head]);

        // Page 1: OpusTags
        let mut opus_tags = Vec::new();
        opus_tags.extend_from_slice(b"OpusTags");
        let vendor = b"lyricsync-test";
        opus_tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
        opus_tags.extend_from_slice(vendor);
        opus_tags.extend_from_slice(&0u32.to_le_bytes()); // 0 user comments
        write_ogg_page(&mut ogg, 0x00, 0, serial, 1, &[&opus_tags]);

        // Audio pages (one packet per page for clean granule positions).
        let mut granule = 0u64;
        for (idx, pkt) in encoded_packets.iter().enumerate() {
            granule += frame_samples as u64;
            let flags = if idx + 1 == encoded_packets.len() { 0x04 } else { 0x00 };
            write_ogg_page(
                &mut ogg,
                flags,
                granule,
                serial,
                (idx + 2) as u32,
                &[pkt.as_slice()],
            );
        }

        ogg
    }

    #[test]
    fn opus_ogg_decodes_natively_at_16khz_for_pass1_and_resamples_to_44100_for_pass2() {
        let ogg_bytes = synthesize_ogg_opus_stereo(400, 440.0);

        // Pass 1: native 16 kHz Opus decoding — zero rubato resampling!
        let p1 = decode_for_pass1(Cursor::new(ogg_bytes.clone()), Some("ogg"))
            .expect("Ogg Opus Pass 1 decode should succeed");
        assert_eq!(p1.sample_rate, PASS1_SAMPLE_RATE);
        assert_eq!(p1.native_sample_rate, PASS1_SAMPLE_RATE);
        assert!(
            !p1.was_resampled,
            "Opus Pass 1 must decode natively at 16 kHz without resampling"
        );
        assert_eq!(p1.channels, 2);
        assert!(p1.frames() > 5_000, "expected ~0.4s at 16 kHz");
        let rms = crate::dsp::compute_rms(&p1.interleaved);
        assert!(rms > 0.1, "decoded Opus audio must have healthy signal energy (rms={rms})");

        // Pass 2: 48 kHz stereo Opus -> rubato -> 44.1 kHz stereo.
        let p2 = decode_for_pass2(Cursor::new(ogg_bytes), Some("ogg"))
            .expect("Ogg Opus Pass 2 decode should succeed");
        assert_eq!(p2.sample_rate, PASS2_SAMPLE_RATE);
        assert_eq!(p2.native_sample_rate, 48_000);
        assert!(p2.was_resampled);
        assert_eq!(p2.channels, 2);
        assert!(p2.frames() > 14_000, "expected ~0.4s at 44.1 kHz");
    }

    #[test]
    fn rusty_aac_he_aac_v1_and_v2_report_full_44100_sample_rate_never_half_rate() {
        // Explicit HE-AAC v1 (hierarchical AOT=5 SBR, core_sf=7=22050 Hz, ch=2, ext_sf=4=44100 Hz, core AOT=2):
        // Bits: 00101 (5) | 0111 (7=22050) | 0010 (2ch) | 0100 (4=44100) | 00010 (2=AAC-LC) | 0000000000
        // Byte 0: 0010_1011 = 0x2B
        // Byte 1: 1001_0010 = 0x92
        // Byte 2: 0000_1000 = 0x08
        // Byte 3: 0000_0000 = 0x00
        let he_aac_v1_asc = [0x2Bu8, 0x92, 0x08, 0x00];
        let dec_v1 = AacDecoder::with_config_bytes(&he_aac_v1_asc)
            .expect("HE-AAC v1 AudioSpecificConfig must parse");
        let sbr_v1 = dec_v1.sbr_config().expect("SBR config must be detected");
        assert!(sbr_v1.sbr_present);
        assert_eq!(sbr_v1.core_sample_rate, 22_050);
        assert_eq!(
            dec_v1.output_sample_rate(),
            Some(44_100),
            "HE-AAC v1 must output full 44.1 kHz, NEVER half rate 22.05 kHz"
        );
        assert_eq!(dec_v1.sbr_support(), rusty_aac::sbr::SbrSupport::Full);

        // Explicit HE-AAC v2 (AOT=29 PS, core_sf=7=22050 Hz, ch=1, ext_sf=4=44100 Hz, core AOT=2):
        // Bits: 11101 (29) | 0111 (7=22050) | 0001 (1ch) | 0100 (4=44100) | 00010 (2=AAC-LC) | 0000000000
        // Byte 0: 1110_1011 = 0xEB
        // Byte 1: 1000_1010 = 0x8A
        // Byte 2: 0000_1000 = 0x08
        // Byte 3: 0000_0000 = 0x00
        let he_aac_v2_asc = [0xEBu8, 0x8A, 0x08, 0x00];
        let dec_v2 = AacDecoder::with_config_bytes(&he_aac_v2_asc)
            .expect("HE-AAC v2 AudioSpecificConfig must parse");
        let sbr_v2 = dec_v2.sbr_config().expect("SBR+PS config must be detected");
        assert!(sbr_v2.sbr_present);
        assert!(sbr_v2.ps_present);
        assert_eq!(sbr_v2.core_sample_rate, 22_050);
        assert_eq!(
            dec_v2.output_sample_rate(),
            Some(44_100),
            "HE-AAC v2 must output full 44.1 kHz, NEVER half rate 22.05 kHz"
        );
        assert_eq!(dec_v2.sbr_support(), rusty_aac::sbr::SbrSupport::Full);
    }

    #[test]
    fn end_to_end_ogg_opus_to_wav2vec2_dsp_pipeline() {
        let ogg_bytes = synthesize_ogg_opus_stereo(500, 500.0);
        let pcm = decode_for_pass1(Cursor::new(ogg_bytes), Some("ogg")).unwrap();
        assert_eq!(pcm.sample_rate, PASS1_SAMPLE_RATE);
        assert!(!pcm.was_resampled);

        let prepared = crate::dsp::prepare_for_wav2vec2(&pcm).unwrap();
        assert_eq!(prepared.mono_strategy, crate::dsp::MonoMixStrategy::MidSum);
        assert!(!prepared.windowed.windows.is_empty());
        for w in &prepared.windowed.windows {
            assert_eq!(w.samples.len(), w.expected_frames * 320 + 80);
            assert_eq!(crate::dsp::wav2vec2_output_frames(w.samples.len()), w.expected_frames);
        }
    }

    #[test]
    fn wav_skips_rubato_when_rates_match_and_resamples_only_when_different() {
        // 16 kHz mono WAV -> Pass 1 skips resampling, Pass 2 resamples + promotes to stereo.
        let wav_16k = synthesize_wav(16_000, 1, 16_000, 440.0);
        let p1 = decode_for_pass1(Cursor::new(wav_16k.clone()), Some("wav")).unwrap();
        assert_eq!(p1.sample_rate, 16_000);
        assert_eq!(p1.channels, 1);
        assert!(!p1.was_resampled);
        assert_eq!(p1.frames(), 16_000);

        let p2 = decode_for_pass2(Cursor::new(wav_16k), Some("wav")).unwrap();
        assert_eq!(p2.sample_rate, 44_100);
        assert_eq!(p2.channels, 2);
        assert!(p2.was_resampled);
        assert!((p2.duration_secs() - 1.0).abs() < 0.02);

        // 44.1 kHz stereo WAV -> Pass 2 skips resampling, Pass 1 resamples to 16 kHz stereo.
        let wav_44k = synthesize_wav(44_100, 2, 44_100, 880.0);
        let p2_direct = decode_for_pass2(Cursor::new(wav_44k.clone()), Some("wav")).unwrap();
        assert_eq!(p2_direct.sample_rate, 44_100);
        assert_eq!(p2_direct.channels, 2);
        assert!(!p2_direct.was_resampled);

        let p1_resamp = decode_for_pass1(Cursor::new(wav_44k), Some("wav")).unwrap();
        assert_eq!(p1_resamp.sample_rate, 16_000);
        assert_eq!(p1_resamp.channels, 2);
        assert!(p1_resamp.was_resampled);
        assert!((p1_resamp.duration_secs() - 1.0).abs() < 0.02);
    }

    #[test]
    fn opus_dops_mp4_big_endian_header_is_parsed_safely() {
        // Simulated Symphonia isomp4 dOps extra_data: "OpusHead" + version 0 + BE pre_skip=312.
        let mut dops = Vec::with_capacity(19);
        dops.extend_from_slice(b"OpusHead");
        dops.push(0); // MP4 dOps version 0
        dops.push(2); // stereo
        dops.extend_from_slice(&312u16.to_be_bytes());
        dops.extend_from_slice(&48_000u32.to_be_bytes());
        dops.extend_from_slice(&0i16.to_be_bytes());
        dops.push(0); // mapping family 0

        let parsed = parse_opus_extra_data(Some(&dops), 2, None).unwrap();
        assert_eq!(parsed.channels, 2);
        assert_eq!(parsed.pre_skip_48k, 312);
    }
}
