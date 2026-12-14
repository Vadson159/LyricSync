//! Strict CPU-Execution-Provider-only ONNX Runtime initialization and session builder.
//!
//! Invariants enforced across all `lyricsync-worker` inference sessions:
//! - **CPU Execution Provider ONLY**: zero CUDA, zero DirectML, zero GPU runtime bloat.
//! - **Bounded CPU thread budget**:
//!   - `intra_op_num_threads = max(1, physical_cores - 1)`
//!   - `inter_op_num_threads = 1` (sequential graph execution mode)
//! - **Silenced logging (`LogLevel::Fatal`)**: custom no-op logger + `Fatal` severity level so
//!   zero `.log` files are ever created and zero stderr/stdout noise interferes with IPC.
//! - **In-memory graph optimization only**: `optimized_model_filepath` is NEVER set so disk usage
//!   never doubles by writing duplicate `.ort`/`.onnx` files.
//! - **Dynamic DLL loading**: resolves `onnxruntime.dll` from an explicit override, `ORT_DYLIB_PATH`,
//!   the worker executable's directory, `%LOCALAPPDATA%\LyricSync\bin\onnxruntime.dll`, or the
//!   standard OS library search path.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use lyricsync_core::RuntimePaths;
use ort::environment::Environment;
use ort::logging::{LogLevel, LoggerFunction};
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use thiserror::Error;

use crate::process::default_intra_op_threads;

/// Default ONNX Runtime shared library filename on Windows.
#[cfg(windows)]
pub const ORT_DYLIB_FILENAME: &str = "onnxruntime.dll";

/// Default ONNX Runtime shared library filename on macOS.
#[cfg(target_os = "macos")]
pub const ORT_DYLIB_FILENAME: &str = "libonnxruntime.dylib";

/// Default ONNX Runtime shared library filename on Linux / other Unix.
#[cfg(all(not(windows), not(target_os = "macos")))]
pub const ORT_DYLIB_FILENAME: &str = "libonnxruntime.so";

/// Configuration for creating low-resource CPU-EP ONNX Runtime sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrtRuntimeConfig {
    /// Explicit path to `onnxruntime.dll` (optional; falls back to env / exe dir / `%LOCALAPPDATA%\LyricSync\bin`).
    pub dylib_path: Option<PathBuf>,
    /// Intra-op thread budget (`max(1, physical_cores - 1)`).
    pub intra_op_num_threads: usize,
    /// Inter-op thread budget (strictly `1`).
    pub inter_op_num_threads: usize,
    /// ORT logging severity ceiling (default: `LogLevel::Fatal` to stay completely silent).
    pub log_level: LogLevel,
}

impl Default for OrtRuntimeConfig {
    fn default() -> Self {
        Self {
            dylib_path: None,
            intra_op_num_threads: default_intra_op_threads(),
            inter_op_num_threads: 1,
            log_level: LogLevel::Fatal,
        }
    }
}

/// Errors encountered while initializing ONNX Runtime or loading a model session.
#[derive(Debug, Error)]
pub enum OrtInitError {
    #[error("failed to load ONNX Runtime library from {path}: {source}")]
    LoadDynamic {
        path: PathBuf,
        #[source]
        source: ort::LoadDynamicError,
    },

    #[error("ONNX Runtime error: {0}")]
    Ort(#[from] ort::Error),

    #[error("ONNX model file does not exist: {0}")]
    ModelNotFound(PathBuf),
}

static ORT_ENV: OnceLock<Environment> = OnceLock::new();

fn silent_ort_logger() -> LoggerFunction {
    Arc::new(|_level, _category, _id, _location, _message| {
        // Intentionally silent: zero log files and zero stdout/stderr pollution.
    })
}

/// Resolves the `onnxruntime.dll` path in priority order:
/// 1. Explicit caller override (`config.dylib_path`)
/// 2. `ORT_DYLIB_PATH` environment variable
/// 3. Alongside the running `lyricsync-worker.exe`
/// 4. `%LOCALAPPDATA%\LyricSync\bin\onnxruntime.dll`
/// 5. Bare filename `"onnxruntime.dll"` (standard OS DLL search path)
#[must_use]
pub fn resolve_ort_dylib_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit
        && !path.as_os_str().is_empty()
    {
        return path.to_path_buf();
    }

    if let Some(env_path) = std::env::var_os("ORT_DYLIB_PATH")
        && !env_path.is_empty()
    {
        return PathBuf::from(env_path);
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(ORT_DYLIB_FILENAME);
        if sibling.is_file() {
            return sibling;
        }
    }

