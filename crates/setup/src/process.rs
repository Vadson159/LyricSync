//! Safe process shutdown and **strictly filtered Windows Restart Manager** integration.
//!
//! Safety invariants:
//! - Signals `lyricsync-agent.exe` gracefully via `WM_CLOSE` on `LyricSyncAgentTrayWindow` first
//!   so its tray icon (`NIM_DELETE`) and worker Job Objects clean up naturally.
//! - Terminates only lingering `lyricsync-*.exe` processes (and helpers inside
//!   `%LOCALAPPDATA%\LyricSync\`), never touching our own PID.
//! - Filtered Restart Manager operates in two separate sessions:
//!   1. Read-only discovery session (`RmGetList`).
//!   2. Strict allowlist filter accepting **ONLY** `lyricsync-*.exe` and `Spotify.exe` and
//!      explicitly rejecting `RmExplorer`, `RmService`, `RmCritical`, `explorer.exe`, services,
//!      and our own PID.
//!   3. Dedicated shutdown session registering **ONLY** the allowlisted `RM_UNIQUE_PROCESS`
//!      entries (zero files, zero services) — making it architecturally impossible for
//!      `RmShutdown` to ever touch `explorer.exe` or Windows services.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// Exact hidden Win32 window class created by `lyricsync-agent.exe` (`crates/agent/src/tray.rs`).
pub const AGENT_TRAY_WINDOW_CLASS: &str = "LyricSyncAgentTrayWindow";

/// Platform-neutral classification mirroring Win32 `RM_APP_TYPE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RmAppCategory {
    Unknown,
    MainWindow,
    OtherWindow,
    Service,
    Explorer,
    Console,
    Critical,
}

/// Strict pure-function allowlist deciding whether a process may be passed to our filtered
/// Restart Manager shutdown session.
///
/// Permits **ONLY** `lyricsync-*.exe` (excluding `self_pid`) and `spotify.exe`.
/// Explicitly rejects `Explorer`, `Service`, `Critical`, `explorer.exe`, system processes, and
/// any unrelated user application.
#[must_use]
pub fn is_allowed_rm_target(
    exe_filename: &str,
    app_type: RmAppCategory,
    pid: u32,
    self_pid: u32,
) -> bool {
    if pid == 0 || pid == self_pid {
        return false;
    }

    if matches!(
        app_type,
        RmAppCategory::Explorer | RmAppCategory::Service | RmAppCategory::Critical
    ) {
        return false;
    }

    let lower = exe_filename.trim().to_ascii_lowercase();
    if lower == "spotify.exe" {
        return true;
    }

    lower.starts_with("lyricsync-") && lower.ends_with(".exe")
}

/// Returns `true` if `exe_filename` is a `lyricsync-*.exe` process other than `self_pid`.
#[must_use]
pub fn is_lyricsync_process_name(exe_filename: &str, pid: u32, self_pid: u32) -> bool {
    if pid == 0 || pid == self_pid {
        return false;
    }
    let lower = exe_filename.trim().to_ascii_lowercase();
    lower.starts_with("lyricsync-") && lower.ends_with(".exe")
}

/// Waits up to `timeout` for process `pid` to exit cleanly.
///
/// Returns `true` if the process has exited (or was already gone), or `false` if it is still
/// running after `timeout`.
#[must_use]
pub fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let self_pid = std::process::id();
    if pid == 0 || pid == self_pid {
        return true;
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };

        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            // Process already exited (or no longer exists).
            return true;
        }
        let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX - 1);
        let wait_rc = unsafe { WaitForSingleObject(handle, timeout_ms) };
        unsafe {
            CloseHandle(handle);
        }
        wait_rc == WAIT_OBJECT_0
    }

    #[cfg(not(windows))]
    {
        let _ = (pid, timeout);
        true
    }
}

