//! Low-resource Windows process hygiene, physical CPU core budgeting, and memory metrics.
//!
//! Ensures `lyricsync-worker.exe` never starves Spotify desktop audio playback even on weak
//! 2–4 core CPUs by lowering its Windows priority class to `BELOW_NORMAL_PRIORITY_CLASS`
//! immediately on startup and capping ONNX Runtime intra-op threads to `max(1, physical_cores - 1)`.

use std::io;

use serde::{Deserialize, Serialize};

/// Process memory snapshot (in bytes) reported by `bench` mode and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProcessMemoryUsage {
    /// Current working set (resident RAM) in bytes.
    pub working_set_bytes: u64,
    /// Peak working set (peak resident RAM over process lifetime) in bytes.
    pub peak_working_set_bytes: u64,
    /// Private committed pagefile usage in bytes.
    pub pagefile_bytes: u64,
    /// Peak private committed pagefile usage in bytes.
    pub peak_pagefile_bytes: u64,
}

impl ProcessMemoryUsage {
    /// Peak working set in MiB.
    #[must_use]
    pub fn peak_working_set_mib(&self) -> f64 {
        self.peak_working_set_bytes as f64 / (1024.0 * 1024.0)
    }

    /// Current working set in MiB.
    #[must_use]
    pub fn working_set_mib(&self) -> f64 {
        self.working_set_bytes as f64 / (1024.0 * 1024.0)
    }
}

/// Lowers the current process priority to Windows `BELOW_NORMAL_PRIORITY_CLASS` so Spotify
/// audio rendering and foreground apps never stutter on weak 2–4 core CPUs.
///
/// On non-Windows targets this is a safe no-op returning `Ok(())`.
pub fn lower_process_priority() -> io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass,
        };

        // SAFETY: `GetCurrentProcess()` returns the pseudo-handle for the current process,
        // and `SetPriorityClass` takes a valid priority class constant.
        let ok = unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        Ok(())
    }
}

/// Returns `true` on Windows if the current process is running at `BELOW_NORMAL_PRIORITY_CLASS`
/// (or lower, i.e., `IDLE_PRIORITY_CLASS`).
#[cfg(windows)]
#[must_use]
pub fn is_below_normal_priority() -> bool {
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetPriorityClass, IDLE_PRIORITY_CLASS,
    };

    // SAFETY: `GetCurrentProcess()` is always valid for the current process.
    let class = unsafe { GetPriorityClass(GetCurrentProcess()) };
    class == BELOW_NORMAL_PRIORITY_CLASS || class == IDLE_PRIORITY_CLASS
}

/// Returns the number of physical CPU cores on this machine (minimum `1`).
#[must_use]
pub fn physical_core_count() -> usize {
    num_cpus::get_physical().max(1)
}

/// Computes the safe ONNX Runtime CPU-EP intra-op thread budget: `max(1, physical_cores - 1)`.
///
/// Always leaves at least one physical core uncontended for Spotify audio playback and the OS.
#[must_use]
pub const fn compute_intra_op_threads(physical_cores: usize) -> usize {
    if physical_cores <= 1 {
        1
    } else {
        physical_cores - 1
    }
}

/// Computes the default intra-op thread count for the current host CPU.
#[must_use]
pub fn default_intra_op_threads() -> usize {
    compute_intra_op_threads(physical_core_count())
}

/// Queries current and peak resident RAM usage of this process.
#[must_use]
pub fn current_memory_usage() -> ProcessMemoryUsage {
    #[cfg(windows)]
    {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::System::ProcessStatus::{
            GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;

        // SAFETY: `PROCESS_MEMORY_COUNTERS` is a plain C struct initialized with `cb` set to its size.
        unsafe {
            let mut counters: PROCESS_MEMORY_COUNTERS = zeroed();
            counters.cb = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            let ok = GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb);
            if ok != 0 {
                return ProcessMemoryUsage {
                    working_set_bytes: counters.WorkingSetSize as u64,
                    peak_working_set_bytes: counters.PeakWorkingSetSize as u64,
                    pagefile_bytes: counters.PagefileUsage as u64,
                    peak_pagefile_bytes: counters.PeakPagefileUsage as u64,
                };
            }
        }
        ProcessMemoryUsage::default()
    }

    #[cfg(not(windows))]
    {
        ProcessMemoryUsage::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intra_op_thread_budget_leaves_one_physical_core_free() {
        assert_eq!(compute_intra_op_threads(0), 1);
        assert_eq!(compute_intra_op_threads(1), 1);
        assert_eq!(compute_intra_op_threads(2), 1);
        assert_eq!(compute_intra_op_threads(4), 3);
        assert_eq!(compute_intra_op_threads(8), 7);
        assert!(default_intra_op_threads() >= 1);
    }

    #[test]
    fn lower_priority_succeeds_and_memory_query_works() {
        lower_process_priority().expect("lowering process priority must succeed");
        #[cfg(windows)]
        {
            assert!(is_below_normal_priority());
            let mem = current_memory_usage();
            assert!(
                mem.peak_working_set_bytes > 0,
                "Windows PeakWorkingSetSize should be non-zero"
            );
        }
    }
}
