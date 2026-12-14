//! Native Windows OS primitives for `lyricsync-agent`:
//! - Single-instance mutex (`Local\LyricSyncAgentSingleton`)
//! - Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) for deterministic child cleanup
//! - Parent-owned pagefile-backed `CreateFileMappingW` (`Local\LyricSync_<pid>_<rand128>`) with a
//!   strict **current-user-only DACL** (SDDL `D:P(A;;GA;;;<USER_SID>)`)
//! - Total physical RAM detection (`GlobalMemoryStatusEx`) for `model_q4.onnx` vs `fp32` selection
//! - Native clipboard copy (`CF_UNICODETEXT`), Explorer folder launch, and PE file version reading
//!   (`Spotify.exe`) without spawning PowerShell or external helpers.

use std::fmt::Write as _;
use std::io;
use std::path::Path;

use lyricsync_worker::shm::{
    SHM_HEADER_BYTES, SHM_HEADER_VERSION, SHM_NAME_PREFIX, ShmError, ShmPcmHeader, ShmPcmPayload,
    validate_shm_name,
};
use thiserror::Error;

/// Exact Windows named mutex preventing duplicate `lyricsync-agent.exe` launches.
pub const SINGLETON_MUTEX_NAME: &str = "Local\\LyricSyncAgentSingleton";

/// Errors returned by Windows single-instance / Job Object / OS utility wrappers.
#[derive(Debug, Error)]
pub enum WinUtilError {
    #[error("Win32 call {op} failed: {source}")]
    Os {
        op: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("CSPRNG failure: {0}")]
    Random(String),

    #[error("unsupported platform for native Windows primitive")]
    UnsupportedPlatform,
}

/// Outcome of acquiring [`SingleInstanceMutex`].
pub enum SingleInstanceOutcome {
    /// This process owns the singleton mutex until the guard is dropped.
    Acquired(SingleInstanceMutex),
    /// Another `lyricsync-agent.exe` instance is already running; caller should exit cleanly.
    AlreadyRunning,
}

/// RAII handle to the named Windows singleton mutex (`Local\LyricSyncAgentSingleton`).
pub struct SingleInstanceMutex {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
    #[cfg(not(windows))]
    _phantom: (),
}

// SAFETY: A Win32 mutex handle can be closed cleanly from any thread on shutdown.
unsafe impl Send for SingleInstanceMutex {}
unsafe impl Sync for SingleInstanceMutex {}

impl SingleInstanceMutex {
    /// Attempts to acquire the default [`SINGLETON_MUTEX_NAME`] mutex.
    pub fn acquire_default() -> Result<SingleInstanceOutcome, WinUtilError> {
        Self::acquire(SINGLETON_MUTEX_NAME)
    }

    /// Attempts to acquire a named Windows mutex (`Local\...`).
    pub fn acquire(name: &str) -> Result<SingleInstanceOutcome, WinUtilError> {
        #[cfg(windows)]
        {
            use std::ptr::null;
            use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
            use windows_sys::Win32::System::Threading::CreateMutexW;

            let wide = to_wide_null(name);
            // SAFETY: `wide` is NUL-terminated UTF-16; default security attributes scope `Local\`
            // to the current Windows logon session.
            let handle = unsafe { CreateMutexW(null(), 0, wide.as_ptr()) };
            if handle.is_null() {
                return Err(WinUtilError::Os {
                    op: "CreateMutexW",
                    source: io::Error::last_os_error(),
                });
            }
            let last_err = unsafe { GetLastError() };
            if last_err == ERROR_ALREADY_EXISTS {
                unsafe {
                    CloseHandle(handle);
                }
                return Ok(SingleInstanceOutcome::AlreadyRunning);
            }
            Ok(SingleInstanceOutcome::Acquired(Self { handle }))
        }

        #[cfg(not(windows))]
        {
            let _ = name;
            Ok(SingleInstanceOutcome::Acquired(Self { _phantom: () }))
        }
    }
}

