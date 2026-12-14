//! Newline-delimited JSON (NDJSON) stdin/stdout IPC worker mode with a 3-minute idle TTL.
//!
//! Spawned by `lyricsync-agent`:
//! - Keeps the loaded `mms-300m-1130-forced-aligner-ONNX` session warm across consecutive tracks
//!   to amortize model load time.
//! - Automatically exits with code `0` after [`DEFAULT_IDLE_TTL_SECS`] (180 seconds = 3 minutes)
//!   of inactivity (or immediately when stdin closes) so Windows reclaims 100% of ONNX Runtime RAM.
//! - Zero sockets, zero temp files, zero `.log` files.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use lyricsync_audio::{
    DecodedPcm, PASS1_SAMPLE_RATE, decode_for_pass1, load_local_audio, prepare_for_wav2vec2,
};
use lyricsync_text::{MissingDictionaryPolicy, Romanizer, RomanizerConfig};
use serde::{Deserialize, Serialize};

use crate::aligner::{AlignerConfig, AlignerModel, DEFAULT_STAR_LOG_PROB};
use crate::ort_env::OrtRuntimeConfig;
use crate::process::{ProcessMemoryUsage, current_memory_usage};
use crate::shm::{NamedShm, ShmAccess, ShmPcmLayout};
use crate::viterbi::{AlignmentOutput, ViterbiConfig, align_tokenized_lyrics};

/// Default worker idle timeout: 3 minutes (`180` seconds) before exiting to return 100% RAM to Windows.
pub const DEFAULT_IDLE_TTL_SECS: u64 = 180;

/// Inbound NDJSON command sent by `lyricsync-agent` over worker `stdin`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum WorkerRequest {
    Ping {
        #[serde(default)]
        id: Option<String>,
    },
    AlignShm {
        #[serde(default)]
        id: Option<String>,
        shm_name: String,
        model_path: PathBuf,
        lyrics: String,
        #[serde(default)]
        lang_hint: Option<String>,
        #[serde(default)]
        dicts_dir: Option<PathBuf>,
        #[serde(default)]
        star_log_prob: Option<f32>,
        #[serde(default)]
        ignore_instrumental: bool,
    },
    AlignFile {
        #[serde(default)]
        id: Option<String>,
        audio_path: PathBuf,
        model_path: PathBuf,
        lyrics: String,
        #[serde(default)]
        lang_hint: Option<String>,
        #[serde(default)]
        dicts_dir: Option<PathBuf>,
        #[serde(default)]
        star_log_prob: Option<f32>,
        #[serde(default)]
        ignore_instrumental: bool,
    },
    UnloadModel {
        #[serde(default)]
        id: Option<String>,
    },
    Shutdown {
        #[serde(default)]
        id: Option<String>,
    },
}

/// Per-stage wall-clock timing breakdown (milliseconds) returned in IPC alignment responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlignTimingMs {
    pub load_audio_ms: u64,
    pub tokenize_ms: u64,
    pub dsp_ms: u64,
    pub model_load_ms: u64,
    pub inference_ms: u64,
    pub viterbi_ms: u64,
    pub total_ms: u64,
}

/// Outbound NDJSON reply written by `lyricsync-worker` to `stdout`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkerResponse {
    Pong {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        pid: u32,
        idle_ttl_secs: u64,
        intra_op_threads: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        loaded_model: Option<PathBuf>,
        memory: ProcessMemoryUsage,
    },
    Aligned {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        output: AlignmentOutput,
        timing_ms: AlignTimingMs,
        memory: ProcessMemoryUsage,
    },
    Ok {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    Error {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        message: String,
    },
}

/// Why the IPC worker loop terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcExitReason {
    IdleTimeout,
    StdinClosed,
    ShutdownRequested,
    IoError,
}

