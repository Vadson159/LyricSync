//! Standalone, short-lived ONNX Runtime CPU-EP worker binary (`lyricsync-worker.exe`).
//!
//! Startup hygiene:
//! - Lowers Windows process priority to `BELOW_NORMAL_PRIORITY_CLASS` immediately on entry so
//!   Spotify audio playback never stutters on weak 2–4 core CPUs.
//! - Runs ONNX Runtime strictly on the CPU Execution Provider (`intra_op_num_threads = max(1,
//!   physical_cores - 1)`, `inter_op_num_threads = 1`, silenced `Fatal`/`Error` logging, never
//!   writes `optimized_model_filepath` or `.log` files).
//!
//! Supported modes:
//! - **IPC worker mode** (`lyricsync-worker ipc` or default with no subcommand): NDJSON over
//!   stdin/stdout with automatic 3-minute idle TTL exit returning 100% RAM to Windows.
//! - **Standalone CLI benchmark mode**:
//!   `lyricsync-worker bench --audio <file> --lyrics <txt> --model <onnx> [--demucs <onnx>] [--out <yaml>]`
//! - **Pass 2 vocal separation subcommand**:
//!   `lyricsync-worker separate --shm <Local\LyricSync_...> --model <htdemucs_ft_vocals.onnx>`

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Args, Parser, Subcommand, ValueEnum};
use lyricsync_audio::{
    DecodedPcm, PASS1_SAMPLE_RATE, decode_for_pass1, decode_for_pass2, load_local_audio,
    prepare_for_wav2vec2,
};
use lyricsync_core::{
    LrclibPublishStatus, LyricsDocument, LyricsSource, TrackMetadata, to_lrc_with_metadata,
    to_lyricsfile_yaml,
};
use lyricsync_text::{MissingDictionaryPolicy, Romanizer, RomanizerConfig};
use lyricsync_worker::aligner::{AlignerConfig, AlignerModel, DEFAULT_STAR_LOG_PROB};
use lyricsync_worker::ipc::{DEFAULT_IDLE_TTL_SECS, IpcExitReason, run_stdin_ipc_loop};
use lyricsync_worker::ort_env::OrtRuntimeConfig;
use lyricsync_worker::process::{
    current_memory_usage, default_intra_op_threads, lower_process_priority,
};
use lyricsync_worker::separate::{
    DEFAULT_DEMUCS_OVERLAP, DemucsVocalsModel, OverlapFadeWindow, SeparateConfig, run_separate_shm,
};
use lyricsync_worker::viterbi::{ViterbiConfig, align_tokenized_lyrics};

#[derive(Debug, Parser)]
#[command(
    name = "lyricsync-worker",
    version,
    about = "Short-lived ONNX Runtime CPU-EP worker for vocal separation and CTC forced alignment"
)]
struct Cli {
    /// Optional explicit path to `onnxruntime.dll` (otherwise auto-discovered).
    #[arg(long, global = true)]
    ort_dylib: Option<PathBuf>,

    /// Optional override for ONNX Runtime intra-op CPU threads (default: max(1, physical_cores - 1)).
    #[arg(long, global = true)]
    threads: Option<usize>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run in NDJSON stdin/stdout IPC worker mode (exits automatically after idle TTL).
    Ipc(IpcArgs),

    /// Standalone CLI benchmark mode for testing real songs, timing, peak RAM, and LRC/Lyricsfile output.
    Bench(Box<BenchArgs>),

    /// Pass 2 sequential vocal separation (`htdemucs-ft-vocals-onnx`) via parent-owned Windows named CreateFileMapping.
    Separate(SeparateArgs),
}

#[derive(Debug, Args)]
struct IpcArgs {
    /// Idle timeout in seconds before exiting to return 100% RAM to Windows (default: 180s = 3 min).
    #[arg(long, default_value_t = DEFAULT_IDLE_TTL_SECS)]
    idle_ttl_secs: u64,
}