impl Drop for SingleInstanceMutex {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            if !self.handle.is_null() {
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

/// RAII Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
///
/// Guarantees that every assigned child worker (`lyricsync-worker.exe`, `yt-dlp.exe`) terminates
/// immediately when [`WorkerJobObject::terminate`] is called, when the Job Object is dropped, or
/// if `lyricsync-agent.exe` exits unexpectedly.
pub struct WorkerJobObject {
    #[cfg(windows)]
    handle: windows_sys::Win32::Foundation::HANDLE,
    #[cfg(not(windows))]
    _phantom: (),
}

// SAFETY: Win32 Job Object handles are kernel handles safe to transfer/share across threads.
unsafe impl Send for WorkerJobObject {}
unsafe impl Sync for WorkerJobObject {}

impl WorkerJobObject {
    /// Creates an anonymous Windows Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
    pub fn new_kill_on_close() -> Result<Self, WinUtilError> {
        #[cfg(windows)]
        {
            use std::mem::{size_of, zeroed};
            use std::ptr::null;
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::{
                CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject,
            };

            let handle = unsafe { CreateJobObjectW(null(), null()) };
            if handle.is_null() {
                return Err(WinUtilError::Os {
                    op: "CreateJobObjectW",
                    source: io::Error::last_os_error(),
                });
            }

            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                let err = io::Error::last_os_error();
                unsafe {
                    CloseHandle(handle);
                }
                return Err(WinUtilError::Os {
                    op: "SetInformationJobObject",
                    source: err,
                });
            }

            Ok(Self { handle })
        }

        #[cfg(not(windows))]
        {
            Ok(Self { _phantom: () })
        }
    }

    /// Assigns a running child process by OS PID to this Job Object.
    pub fn assign_pid(&self, pid: u32) -> Result<(), WinUtilError> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::Foundation::CloseHandle;
            use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
            };

            let proc_handle =
                unsafe { OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid) };
            if proc_handle.is_null() {
                return Err(WinUtilError::Os {
                    op: "OpenProcess",
                    source: io::Error::last_os_error(),
                });
            }

            let ok = unsafe { AssignProcessToJobObject(self.handle, proc_handle) };
            let err = if ok == 0 {
                Some(io::Error::last_os_error())
            } else {
                None
            };
            unsafe {
                CloseHandle(proc_handle);
            }
            if let Some(source) = err {
                return Err(WinUtilError::Os {
                    op: "AssignProcessToJobObject",
                    source,
                });
            }
            Ok(())
        }

        #[cfg(not(windows))]
        {
            let _ = pid;
            Ok(())
        }
    }

    /// Assigns a [`std::process::Child`] handle directly to this Job Object.
    pub fn assign_std_child(&self, child: &std::process::Child) -> Result<(), WinUtilError> {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

            let ok = unsafe { AssignProcessToJobObject(self.handle, child.as_raw_handle()) };
            if ok == 0 {
                return Err(WinUtilError::Os {
                    op: "AssignProcessToJobObject",
                    source: io::Error::last_os_error(),
                });
            }
            Ok(())
        }

        #[cfg(not(windows))]
        {
            let _ = child;
            Ok(())
        }
    }

    /// Immediately terminates every process currently assigned to this Job Object.
    pub fn terminate(&self, exit_code: u32) -> Result<(), WinUtilError> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::JobObjects::TerminateJobObject;
            let ok = unsafe { TerminateJobObject(self.handle, exit_code) };
            if ok == 0 {
                return Err(WinUtilError::Os {
                    op: "TerminateJobObject",
                    source: io::Error::last_os_error(),
                });
            }
            Ok(())
        }

        #[cfg(not(windows))]
        {
            let _ = exit_code;
            Ok(())
        }
    }
}

impl Drop for WorkerJobObject {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            if !self.handle.is_null() {
                // Because `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` is set, closing the last handle
                // immediately terminates any surviving process in the job.
                windows_sys::Win32::Foundation::CloseHandle(self.handle);
            }
        }
    }
}