/// Spawns a lightweight blocking reader thread feeding stdin lines into an `mpsc::Receiver`,
/// allowing deterministic `recv_timeout(idle_ttl)` on Windows without busy polling.
pub fn run_stdin_ipc_loop(idle_ttl: Duration, ort_cfg: OrtRuntimeConfig) -> IpcExitReason {
    let (tx, rx) = mpsc::channel::<io::Result<String>>();

    // Detached stdin reader thread; `main()` exits immediately once the IPC loop returns so
    // Windows reclaims the process even while stdin is blocked on a parent pipe.
    let _ = thread::Builder::new()
        .name("ipc-stdin-reader".to_owned())
        .spawn(move || {
            let stdin = io::stdin();
            let mut handle = stdin.lock();
            let mut line = String::new();
            loop {
                line.clear();
                match handle.read_line(&mut line) {
                    Ok(0) => break, // EOF (parent closed stdin)
                    Ok(_) => {
                        if tx.send(Ok(line.clone())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        break;
                    }
                }
            }
        });

    let stdout = io::stdout();
    let mut out_lock = stdout.lock();
    run_ipc_channel_loop(&rx, &mut out_lock, idle_ttl, &ort_cfg)
}

/// Core testable IPC loop driven by an `mpsc::Receiver` of NDJSON request lines.
pub fn run_ipc_channel_loop<W: Write>(
    rx: &Receiver<io::Result<String>>,
    writer: &mut W,
    idle_ttl: Duration,
    ort_cfg: &OrtRuntimeConfig,
) -> IpcExitReason {
    let mut cached_model: Option<AlignerModel> = None;

    loop {
        match rx.recv_timeout(idle_ttl) {
            Ok(Ok(raw_line)) => {
                let trimmed = raw_line.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let req: WorkerRequest = match serde_json::from_str(trimmed) {
                    Ok(r) => r,
                    Err(err) => {
                        let resp = WorkerResponse::Error {
                            id: None,
                            message: format!("invalid JSON request: {err}"),
                        };
                        if write_ndjson_line(writer, &resp).is_err() {
                            return IpcExitReason::IoError;
                        }
                        continue;
                    }
                };

                let is_shutdown = matches!(req, WorkerRequest::Shutdown { .. });
                let resp = handle_request(req, &mut cached_model, idle_ttl, ort_cfg);
                if write_ndjson_line(writer, &resp).is_err() {
                    return IpcExitReason::IoError;
                }
                if is_shutdown {
                    drop(cached_model);
                    return IpcExitReason::ShutdownRequested;
                }
            }
            Ok(Err(_io_err)) => {
                drop(cached_model);
                return IpcExitReason::IoError;
            }
            Err(RecvTimeoutError::Timeout) => {
                // Idle TTL elapsed: drop ONNX session immediately and exit so Windows reclaims 100% RAM.
                drop(cached_model);
                return IpcExitReason::IdleTimeout;
            }
            Err(RecvTimeoutError::Disconnected) => {
                drop(cached_model);
                return IpcExitReason::StdinClosed;
            }
        }
    }
}

fn write_ndjson_line<W: Write>(writer: &mut W, resp: &WorkerResponse) -> io::Result<()> {
    let line = serde_json::to_string(resp)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn handle_request(
    req: WorkerRequest,
    cached_model: &mut Option<AlignerModel>,
    idle_ttl: Duration,
    ort_cfg: &OrtRuntimeConfig,
) -> WorkerResponse {
    match req {
        WorkerRequest::Ping { id } => WorkerResponse::Pong {
            id,
            pid: std::process::id(),
            idle_ttl_secs: idle_ttl.as_secs(),
            intra_op_threads: ort_cfg.intra_op_num_threads,
            loaded_model: cached_model.as_ref().map(|m| m.model_path().to_path_buf()),
            memory: current_memory_usage(),
        },
        WorkerRequest::UnloadModel { id } => {
            *cached_model = None;
            WorkerResponse::Ok { id }
        }
        WorkerRequest::Shutdown { id } => {
            *cached_model = None;
            WorkerResponse::Ok { id }
        }
        WorkerRequest::AlignShm {
            id,
            shm_name,
            model_path,
            lyrics,
            lang_hint,
            dicts_dir,
            star_log_prob,
            ignore_instrumental,
        } => {
            let total_start = Instant::now();
            let t_audio = Instant::now();
            let pcm = match read_pass1_pcm_from_shm(&shm_name) {
                Ok(p) => p,
                Err(msg) => return WorkerResponse::Error { id, message: msg },
            };
            let load_audio_ms = t_audio.elapsed().as_millis() as u64;

            run_alignment_pipeline(
                id,
                &pcm,
                &model_path,
                &lyrics,
                lang_hint.as_deref(),
                dicts_dir.as_deref(),
                star_log_prob.unwrap_or(DEFAULT_STAR_LOG_PROB),
                ignore_instrumental,
                load_audio_ms,
                total_start,
                cached_model,
                ort_cfg,
            )
        }
        WorkerRequest::AlignFile {
            id,
            audio_path,
            model_path,
            lyrics,
            lang_hint,
            dicts_dir,
            star_log_prob,
            ignore_instrumental,
        } => {
            let total_start = Instant::now();
            let t_audio = Instant::now();
            let pcm = match load_and_decode_pass1_file(&audio_path) {
                Ok(p) => p,
                Err(msg) => return WorkerResponse::Error { id, message: msg },
            };
            let load_audio_ms = t_audio.elapsed().as_millis() as u64;

            run_alignment_pipeline(
                id,
                &pcm,
                &model_path,
                &lyrics,
                lang_hint.as_deref(),
                dicts_dir.as_deref(),
                star_log_prob.unwrap_or(DEFAULT_STAR_LOG_PROB),
                ignore_instrumental,
                load_audio_ms,
                total_start,
                cached_model,
                ort_cfg,
            )
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_alignment_pipeline(
    id: Option<String>,
    pcm: &DecodedPcm,
    model_path: &Path,
    lyrics: &str,
    lang_hint: Option<&str>,
    dicts_dir: Option<&Path>,
    star_log_prob: f32,
    ignore_instrumental: bool,
    load_audio_ms: u64,
    total_start: Instant,
    cached_model: &mut Option<AlignerModel>,
    ort_cfg: &OrtRuntimeConfig,
) -> WorkerResponse {
    // 1. Tokenize & romanize lyrics via `crates/text`.
    let t_tok = Instant::now();
    let romanizer = Romanizer::new(RomanizerConfig {
        dicts_dir: dicts_dir.map(Path::to_path_buf),
        missing_dictionary_policy: MissingDictionaryPolicy::Fallback,
        lang_hint: lang_hint.map(ToOwned::to_owned),
        abjad_internal_star_vowels: true,
    });
    let tokenized = match romanizer.tokenize_lyrics(lyrics, lang_hint) {
        Ok(t) => t,
        Err(e) => {
            return WorkerResponse::Error {
                id,
                message: format!("lyric tokenization failed: {e}"),
            };
        }
    };
    let tokenize_ms = t_tok.elapsed().as_millis() as u64;

    // 2. Wav2Vec2 DSP preparation (`slice_windows`).
    let t_dsp = Instant::now();
    let prepared = match prepare_for_wav2vec2(pcm) {
        Ok(p) => p,
        Err(e) => {
            return WorkerResponse::Error {
                id,
                message: format!("DSP preparation failed: {e}"),
            };
        }
    };
    let dsp_ms = t_dsp.elapsed().as_millis() as u64;

    // 3. Load or reuse cached aligner model (drop old model first if switching variants).
    let t_load = Instant::now();
    let needs_reload = cached_model
        .as_ref()
        .is_none_or(|m| m.model_path() != model_path);
    if needs_reload {
        *cached_model = None;
        match AlignerModel::load(model_path, ort_cfg) {
            Ok(model) => *cached_model = Some(model),
            Err(e) => {
                return WorkerResponse::Error {
                    id,
                    message: format!("failed to load aligner model: {e}"),
                };
            }
        }
    }
    let model_load_ms = t_load.elapsed().as_millis() as u64;

    // 4. Window-by-window ONNX inference + log_softmax + `<star>` + instrumental check.
    let t_inf = Instant::now();
    let aligner_cfg = AlignerConfig {
        star_log_prob,
        ..AlignerConfig::default()
    };
    let model = cached_model.as_mut().expect("model loaded above");
    let emissions = match model.infer_track(&prepared.windowed, &aligner_cfg) {
        Ok(em) => em,
        Err(e) => {
            return WorkerResponse::Error {
                id,
                message: format!("aligner inference failed: {e}"),
            };
        }
    };
    let inference_ms = t_inf.elapsed().as_millis() as u64;

    // 5. Checkpointed exact CTC Viterbi + anomaly detection + LineSynced fallback.
    // Never trigger the CTC entropy instrumental detector when verified lyrics text is present
    // and non-empty (or when the user explicitly overrode with `ignore_instrumental: true`).
    let has_verified_lyrics = !lyrics.trim().is_empty() && !tokenized.lines.is_empty();
    let acoustic_instrumental = if has_verified_lyrics || ignore_instrumental {
        false
    } else {
        emissions.instrumental.is_instrumental
    };
    let t_vit = Instant::now();
    let output = match align_tokenized_lyrics(
        &emissions.logits,
        &tokenized,
        emissions.instrumental.metrics,
        acoustic_instrumental,
        &ViterbiConfig::default(),
    ) {
        Ok(out) => out,
        Err(e) => {
            return WorkerResponse::Error {
                id,
                message: format!("CTC Viterbi alignment failed: {e}"),
            };
        }
    };
    let viterbi_ms = t_vit.elapsed().as_millis() as u64;
    let total_ms = total_start.elapsed().as_millis() as u64;

    WorkerResponse::Aligned {
        id,
        output,
        timing_ms: AlignTimingMs {
            load_audio_ms,
            tokenize_ms,
            dsp_ms,
            model_load_ms,
            inference_ms,
            viterbi_ms,
            total_ms,
        },
        memory: current_memory_usage(),
    }
}

fn read_pass1_pcm_from_shm(shm_name: &str) -> Result<DecodedPcm, String> {
    let shm = NamedShm::open(shm_name, ShmAccess::ReadOnly)
        .map_err(|e| format!("failed to open shared memory {shm_name:?}: {e}"))?;
    let payload = shm
        .read_pcm()
        .map_err(|e| format!("failed to read PCM from shared memory {shm_name:?}: {e}"))?;
    drop(shm);

    if payload.header.sample_rate != PASS1_SAMPLE_RATE {
        return Err(format!(
            "align_shm expects 16000 Hz PCM, got {} Hz",
            payload.header.sample_rate
        ));
    }

    let channels = u16::try_from(payload.header.channels)
        .map_err(|_| format!("invalid channel count {}", payload.header.channels))?;
    if channels != 1 && channels != 2 {
        return Err(format!("align_shm expects 1 or 2 channels, got {channels}"));
    }

    let interleaved = if channels == 2 && payload.header.layout == ShmPcmLayout::Planar {
        let frames = payload.header.num_frames as usize;
        let mut out = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            out.push(payload.samples[i]);
            out.push(payload.samples[frames + i]);
        }
        out
    } else {
        payload.samples
    };

    Ok(DecodedPcm {
        sample_rate: PASS1_SAMPLE_RATE,
        channels,
        interleaved,
        native_sample_rate: PASS1_SAMPLE_RATE,
        was_resampled: false,
    })
}

fn load_and_decode_pass1_file(audio_path: &Path) -> Result<DecodedPcm, String> {
    let loaded = load_local_audio(audio_path)
        .map_err(|e| format!("failed to load audio {}: {e}", audio_path.display()))?;
    decode_for_pass1(loaded.data, loaded.container_hint.as_deref())
        .map_err(|e| format!("failed to decode audio {}: {e}", audio_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_loop_exits_automatically_on_idle_ttl() {
        let (_tx, rx) = mpsc::channel::<io::Result<String>>();
        let mut out = Vec::new();
        let start = Instant::now();
        let reason = run_ipc_channel_loop(
            &rx,
            &mut out,
            Duration::from_millis(60),
            &OrtRuntimeConfig::default(),
        );
        assert_eq!(reason, IpcExitReason::IdleTimeout);
        assert!(start.elapsed() >= Duration::from_millis(50));
        assert!(out.is_empty());
    }

    #[test]
    fn ipc_loop_handles_ping_and_shutdown_ndjson() {
        let (tx, rx) = mpsc::channel::<io::Result<String>>();
        tx.send(Ok(r#"{"op":"ping","id":"req-1"}"#.to_owned() + "\n"))
            .unwrap();
        tx.send(Ok(r#"{"op":"shutdown","id":"req-2"}"#.to_owned() + "\n"))
            .unwrap();

        let mut out = Vec::new();
        let reason = run_ipc_channel_loop(
            &rx,
            &mut out,
            Duration::from_secs(5),
            &OrtRuntimeConfig::default(),
        );
        assert_eq!(reason, IpcExitReason::ShutdownRequested);

        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);

        let pong: WorkerResponse = serde_json::from_str(lines[0]).unwrap();
        match pong {
            WorkerResponse::Pong {
                id,
                pid,
                idle_ttl_secs,
                intra_op_threads,
                loaded_model,
                ..
            } => {
                assert_eq!(id.as_deref(), Some("req-1"));
                assert_eq!(pid, std::process::id());
                assert_eq!(idle_ttl_secs, 5);
                assert!(intra_op_threads >= 1);
                assert!(loaded_model.is_none());
            }
            other => panic!("expected Pong, got {other:?}"),
        }

        let shut: WorkerResponse = serde_json::from_str(lines[1]).unwrap();
        assert!(matches!(shut, WorkerResponse::Ok { id: Some(ref s) } if s == "req-2"));
    }
}