#[derive(Debug, Args)]
struct BenchArgs {
    /// Path to input audio file (mp3, flac, ogg, opus, m4a, webm, wav).
    #[arg(long)]
    audio: PathBuf,

    /// Path to plain unsynchronized lyrics text file.
    #[arg(long)]
    lyrics: PathBuf,

    /// Path to `mms-300m-1130-forced-aligner-ONNX` (`model_q4.onnx` or `model.onnx`).
    #[arg(long)]
    model: PathBuf,

    /// Optional path to `htdemucs_ft_vocals.onnx` to run Pass 2 vocal separation before alignment.
    #[arg(long)]
    demucs: Option<PathBuf>,

    /// Optional output path for Lyricsfile Draft 1.0 YAML (or `.lrc` if extension is `.lrc`).
    #[arg(long)]
    out: Option<PathBuf>,

    /// Optional separate output path for standard `.lrc` file.
    #[arg(long)]
    lrc: Option<PathBuf>,

    /// Optional BCP-47 / ISO-639 language hint (e.g. `en`, `ja`, `ko`, `zh`, `ar`, `ru`).
    #[arg(long)]
    lang: Option<String>,

    /// Optional external dictionary directory (`%LOCALAPPDATA%\LyricSync\cache\dicts`).
    #[arg(long)]
    dicts_dir: Option<PathBuf>,

    /// Log-probability value for the 32nd `<star>` wildcard column (default: 0.0).
    #[arg(long, default_value_t = DEFAULT_STAR_LOG_PROB, allow_hyphen_values = true)]
    star_log_prob: f32,

    /// Optional track title metadata for Lyricsfile / LRC output.
    #[arg(long)]
    title: Option<String>,

    /// Optional artist metadata for Lyricsfile / LRC output.
    #[arg(long)]
    artist: Option<String>,

    /// Optional album metadata for Lyricsfile / LRC output.
    #[arg(long)]
    album: Option<String>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum FadeArg {
    Hann,
    Triangular,
}

impl From<FadeArg> for OverlapFadeWindow {
    fn from(value: FadeArg) -> Self {
        match value {
            FadeArg::Hann => Self::Hann,
            FadeArg::Triangular => Self::Triangular,
        }
    }
}

#[derive(Debug, Args)]
struct SeparateArgs {
    /// Parent-owned Windows named pagefile mapping (`Local\LyricSync_<pid>_<rand128>`).
    #[arg(long)]
    shm: String,

    /// Optional separate parent-owned output named mapping (otherwise uses header `out_shm_name` or writes in-place).
    #[arg(long)]
    out_shm: Option<String>,

    /// Path to `htdemucs_ft_vocals.onnx` (`fp16weights`).
    #[arg(long)]
    model: PathBuf,

    /// Chunk overlap ratio in `[0.0, 0.75]` (default: 0.25).
    #[arg(long, default_value_t = DEFAULT_DEMUCS_OVERLAP)]
    overlap: f32,