/// Generates a CSPRNG hex string of `num_bytes` random bytes (`2 * num_bytes` lowercase hex chars).
pub fn random_hex(num_bytes: usize) -> Result<String, WinUtilError> {
    let mut bytes = vec![0u8; num_bytes];
    getrandom::getrandom(&mut bytes).map_err(|e| WinUtilError::Random(e.to_string()))?;
    let mut out = String::with_capacity(num_bytes * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    Ok(out)
}

/// Generates a parent-scoped shared-memory section name: `Local\LyricSync_<pid>_<rand128>`.
pub fn generate_shm_name() -> Result<String, WinUtilError> {
    let rand128 = random_hex(16)?;
    Ok(format!("{SHM_NAME_PREFIX}{}_{rand128}", std::process::id()))
}

/// Parent-owned anonymous pagefile-backed named section created with a strict **current-user-only
/// DACL** (`D:P(A;;GA;;;<USER_SID>)`).
///
/// Holding this struct keeps the pagefile mapping alive across sequential worker lifecycles
/// (e.g., `lyricsync-worker separate` exiting to free ~0.9 GB Demucs RAM before `lyricsync-worker`
/// aligner opens the ~19 MB 16 kHz PCM section). Dropping this struct immediately unmaps the view
/// and closes the kernel handle.
#[cfg(windows)]
pub struct SecureNamedShm {
    name: String,
    handle: windows_sys::Win32::Foundation::HANDLE,
    view: windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
    mapped_len: usize,
}

// SAFETY: The mapped view and kernel section handle are exclusively owned by `SecureNamedShm`.
#[cfg(windows)]
unsafe impl Send for SecureNamedShm {}
#[cfg(windows)]
unsafe impl Sync for SecureNamedShm {}

#[cfg(windows)]
impl SecureNamedShm {
    /// Creates a new parent-owned anonymous pagefile-backed mapping (`INVALID_HANDLE_VALUE`) with
    /// a current-user-only protected DACL.
    pub fn create_user_only(name: &str, byte_len: usize) -> Result<Self, ShmError> {
        use std::mem::size_of;
        use std::ptr::null_mut;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, LocalFree};
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
        };

        validate_shm_name(name)?;
        if byte_len < SHM_HEADER_BYTES {
            return Err(ShmError::MappingTooSmall {
                actual: byte_len,
                required: SHM_HEADER_BYTES,
            });
        }

        // Build a Protected DACL granting Generic All strictly to the current user's SID.
        let sd = build_current_user_only_sd().map_err(|source| ShmError::Os {
            op: "build_current_user_only_sd",
            name: name.to_owned(),
            source,
        })?;

        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };

        let wide = to_wide_null(name);
        let size_u64 = byte_len as u64;
        let size_hi = (size_u64 >> 32) as u32;
        let size_lo = (size_u64 & 0xFFFF_FFFF) as u32;

        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                &raw const sa,
                PAGE_READWRITE,
                size_hi,
                size_lo,
                wide.as_ptr(),
            )
        };
        let create_err = if handle.is_null() {
            Some(io::Error::last_os_error())
        } else {
            None
        };

        // Always free the SDDL-allocated security descriptor immediately.
        if !sd.is_null() {
            unsafe {
                LocalFree(sd);
            }
        }

        if let Some(source) = create_err {
            return Err(ShmError::Os {
                op: "CreateFileMappingW",
                name: name.to_owned(),
                source,
            });
        }

        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, byte_len) };
        if view.Value.is_null() {
            let source = io::Error::last_os_error();
            unsafe {
                CloseHandle(handle);
            }
            return Err(ShmError::Os {
                op: "MapViewOfFile",
                name: name.to_owned(),
                source,
            });
        }

        let mapped_len = query_region_size(view.Value).max(byte_len);

        // Zero header region so uninitialized memory can never look like a valid `LSPCM001` header.
        let _ = null_mut::<u8>();
        unsafe {
            std::ptr::write_bytes(view.Value.cast::<u8>(), 0, SHM_HEADER_BYTES);
        }

        Ok(Self {
            name: name.to_owned(),
            handle,
            view,
            mapped_len,
        })
    }

    /// Returns the validated `Local\LyricSync_...` section name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the mapped byte size of this pagefile section.
    #[must_use]
    pub const fn mapped_len(&self) -> usize {
        self.mapped_len
    }

    /// Writes a 128-byte [`ShmPcmHeader`] followed by little-endian `f32` PCM samples.
    pub fn write_pcm(&mut self, header: &ShmPcmHeader, samples: &[f32]) -> Result<(), ShmError> {
        let expected_samples = header.sample_count()?;
        if samples.len() != expected_samples {
            return Err(ShmError::InvalidHeader(format!(
                "PCM sample length {} != header sample_count {}",
                samples.len(),
                expected_samples
            )));
        }
        let payload_bytes = samples
            .len()
            .checked_mul(std::mem::size_of::<f32>())
            .ok_or_else(|| ShmError::InvalidHeader("payload byte length overflow".to_owned()))?;
        let required = SHM_HEADER_BYTES
            .checked_add(payload_bytes)
            .ok_or_else(|| ShmError::InvalidHeader("mapping size overflow".to_owned()))?;
        if self.mapped_len < required {
            return Err(ShmError::MappingTooSmall {
                actual: self.mapped_len,
                required,
            });
        }

        let mut normalized = header.clone();
        normalized.version = SHM_HEADER_VERSION;
        normalized.payload_capacity_bytes = (self.mapped_len - SHM_HEADER_BYTES) as u64;
        let encoded_hdr = normalized.encode()?;

        let bytes = unsafe {
            std::slice::from_raw_parts_mut(self.view.Value.cast::<u8>(), self.mapped_len)
        };
        bytes[..SHM_HEADER_BYTES].copy_from_slice(&encoded_hdr);
        let mut cursor = SHM_HEADER_BYTES;
        for &s in samples {
            bytes[cursor..cursor + 4].copy_from_slice(&s.to_le_bytes());
            cursor += 4;
        }
        Ok(())
    }

    /// Reads and validates the 128-byte [`ShmPcmHeader`] and `f32` PCM samples from this mapping.
    pub fn read_pcm(&self) -> Result<ShmPcmPayload, ShmError> {
        let bytes =
            unsafe { std::slice::from_raw_parts(self.view.Value.cast::<u8>(), self.mapped_len) };
        let header = ShmPcmHeader::decode(bytes)?;
        let sample_count = header.sample_count()?;
        let payload_bytes = sample_count
            .checked_mul(std::mem::size_of::<f32>())
            .ok_or_else(|| ShmError::InvalidHeader("payload byte length overflow".to_owned()))?;
        let required = SHM_HEADER_BYTES
            .checked_add(payload_bytes)
            .ok_or_else(|| ShmError::InvalidHeader("mapping size overflow".to_owned()))?;
        if bytes.len() < required {
            return Err(ShmError::MappingTooSmall {
                actual: bytes.len(),
                required,
            });
        }

        let mut samples = Vec::with_capacity(sample_count);
        for chunk in bytes[SHM_HEADER_BYTES..required].chunks_exact(4) {
            samples.push(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        Ok(ShmPcmPayload { header, samples })
    }
}

#[cfg(windows)]
impl Drop for SecureNamedShm {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;

        unsafe {
            if !self.view.Value.is_null() {
                UnmapViewOfFile(self.view);
            }
            if !self.handle.is_null() {
                CloseHandle(self.handle);
            }
        }
    }
}