/// Waits up to 10 seconds for `wait_pid` (`lyricsync-agent.exe`) to exit gracefully, then ensures
/// any remaining `lyricsync-agent.exe` or `lyricsync-worker.exe` processes are terminated cleanly
/// (never touching our own PID).
pub fn wait_and_stop_for_update(wait_pid: Option<u32>, install_root: &Path) {
    if let Some(pid) = wait_pid {
        let _ = wait_for_pid_exit(pid, Duration::from_secs(10));
    }

    #[cfg(windows)]
    {
        let self_pid = std::process::id();
        if !find_matching_lyricsync_pids(install_root, self_pid).is_empty() {
            stop_lyricsync_processes(install_root);
        }
    }

    #[cfg(not(windows))]
    {
        let _ = install_root;
    }
}

/// Gracefully signals `lyricsync-agent.exe` to exit, waits briefly for clean teardown, then
/// terminates any surviving `lyricsync-*` processes (and helpers running from `install_root`).
pub fn stop_lyricsync_processes(install_root: &Path) {
    #[cfg(windows)]
    {
        use std::ptr::{null, null_mut};
        use std::time::{Duration, Instant};
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
            WaitForSingleObject,
        };
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            FindWindowExW, PostMessageW, WM_CLOSE,
        };

        use crate::ui::to_wide_null;

        let self_pid = std::process::id();

        // 1. Signal every running `lyricsync-agent.exe` tray window with `WM_CLOSE`.
        let w_class = to_wide_null(AGENT_TRAY_WINDOW_CLASS);
        let mut prev_hwnd = null_mut();
        for _ in 0..16 {
            let hwnd =
                unsafe { FindWindowExW(null_mut(), prev_hwnd, w_class.as_ptr(), null()) };
            if hwnd.is_null() {
                break;
            }
            unsafe {
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            prev_hwnd = hwnd;
        }

        // 2. Wait up to 3 seconds for `lyricsync-agent.exe` and its Job Object workers to exit.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if find_matching_lyricsync_pids(install_root, self_pid).is_empty() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        // 3. Safely terminate any remaining `lyricsync-*` processes (never ourselves).
        let surviving = find_matching_lyricsync_pids(install_root, self_pid);
        for pid in surviving {
            let handle = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid) };
            if !handle.is_null() {
                unsafe {
                    TerminateProcess(handle, 0);
                    WaitForSingleObject(handle, 2000);
                    CloseHandle(handle);
                }
            }
        }
    }

    #[cfg(not(windows))]
    {
        let _ = install_root;
    }
}

