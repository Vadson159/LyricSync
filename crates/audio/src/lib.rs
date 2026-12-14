//! Pure-Rust audio acquisition cascade, zero-`ffmpeg` decoding, resampling, and `Wav2Vec2` DSP
//! preparation for LyricSync.
//!
//! Modules:
//! - [`download`]: Unpacked `--onedir` `yt-dlp` invocation, `QuickJS-NG` detection, SoundCloud /
//!   Bandcamp / YouTube Music `±1.5s` source cascade, in-RAM HLS `.m3u8` assembler, hard 25 MiB
//!   `Read::take` RAM cap, and local audio loader.
//! - [`decode`]: `symphonia` 0.6 container demuxing (without `symphonia-codec-aac`), `rusty-opus`
//!   native 16 kHz / 48 kHz Opus decoding, `rusty_aac` AAC / HE-AAC v1/v2 SBR+PS decoding, and
//!   `rubato` resampling only when `decoded_rate != target_rate`.
//! - [`dsp`]: Phase-safe vocal-band (`150–4000 Hz`) stereo-to-mono, `-45 dBFS` noise-gated RMS
//!   leveling, global `Wav2Vec2FeatureExtractor` normalization (`std >= 0.01`), and zero-drift
//!   `N * 320 + 80` window slicing + logit stitching.

pub mod decode;
pub mod download;
pub mod dsp;

pub use decode::{
    DecodeError, DecodedPcm, MAX_DECODE_DURATION_SECS, OPUS_NATIVE_RATES, PASS1_SAMPLE_RATE,
    PASS2_SAMPLE_RATE, choose_opus_decode_rate, decode_for_pass1, decode_for_pass2,
    decode_to_target, is_standalone_adts, probe_duration_secs, resample_interleaved,
};
pub use download::{
    AudioDownloader, AudioDownloaderConfig, AudioSource, AudioStreamKind,
    DEFAULT_BANDCAMP_SEARCH_URL, DEFAULT_HTTP_TIMEOUT, DEFAULT_YT_DLP_TIMEOUT, DownloadError,
    DownloadedAudio, ExternalToolPaths, HlsPlaylist, HlsSegment, HlsVariant, MAX_AUDIO_BYTES,
    MAX_AUDIO_DURATION_SECS, MAX_DURATION_DELTA_SECS, MAX_HLS_MANIFEST_BYTES,
    PYTHON_NO_BYTECODE_ENV, SelectedCandidate, SelectedFormat, YT_DLP_BASE_FLAGS, YtDlpEntry,
    YtDlpFormat, append_hls_segment_in_ram, build_yt_dlp_base_args, classify_format,
    configure_yt_dlp_command, evaluate_candidate, extract_bandcamp_track_urls,
    is_youtube_music_art_track, load_local_audio, load_local_audio_with_limits, parse_hls_playlist,
    parse_yt_dlp_json_lines, read_bounded_to_cursor, select_best_candidate, select_best_format,
    sniff_container_hint, strip_leading_id3v2,
};
pub use dsp::{
    AudioWindow, DEFAULT_LEVEL_STRENGTH, DEFAULT_MAX_BOOST_DB, DEFAULT_MAX_CUT_DB,
    DEFAULT_PHASE_CORRELATION_THRESHOLD, DEFAULT_TARGET_RMS_DBFS, DspError, FULL_WINDOW_FRAMES,
    FULL_WINDOW_KEEP_END_FRAME, FULL_WINDOW_SAMPLES, MonoMixReport, MonoMixStrategy,
    NOISE_GATE_DBFS, NOISE_GATE_KNEE_DB, NormalizationStats, NormalizedAudio, PreparedWav2Vec2,
    RmsLevelConfig, StitchedLogits, VOCAL_BAND_HIGH_HZ, VOCAL_BAND_LOW_HZ, VocalBandAnalysis,
    WAV2VEC2_CNN_OVERHEAD, WAV2VEC2_CNN_STRIDE, WAV2VEC2_FRAME_MS, WAV2VEC2_MIN_STD,
    WAV2VEC2_NORM_EPS, WAV2VEC2_POS_CONV_KERNEL, WAV2VEC2_SAMPLE_RATE, WINDOW_CONTEXT_FRAMES,
    WINDOW_CONTEXT_SAMPLES, WINDOW_CORE_FRAMES, WINDOW_CORE_SAMPLES, WINDOW_KEEP_START_FRAME,
    WindowedTrack, analyze_vocal_band, compute_rms, noise_gated_rms_level,
    noise_gated_rms_level_with_config, normalize_wav2vec2, phase_safe_interleaved_to_mono,
    phase_safe_stereo_to_mono, phase_safe_stereo_to_mono_with_threshold, prepare_for_wav2vec2,
    rms_to_dbfs, slice_windows, stitch_logits, wav2vec2_output_frames,
    wav2vec2_samples_for_frames,
};