#[cfg(not(windows))]
pub struct SecureNamedShm {
    name: String,
}

#[cfg(not(windows))]
impl SecureNamedShm {
    pub fn create_user_only(_name: &str, _byte_len: usize) -> Result<Self, ShmError> {
        Err(ShmError::UnsupportedPlatform)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn write_pcm(&mut self, _header: &ShmPcmHeader, _samples: &[f32]) -> Result<(), ShmError> {
        Err(ShmError::UnsupportedPlatform)
    }

    pub fn read_pcm(&self) -> Result<ShmPcmPayload, ShmError> {
        Err(ShmError::UnsupportedPlatform)
    }
}

/// Builds a Windows `PSECURITY_DESCRIPTOR` with a protected DACL granting Generic All (`GA`)
/// exclusively to the current process token's user SID (`D:P(A;;GA;;;<USER_SID>)`).
///
/// Caller MUST free the returned pointer with `LocalFree`.
#[cfg(windows)]
fn build_current_user_only_sd() -> io::Result<windows_sys::Win32::Security::PSECURITY_DESCRIPTOR> {
    use std::ptr::{null_mut};
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = null_mut();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }

    let mut needed: u32 = 0;
    unsafe {
        GetTokenInformation(token, TokenUser, null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        let err = io::Error::last_os_error();
        unsafe {
            CloseHandle(token);
        }
        return Err(err);
    }

    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr().cast(),
            needed,
            &mut needed,
        )
    };
    unsafe {
        CloseHandle(token);
    }
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: `GetTokenInformation(TokenUser)` initializes a `TOKEN_USER` at the start of `buf`.
    let user_sid = unsafe { (*(buf.as_ptr().cast::<TOKEN_USER>())).User.Sid };
    let mut sid_wide_ptr: windows_sys::core::PWSTR = null_mut();
    let ok = unsafe { ConvertSidToStringSidW(user_sid, &mut sid_wide_ptr) };
    if ok == 0 || sid_wide_ptr.is_null() {
        return Err(io::Error::last_os_error());
    }

    let sid_str = unsafe { wide_ptr_to_string(sid_wide_ptr) };
    unsafe {
        LocalFree(sid_wide_ptr.cast());
    }

    // Protected DACL (`D:P`): allow Generic All (`GA`) strictly to the current user SID.
    let sddl = format!("D:P(A;;GA;;;{sid_str})");
    let sddl_wide = to_wide_null(&sddl);

    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        )
    };
    if ok == 0 || sd.is_null() {
        return Err(io::Error::last_os_error());
    }

    Ok(sd)
}