/// Runs **filtered Windows Restart Manager** strictly on `lyricsync-*.exe` and `Spotify.exe` —
/// NEVER touching `explorer.exe` or any Windows service.
///
/// Returns the number of allowlisted processes shut down via Restart Manager.
pub fn filtered_restart_manager_shutdown(locked_files: &[PathBuf], include_spotify: bool) -> usize {
    #[cfg(windows)]
    {
        use std::collections::HashSet;
        use std::mem::zeroed;
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::Foundation::{
            ERROR_MORE_DATA, ERROR_SUCCESS, FILETIME,
        };
        use windows_sys::Win32::System::RestartManager::{
            CCH_RM_SESSION_KEY, RM_PROCESS_INFO, RM_UNIQUE_PROCESS, RmConsole, RmCritical,
            RmEndSession, RmExplorer, RmForceShutdown, RmGetList, RmMainWindow, RmOtherWindow,
            RmRegisterResources, RmService, RmShutdown, RmStartSession,
        };

        use crate::ui::to_wide_null;

        let self_pid = std::process::id();
        let mut approved: Vec<RM_UNIQUE_PROCESS> = Vec::new();
        let mut seen_pids: HashSet<u32> = HashSet::new();

        // Stage 1: Read-only discovery session against existing locked files.
        let existing_wide: Vec<Vec<u16>> = locked_files
            .iter()
            .filter(|p| p.is_file())
            .map(|p| to_wide_null(&p.to_string_lossy()))
            .collect();

        if !existing_wide.is_empty() {
            let mut discover_handle: u32 = 0;
            let mut key_buf = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];
            let started = unsafe { RmStartSession(&mut discover_handle, 0, key_buf.as_mut_ptr()) };
            if started == ERROR_SUCCESS {
                let ptrs: Vec<*const u16> = existing_wide.iter().map(|w| w.as_ptr()).collect();
                let reg_rc = unsafe {
                    RmRegisterResources(
                        discover_handle,
                        ptrs.len() as u32,
                        ptrs.as_ptr(),
                        0,
                        null(),
                        0,
                        null(),
                    )
                };

                if reg_rc == ERROR_SUCCESS {
                    let mut needed: u32 = 0;
                    let mut count: u32 = 0;
                    let mut reboot_reasons: u32 = 0;
                    let mut infos: Vec<RM_PROCESS_INFO> = Vec::new();

                    for _ in 0..4 {
                        let rc = unsafe {
                            RmGetList(
                                discover_handle,
                                &mut needed,
                                &mut count,
                                if infos.is_empty() {
                                    null_mut()
                                } else {
                                    infos.as_mut_ptr()
                                },
                                &mut reboot_reasons,
                            )
                        };
                        if rc == ERROR_MORE_DATA {
                            infos = vec![unsafe { zeroed() }; needed as usize];
                            count = needed;
                            continue;
                        }
                        if rc == ERROR_SUCCESS {
                            infos.truncate(count as usize);
                        } else {
                            infos.clear();
                        }
                        break;
                    }

                    // Stage 2: Strict allowlist filter (NEVER explorer.exe or services!).
                    for info in &infos {
                        let pid = info.Process.dwProcessId;
                        let category = map_rm_app_type(
                            info.ApplicationType,
                            (
                                RmMainWindow,
                                RmOtherWindow,
                                RmService,
                                RmExplorer,
                                RmConsole,
                                RmCritical,
                            ),
                        );

                        // Require real executable image verification via `QueryFullProcessImageNameW`.
                        let Some(image_path) = query_process_image_path(pid) else {
                            continue;
                        };
                        let Some(file_name) = image_path.file_name().and_then(|n| n.to_str())
                        else {
                            continue;
                        };

                        if is_allowed_rm_target(file_name, category, pid, self_pid)
                            && seen_pids.insert(pid)
                        {
                            approved.push(info.Process);
                        }
                    }
                }

                unsafe {
                    RmEndSession(discover_handle);
                }
            }
        }

        // Also include running `Spotify.exe` processes so `spicetify restore/apply` never hits
        // file locks on `Apps\xpui\` or `prefs`.
        if include_spotify {
            for (pid, file_name) in enumerate_processes_snapshot() {
                if !is_allowed_rm_target(&file_name, RmAppCategory::MainWindow, pid, self_pid) {
                    continue;
                }
                if !file_name.eq_ignore_ascii_case("spotify.exe") {
                    continue;
                }
                // Double-verify real executable image name before adding.
                let Some(image_path) = query_process_image_path(pid) else {
                    continue;
                };
                let Some(actual_name) = image_path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if !is_allowed_rm_target(actual_name, RmAppCategory::MainWindow, pid, self_pid) {
                    continue;
                }
                if let Some(start_time) = query_process_creation_time(pid)
                    && seen_pids.insert(pid)
                {
                    approved.push(RM_UNIQUE_PROCESS {
                        dwProcessId: pid,
                        ProcessStartTime: FILETIME {
                            dwLowDateTime: start_time.0,
                            dwHighDateTime: start_time.1,
                        },
                    });
                }
            }
        }

        if approved.is_empty() {
            return 0;
        }

        // Stage 3: Dedicated shutdown session registering ONLY allowlisted `RM_UNIQUE_PROCESS`
        // handles (ZERO files, ZERO services, ZERO explorer).
        let mut shutdown_handle: u32 = 0;
        let mut key_buf = [0u16; (CCH_RM_SESSION_KEY as usize) + 1];
        let started = unsafe { RmStartSession(&mut shutdown_handle, 0, key_buf.as_mut_ptr()) };
        if started != ERROR_SUCCESS {
            return 0;
        }

        let reg_rc = unsafe {
            RmRegisterResources(
                shutdown_handle,
                0,
                null(),
                approved.len() as u32,
                approved.as_ptr(),
                0,
                null(),
            )
        };

        let count = if reg_rc == ERROR_SUCCESS {
            let shut_rc = unsafe { RmShutdown(shutdown_handle, RmForceShutdown as u32, None) };
            if shut_rc == ERROR_SUCCESS {
                approved.len()
            } else {
                0
            }
        } else {
            0
        };

        unsafe {
            RmEndSession(shutdown_handle);
        }

        count
    }

    #[cfg(not(windows))]
    {
        let _ = (locked_files, include_spotify);
        0
    }
}