    /// Overlap-add crossfade window shape (`hann` or `triangular`).
    #[arg(long, value_enum, default_value_t = FadeArg::Hann)]
    fade: FadeArg,
}

fn build_ort_config(cli: &Cli) -> OrtRuntimeConfig {
    let intra = cli
        .threads
        .map(|t| t.max(1))
        .unwrap_or_else(default_intra_op_threads);
    OrtRuntimeConfig {
        dylib_path: cli.ort_dylib.clone(),
        intra_op_num_threads: intra,
        inter_op_num_threads: 1,
        ..OrtRuntimeConfig::default()
    }
}

fn main() -> ExitCode {
    // Lower Windows process priority to BELOW_NORMAL_PRIORITY_CLASS immediately on startup
    // so Spotify audio playback NEVER stutters on weak 2–4 core CPUs.
    let _ = lower_process_priority();

    let cli = Cli::parse();
    let ort_cfg = build_ort_config(&cli);

    match cli.command {
        None => run_ipc_command(DEFAULT_IDLE_TTL_SECS, ort_cfg),
        Some(Command::Ipc(args)) => run_ipc_command(args.idle_ttl_secs, ort_cfg),
        Some(Command::Bench(args)) => match run_bench_command(&args, &ort_cfg) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("bench error: {err}");
                ExitCode::FAILURE
            }
        },
        Some(Command::Separate(args)) => {
            let sep_cfg = SeparateConfig {
                overlap: args.overlap,
                fade_window: args.fade.into(),
            };
            match run_separate_shm(
                &args.shm,
                args.out_shm.as_deref(),
                &args.model,
                &ort_cfg,
                &sep_cfg,
            ) {
                Ok(report) => {
                    if let Ok(json) = serde_json::to_string(&report) {
                        println!("{json}");
                    }
                    // Exit immediately so Windows reclaims ~0.9 GB Demucs RAM before aligner starts.
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("separate error: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

fn run_ipc_command(idle_ttl_secs: u64, ort_cfg: OrtRuntimeConfig) -> ExitCode {
    let reason = run_stdin_ipc_loop(Duration::from_secs(idle_ttl_secs.max(1)), ort_cfg);
    // Explicitly exit the process after dropping all ONNX sessions so the detached blocking
    // stdin reader thread cannot delay RAM reclamation on idle TTL expiration.
    match reason {
        IpcExitReason::IdleTimeout
        | IpcExitReason::StdinClosed
        | IpcExitReason::ShutdownRequested => std::process::exit(0),
        IpcExitReason::IoError => std::process::exit(1),
    }
}

fn run_bench_command(args: &BenchArgs, ort_cfg: &OrtRuntimeConfig) -> Result<(), String> {
    let total_start = Instant::now();

    // 1. Read lyrics text and tokenize/romanize via `crates/text`.
    let raw_lyrics = fs::read_to_string(&args.lyrics)
        .map_err(|e| format!("failed to read lyrics {}: {e}", args.lyrics.display()))?;

    let t_tok = Instant::now();
    let romanizer = Romanizer::new(RomanizerConfig {
        dicts_dir: args.dicts_dir.clone(),
        missing_dictionary_policy: MissingDictionaryPolicy::Fallback,
        lang_hint: args.lang.clone(),
        abjad_internal_star_vowels: true,
    });
    let tokenized = romanizer
        .tokenize_lyrics(&raw_lyrics, args.lang.as_deref())
        .map_err(|e| format!("lyric tokenization failed: {e}"))?;
    let tokenize_ms = t_tok.elapsed().as_millis();

    // 2. Load audio into RAM (and optionally run Pass 2 Demucs vocal separation first).
    let t_audio = Instant::now();
    let loaded = load_local_audio(&args.audio)
        .map_err(|e| format!("failed to load audio {}: {e}", args.audio.display()))?;

    let (pcm_16k, demucs_ms, demucs_chunks) = if let Some(demucs_model_path) = args.demucs.as_deref()
    {
        let decoded_44k = decode_for_pass2(loaded.data, loaded.container_hint.as_deref())
            .map_err(|e| format!("Pass 2 decode failed: {e}"))?;
        let (left_44k, right_44k) = decoded_44k.to_stereo_planar();
        drop(decoded_44k);

        let t_demucs = Instant::now();
        let mut demucs = DemucsVocalsModel::load(demucs_model_path, ort_cfg)
            .map_err(|e| format!("failed to load Demucs model: {e}"))?;
        let (vocals_16k, chunks) = demucs
            .separate_to_16k_mono(&left_44k, &right_44k, &SeparateConfig::default())
            .map_err(|e| format!("Demucs separation failed: {e}"))?;
        // Immediately drop Demucs session & 44.1 kHz buffers before loading the aligner.
        drop(demucs);
        drop(left_44k);
        drop(right_44k);

        let elapsed = t_demucs.elapsed().as_millis();
        let pcm = DecodedPcm {
            sample_rate: PASS1_SAMPLE_RATE,
            channels: 1,
            interleaved: vocals_16k,
            native_sample_rate: PASS1_SAMPLE_RATE,
            was_resampled: true,
        };
        (pcm, Some(elapsed), chunks)
    } else {
        let decoded_16k = decode_for_pass1(loaded.data, loaded.container_hint.as_deref())
            .map_err(|e| format!("Pass 1 decode failed: {e}"))?;
        (decoded_16k, None, 0)
    };
    let audio_ms = t_audio.elapsed().as_millis();

    // 3. Wav2Vec2 DSP preparation (`slice_windows`).
    let t_dsp = Instant::now();
    let prepared =
        prepare_for_wav2vec2(&pcm_16k).map_err(|e| format!("Wav2Vec2 DSP failed: {e}"))?;
    let dsp_ms = t_dsp.elapsed().as_millis();

    // 4. Load MMS-300M ONNX aligner and infer window-by-window.
    let t_load = Instant::now();
    let mut aligner = AlignerModel::load(&args.model, ort_cfg)
        .map_err(|e| format!("failed to load aligner model: {e}"))?;
    let model_load_ms = t_load.elapsed().as_millis();

    let t_inf = Instant::now();
    let aligner_cfg = AlignerConfig {
        star_log_prob: args.star_log_prob,
        ..AlignerConfig::default()
    };
    let emissions = aligner
        .infer_track(&prepared.windowed, &aligner_cfg)
        .map_err(|e| format!("aligner inference failed: {e}"))?;
    let infer_ms = t_inf.elapsed().as_millis();

    // 5. Checkpointed exact CTC Viterbi alignment + anomaly & fallback diagnostics.
    let t_vit = Instant::now();
    let aligned = align_tokenized_lyrics(
        &emissions.logits,
        &tokenized,
        emissions.instrumental.metrics,
        emissions.instrumental.is_instrumental,
        &ViterbiConfig::default(),
    )
    .map_err(|e| format!("CTC Viterbi alignment failed: {e}"))?;
    let viterbi_ms = t_vit.elapsed().as_millis();

    let total_ms = total_start.elapsed().as_millis();
    let mem = current_memory_usage();

    // 6. Build `LyricsDocument` for `.lrc` and Lyricsfile Draft 1.0 YAML export.
    let default_title = args
        .audio
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Untitled")
        .to_owned();

    let doc = LyricsDocument {
        track: TrackMetadata {
            spotify_uri: "spotify:local:bench:bench:track:0".to_owned(),
            track_name: args.title.clone().unwrap_or(default_title),
            artist_name: args
                .artist
                .clone()
                .unwrap_or_else(|| "Unknown Artist".to_owned()),
            album_name: args.album.clone().unwrap_or_default(),
            duration_ms: aligned.audio_duration_ms,
            is_local: true,
        },
        sync_mode: aligned.sync_mode,
        source: LyricsSource::UserPasted,
        language: args.lang.clone(),
        instrumental: aligned.instrumental,
        offset_ms: 0,
        lines: aligned.lines.clone(),
        plain: tokenized.cleaned_text.clone(),
        attribution: None,
        source_label: Some("Local AI".to_owned()),
        lrclib_publish_status: LrclibPublishStatus::NotApplicable,
    };

    let lrc_text = to_lrc_with_metadata(&doc);
    let yaml_text = to_lyricsfile_yaml(&doc);

    if let Some(out_path) = args.out.as_deref() {
        let is_lrc_ext = out_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lrc"));
        let content = if is_lrc_ext { &lrc_text } else { &yaml_text };
        write_output_file(out_path, content)?;
    }
    if let Some(lrc_path) = args.lrc.as_deref() {
        write_output_file(lrc_path, &lrc_text)?;
    }

    // 7. Print concise benchmark report + `.lrc` output for immediate inspection.
    let audio_secs = aligned.audio_duration_ms as f64 / 1000.0;
    let rtf = if aligned.audio_duration_ms > 0 {
        (total_ms as f64) / (aligned.audio_duration_ms as f64)
    } else {
        0.0
    };

    println!("=== LyricSync Worker Benchmark ===");
    println!("Audio:          {} ({audio_secs:.2}s, {} frames)", args.audio.display(), aligned.total_frames);
    println!("Aligner model:  {}", args.model.display());
    println!(
        "CPU threads:    intra={} inter={}",
        ort_cfg.intra_op_num_threads, ort_cfg.inter_op_num_threads
    );
    if let Some(dms) = demucs_ms {
        println!("Demucs Pass 2:  {dms} ms ({demucs_chunks} chunks)");
    }
    println!(
        "Wall-clock:     total={total_ms} ms (audio={audio_ms} ms, tok={tokenize_ms} ms, dsp={dsp_ms} ms, load={model_load_ms} ms, infer={infer_ms} ms, viterbi={viterbi_ms} ms) | RTF={rtf:.3}x"
    );
    println!(
        "Memory:         working_set={:.1} MiB | peak_working_set={:.1} MiB",
        mem.working_set_mib(),
        mem.peak_working_set_mib()
    );
    println!(
        "Vocal check:    non_blank_ratio={:.3}, mean_entropy={:.3} nats, instrumental={}",
        aligned.vocal_metrics.non_blank_ratio,
        aligned.vocal_metrics.mean_frame_entropy,
        aligned.instrumental
    );
    println!(
        "Alignment:      mode={}, mean_word_conf={:.3}, boundary_var={:.4}, anomalies={}, recommend_pass2={}, block_auto_publish={}",
        aligned.sync_mode,
        aligned.diagnostics.mean_word_confidence,
        aligned.diagnostics.boundary_confidence_variance,
        aligned.diagnostics.anomalies.len(),
        aligned.diagnostics.recommend_pass2,
        aligned.diagnostics.block_auto_publish
    );
    if let Some(reason) = &aligned.diagnostics.fallback_reason {
        println!("Fallback:       {reason:?}");
    }
    for anomaly in &aligned.diagnostics.anomalies {
        println!("Anomaly:        {anomaly:?}");
    }
    if let Some(out_path) = args.out.as_deref() {
        println!("Written output: {}", out_path.display());
    }
    if let Some(lrc_path) = args.lrc.as_deref() {
        println!("Written LRC:    {}", lrc_path.display());
    }
    println!("\n--- LRC Output ---\n{lrc_text}");

    Ok(())
}

fn write_output_file(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create directory {}: {e}", parent.display()))?;
    }
    fs::write(path, contents)
        .map_err(|e| format!("failed to write output {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_bench_separate_and_ipc_subcommands() {
        let bench = Cli::try_parse_from([
            "lyricsync-worker",
            "bench",
            "--audio",
            "song.mp3",
            "--lyrics",
            "lyrics.txt",
            "--model",
            "model_q4.onnx",
            "--demucs",
            "htdemucs_ft_vocals.onnx",
            "--out",
            "out.yaml",
        ])
        .expect("bench CLI must parse");
        assert!(matches!(bench.command, Some(Command::Bench(_))));

        let sep = Cli::try_parse_from([
            "lyricsync-worker",
            "separate",
            "--shm",
            "Local\\LyricSync_1234_deadbeef",
            "--model",
            "htdemucs_ft_vocals.onnx",
        ])
        .expect("separate CLI must parse");
        assert!(matches!(sep.command, Some(Command::Separate(_))));

        let ipc_default = Cli::try_parse_from(["lyricsync-worker"]).expect("default ipc parses");
        assert!(ipc_default.command.is_none());

        let ipc_explicit = Cli::try_parse_from(["lyricsync-worker", "ipc", "--idle-ttl-secs", "180"])
            .expect("explicit ipc parses");
        assert!(matches!(ipc_explicit.command, Some(Command::Ipc(_))));
    }
}