#[cfg(windows)]
unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }
}

#[cfg(windows)]
fn query_region_size(ptr: *const core::ffi::c_void) -> usize {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};

    unsafe {
        let mut mbi: MEMORY_BASIC_INFORMATION = zeroed();
        let ret = VirtualQuery(ptr, &mut mbi, size_of::<MEMORY_BASIC_INFORMATION>());
        if ret == 0 { 0 } else { mbi.RegionSize }
    }
}

/// Returns total installed physical RAM on this machine in bytes.
#[must_use]
pub fn total_physical_memory_bytes() -> u64 {
    #[cfg(windows)]
    {
        use std::mem::{size_of, zeroed};
        use windows_sys::Win32::System::SystemInformation::{
            GlobalMemoryStatusEx, MEMORYSTATUSEX,
        };

        unsafe {
            let mut status: MEMORYSTATUSEX = zeroed();
            status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut status) != 0 {
                return status.ullTotalPhys;
            }
        }
        8 * 1024 * 1024 * 1024
    }

    #[cfg(not(windows))]
    {
        8 * 1024 * 1024 * 1024
    }
}

/// Copies UTF-8 text into the Windows clipboard as `CF_UNICODETEXT` (zero external tools).
pub fn copy_text_to_clipboard(text: &str) -> Result<(), WinUtilError> {
    #[cfg(windows)]
    {
        use std::ptr::null_mut;
        use windows_sys::Win32::Foundation::GlobalFree;
        use windows_sys::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows_sys::Win32::System::Memory::{
            GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock,
        };
        use windows_sys::Win32::System::Ole::CF_UNICODETEXT;

        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let byte_len = wide.len() * std::mem::size_of::<u16>();

        unsafe {
            if OpenClipboard(null_mut()) == 0 {
                return Err(WinUtilError::Os {
                    op: "OpenClipboard",
                    source: io::Error::last_os_error(),
                });
            }
            if EmptyClipboard() == 0 {
                let err = io::Error::last_os_error();
                CloseClipboard();
                return Err(WinUtilError::Os {
                    op: "EmptyClipboard",
                    source: err,
                });
            }

            let hglobal = GlobalAlloc(GMEM_MOVEABLE, byte_len);
            if hglobal.is_null() {
                let err = io::Error::last_os_error();
                CloseClipboard();
                return Err(WinUtilError::Os {
                    op: "GlobalAlloc",
                    source: err,
                });
            }

            let locked = GlobalLock(hglobal);
            if locked.is_null() {
                let err = io::Error::last_os_error();
                GlobalFree(hglobal);
                CloseClipboard();
                return Err(WinUtilError::Os {
                    op: "GlobalLock",
                    source: err,
                });
            }

            std::ptr::copy_nonoverlapping(wide.as_ptr().cast::<u8>(), locked.cast::<u8>(), byte_len);
            GlobalUnlock(hglobal);

            let res = SetClipboardData(u32::from(CF_UNICODETEXT), hglobal);
            if res.is_null() {
                let err = io::Error::last_os_error();
                GlobalFree(hglobal);
                CloseClipboard();
                return Err(WinUtilError::Os {
                    op: "SetClipboardData",
                    source: err,
                });
            }

            // Ownership of `hglobal` now belongs to Windows after `SetClipboardData` succeeds.
            CloseClipboard();
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let _ = text;
        Err(WinUtilError::UnsupportedPlatform)
    }
}

/// Opens a directory in Windows Explorer (`ShellExecuteW`).
pub fn open_folder_in_explorer(dir: &Path) -> Result<(), WinUtilError> {
    #[cfg(windows)]
    {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let op = to_wide_null("open");
        let target = to_wide_null(&dir.to_string_lossy());
        let rc = unsafe {
            ShellExecuteW(
                null_mut(),
                op.as_ptr(),
                target.as_ptr(),
                null(),
                null(),
                SW_SHOWNORMAL,
            )
        };
        if (rc as usize) <= 32 {
            return Err(WinUtilError::Os {
                op: "ShellExecuteW",
                source: io::Error::last_os_error(),
            });
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let _ = dir;
        Err(WinUtilError::UnsupportedPlatform)
    }
}

/// Reads the Windows PE `VS_FIXEDFILEINFO` file version string (`major.minor.build.revision`) from
/// an executable such as `Spotify.exe` without spawning any child process.
#[must_use]
pub fn read_pe_file_version(path: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        use std::ptr::null_mut;
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
        };

        if !path.is_file() {
            return None;
        }
        let wide_path = to_wide_null(&path.to_string_lossy());
        let mut handle: u32 = 0;
        let size = unsafe { GetFileVersionInfoSizeW(wide_path.as_ptr(), &mut handle) };
        if size == 0 {
            return None;
        }

        let mut data = vec![0u8; size as usize];
        let ok = unsafe {
            GetFileVersionInfoW(wide_path.as_ptr(), 0, size, data.as_mut_ptr().cast())
        };
        if ok == 0 {
            return None;
        }

        let subblock = to_wide_null("\\");
        let mut info_ptr: *mut core::ffi::c_void = null_mut();
        let mut info_len: u32 = 0;
        let ok = unsafe {
            VerQueryValueW(
                data.as_ptr().cast(),
                subblock.as_ptr(),
                &mut info_ptr,
                &mut info_len,
            )
        };
        if ok == 0
            || info_ptr.is_null()
            || (info_len as usize) < std::mem::size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }

        // SAFETY: `VerQueryValueW("\\")` returns a pointer to `VS_FIXEDFILEINFO` inside `data`.
        let fixed = unsafe { &*(info_ptr.cast::<VS_FIXEDFILEINFO>()) };
        let major = (fixed.dwFileVersionMS >> 16) & 0xFFFF;
        let minor = fixed.dwFileVersionMS & 0xFFFF;
        let build = (fixed.dwFileVersionLS >> 16) & 0xFFFF;
        let rev = fixed.dwFileVersionLS & 0xFFFF;
        Some(format!("{major}.{minor}.{build}.{rev}"))
    }

    #[cfg(not(windows))]
    {
        let _ = path;
        None
    }
}