    if let Ok(paths) = RuntimePaths::resolve() {
        let managed = paths.bin_dir().join(ORT_DYLIB_FILENAME);
        if managed.is_file() {
            return managed;
        }
    }

    PathBuf::from(ORT_DYLIB_FILENAME)
}

/// Initializes (or returns the already-initialized) process-global CPU-EP-only ONNX Runtime
/// [`Environment`].
pub fn init_ort_environment(config: &OrtRuntimeConfig) -> Result<&'static Environment, OrtInitError> {
    if let Some(env) = ORT_ENV.get() {
        return Ok(env);
    }

    let dylib_path = resolve_ort_dylib_path(config.dylib_path.as_deref());
    let env = ort::init_from(&dylib_path)
        .map_err(|source| OrtInitError::LoadDynamic {
            path: dylib_path.clone(),
            source,
        })?
        .with_name("lyricsync-worker")
        .with_telemetry(false)
        .with_logger(silent_ort_logger())
        .with_execution_providers([ort::ep::CPU::default().with_arena_allocator(true).build()])
        .build()?;

    // Enforce Fatal/Error severity immediately so ORT skips formatting verbose/info/warning logs.
    let effective_level = clamp_silent_log_level(config.log_level);
    env.set_log_level(effective_level);

    let _ = ORT_ENV.set(env);
    Ok(ORT_ENV.get().expect("ORT_ENV was just initialized"))
}

/// Ensures ORT logging is always at least as quiet as `LogLevel::Error` (`Error` or `Fatal`).
#[must_use]
pub const fn clamp_silent_log_level(level: LogLevel) -> LogLevel {
    match level {
        LogLevel::Fatal => LogLevel::Fatal,
        LogLevel::Error | LogLevel::Warning | LogLevel::Info | LogLevel::Verbose => LogLevel::Error,
    }
}

/// Creates a strictly CPU-EP-only ONNX Runtime [`Session`] from `model_path`.
///
/// Guarantees:
/// - CPU Execution Provider ONLY (no CUDA, no DirectML).
/// - `intra_op_num_threads = max(1, config.intra_op_num_threads)` (default `max(1, physical_cores - 1)`).
/// - `inter_op_num_threads = 1` with sequential execution mode.
/// - Silenced logging (`LogLevel::Fatal` / `Error`, custom no-op logger, zero log files).
/// - In-memory graph optimization ONLY — NEVER calls `with_optimized_model_path`.
pub fn create_cpu_session(
    model_path: &Path,
    config: &OrtRuntimeConfig,
) -> Result<Session, OrtInitError> {
    if !model_path.is_file() {
        return Err(OrtInitError::ModelNotFound(model_path.to_path_buf()));
    }

    let env = init_ort_environment(config)?;
    let intra_threads = config.intra_op_num_threads.max(1);
    let inter_threads = config.inter_op_num_threads.max(1);
    let log_level = clamp_silent_log_level(config.log_level);

    // IMPORTANT: Do NOT call `.with_optimized_model_path(...)` anywhere — graph optimization
    // runs strictly in memory so we never duplicate large `.onnx` models on disk.
    let session = (|| -> ort::Result<Session> {
        Session::builder(env)?
            .with_execution_providers([ort::ep::CPU::default().with_arena_allocator(true).build()])?
            .with_optimization_level(GraphOptimizationLevel::All)?
            .with_intra_threads(intra_threads)?
            .with_inter_threads(inter_threads)?
            .with_parallel_execution(false)?
            .with_log_level(log_level)?
            .with_logger(silent_ort_logger())?
            .commit_from_file(model_path)
    })()?;

    Ok(session)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ort_config_enforces_low_resource_thread_and_log_invariants() {
        let cfg = OrtRuntimeConfig::default();
        assert_eq!(cfg.inter_op_num_threads, 1);
        assert!(cfg.intra_op_num_threads >= 1);
        assert_eq!(cfg.log_level, LogLevel::Fatal);
        assert_eq!(clamp_silent_log_level(LogLevel::Verbose), LogLevel::Error);
        assert_eq!(clamp_silent_log_level(LogLevel::Info), LogLevel::Error);
        assert_eq!(clamp_silent_log_level(LogLevel::Warning), LogLevel::Error);
        assert_eq!(clamp_silent_log_level(LogLevel::Error), LogLevel::Error);
        assert_eq!(clamp_silent_log_level(LogLevel::Fatal), LogLevel::Fatal);
    }

    #[test]
    fn resolve_ort_dylib_prefers_explicit_path() {
        let explicit = PathBuf::from("C:\\custom\\onnxruntime.dll");
        assert_eq!(resolve_ort_dylib_path(Some(&explicit)), explicit);
    }
}