#[cfg(windows)]
fn map_rm_app_type(raw: i32, consts: (i32, i32, i32, i32, i32, i32)) -> RmAppCategory {
    let (main_w, other_w, service, explorer, console, critical) = consts;
    if raw == main_w {
        RmAppCategory::MainWindow
    } else if raw == other_w {
        RmAppCategory::OtherWindow
    } else if raw == service {
        RmAppCategory::Service
    } else if raw == explorer {
        RmAppCategory::Explorer
    } else if raw == console {
        RmAppCategory::Console
    } else if raw == critical {
        RmAppCategory::Critical
    } else {
        RmAppCategory::Unknown
    }
}

#[cfg(windows)]
fn find_matching_lyricsync_pids(install_root: &Path, self_pid: u32) -> Vec<u32> {
    let root_norm = install_root
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let mut pids = Vec::new();

    for (pid, exe_name) in enumerate_processes_snapshot() {
        if pid == 0 || pid == self_pid {
            continue;
        }
        if is_lyricsync_process_name(&exe_name, pid, self_pid) {
            pids.push(pid);
            continue;
        }
        // Also catch bundled helpers (`yt-dlp.exe`, `qjs.exe`) running strictly under `install_root`.
        if let Some(full_path) = query_process_image_path(pid) {
            let full_norm = full_path
                .to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase();
            if !root_norm.is_empty() && full_norm.starts_with(&root_norm) {
                pids.push(pid);
            }
        }
    }

    pids
}

#[cfg(windows)]
fn enumerate_processes_snapshot() -> Vec<(u32, String)> {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let mut out = Vec::new();
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snap.is_null() || snap == INVALID_HANDLE_VALUE {
        return out;
    }

    let mut entry: PROCESSENTRY32W = unsafe { zeroed() };
    entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;

    if unsafe { Process32FirstW(snap, &mut entry) } != 0 {
        loop {
            let end = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
            out.push((entry.th32ProcessID, name));

            if unsafe { Process32NextW(snap, &mut entry) } == 0 {
                break;
            }
        }
    }

    unsafe {
        CloseHandle(snap);
    }
    out
}

#[cfg(windows)]
fn query_process_image_path(pid: u32) -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }

    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 || len == 0 {
        return None;
    }
    buf.truncate(len as usize);
    Some(PathBuf::from(String::from_utf16_lossy(&buf)))
}

#[cfg(windows)]
fn query_process_creation_time(pid: u32) -> Option<(u32, u32)> {
    use std::mem::zeroed;
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }

    let mut creation: FILETIME = unsafe { zeroed() };
    let mut exit: FILETIME = unsafe { zeroed() };
    let mut kernel: FILETIME = unsafe { zeroed() };
    let mut user: FILETIME = unsafe { zeroed() };
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    unsafe {
        CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    Some((creation.dwLowDateTime, creation.dwHighDateTime))
}
