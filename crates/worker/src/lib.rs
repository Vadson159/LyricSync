//! Short-lived ONNX Runtime CPU-EP inference worker (`lyricsync-worker.exe`).
//!
//! Modules:
//! - [`process`]: Windows `BELOW_NORMAL_PRIORITY_CLASS` startup hygiene, physical core thread
//!   budgeting (`max(1, physical_cores - 1)`), and process peak RAM telemetry.
//! - [`ort_env`]: Strict CPU-Execution-Provider-only ONNX Runtime initialization (`load-dynamic`),
//!   silenced logging (`LogLevel::Fatal` / `Error`, zero log files), and purely in-memory graph
//!   optimization (never sets `optimized_model_filepath`).
//! - [`shm`]: Zero-disk Windows named pagefile shared memory (`CreateFileMappingW` /
//!   `OpenFileMappingW`) strictly scoped under `Local\LyricSync_`.
//! - [`aligner`]: Pass 1 `mms-300m-1130-forced-aligner-ONNX` (`model_q4.onnx` & `model.onnx`)
//!   windowed inference, `log_softmax` + 32nd `<star>` column stitching, and logit-only
//!   instrumental detection.
//! - [`viterbi`]: Pure-Rust checkpointed exact CTC Viterbi (`K = 250` frames, `< 20 MB` RAM for
//!   10-minute rap tracks), `<star>` wildcard boundaries, structural anomaly detection, and
//!   automatic `SyncMode::LineSynced` fallback on high word-boundary confidence variance.
//! - [`separate`]: Pass 2 sequential `htdemucs-ft-vocals-onnx` (`[1, 2, 343980]` overlap-add,
//!   row-3 vocals only, 44.1 kHz -> 16 kHz mono downsampling) over parent-owned named shared memory.
//! - [`ipc`]: NDJSON stdin/stdout worker mode with automatic 3-minute idle TTL exit.

pub mod aligner;
pub mod ipc;
pub mod ort_env;
pub mod process;
pub mod separate;
pub mod shm;
pub mod viterbi;