#[cfg(windows)]
pub(crate) fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyricsync_worker::shm::{NamedShm, ShmAccess, ShmPcmLayout, ShmPcmStage};

    #[cfg(windows)]
    #[test]
    fn singleton_mutex_prevents_duplicate_acquisition() {
        let name = format!("Local\\LyricSyncTestSingleton_{}", random_hex(8).unwrap());
        let first = SingleInstanceMutex::acquire(&name).unwrap();
        assert!(matches!(first, SingleInstanceOutcome::Acquired(_)));

        let second = SingleInstanceMutex::acquire(&name).unwrap();
        assert!(matches!(second, SingleInstanceOutcome::AlreadyRunning));

        drop(first);

        let third = SingleInstanceMutex::acquire(&name).unwrap();
        assert!(matches!(third, SingleInstanceOutcome::Acquired(_)));
    }

    #[cfg(windows)]
    #[test]
    fn secure_named_shm_with_user_only_dacl_roundtrips_with_worker_shm() {
        let name = generate_shm_name().unwrap();
        assert!(name.starts_with(SHM_NAME_PREFIX));

        let samples = vec![0.1_f32, -0.2, 0.3, -0.4];
        let total = ShmPcmHeader::total_mapping_bytes_for_samples(samples.len());
        let mut parent = SecureNamedShm::create_user_only(&name, total).unwrap();
        let hdr = ShmPcmHeader {
            version: SHM_HEADER_VERSION,
            stage: ShmPcmStage::RawInput,
            sample_rate: 16_000,
            channels: 1,
            layout: ShmPcmLayout::Interleaved,
            num_frames: 4,
            payload_capacity_bytes: 16,
            out_shm_name: None,
        };
        parent.write_pcm(&hdr, &samples).unwrap();

        // Worker opens the parent-owned current-user-DACL section via `OpenFileMappingW`.
        let worker_view = NamedShm::open(&name, ShmAccess::ReadOnly).unwrap();
        let read_back = worker_view.read_pcm().unwrap();
        assert_eq!(read_back.header.sample_rate, 16_000);
        assert_eq!(read_back.samples, samples);
    }

    #[cfg(windows)]
    #[test]
    fn job_object_kill_on_close_terminates_child_process() {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};
        use std::time::Duration;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let job = WorkerJobObject::new_kill_on_close().unwrap();

        let mut child = Command::new("cmd")
            .args(["/C", "ping -n 30 127.0.0.1 >nul"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .expect("spawn dummy cmd child");

        job.assign_std_child(&child).unwrap();
        // Dropping the Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` must kill the child immediately.
        drop(job);

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let exited = loop {
            if let Ok(Some(_status)) = child.try_wait() {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                break false;
            }
            std::thread::sleep(Duration::from_millis(25));
        };
        assert!(exited, "child process should be terminated when Job Object closes");
    }

    #[cfg(windows)]
    #[test]
    fn total_ram_and_pe_version_queries_work() {
        assert!(total_physical_memory_bytes() >= 512 * 1024 * 1024);
        // `cmd.exe` always exists on Windows and carries a valid PE file version.
        let cmd_path = Path::new(r"C:\Windows\System32\cmd.exe");
        if cmd_path.is_file() {
            let ver = read_pe_file_version(cmd_path);
            assert!(ver.is_some(), "expected PE file version for cmd.exe");
        }
    }
}
