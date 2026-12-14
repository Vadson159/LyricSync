//! Zero-disk Windows named pagefile-backed shared memory (`CreateFileMappingW` / `OpenFileMappingW`).
//!
//! Used for Pass 2 vocal separation (`htdemucs-ft-vocals-onnx`) and IPC alignment without ever
//! writing audio or temporary files to SSD:
//! - Section names are strictly scoped to the current Windows logon session under
//!   `Local\LyricSync_<pid>_<rand128>`.
//! - Header (`ShmPcmHeader`, fixed 128 bytes, little-endian) sits at offset 0, followed immediately
//!   by aligned little-endian `f32` PCM samples.
//! - Because 16 kHz mono output is `5.5125x` smaller than 44.1 kHz stereo input, Pass 2 can write
//!   isolated vocals either into a dedicated parent-owned output named section (`--out-shm` or
//!   header `out_shm_name`) OR back into the same parent-owned section in-place.

use std::io;
use std::mem::size_of;

use thiserror::Error;

/// Required prefix for all LyricSync named pagefile mappings (current Windows logon session only).
pub const SHM_NAME_PREFIX: &str = "Local\\LyricSync_";

/// 8-byte magic identifying a LyricSync shared-memory PCM buffer.
pub const SHM_MAGIC: [u8; 8] = *b"LSPCM001";

/// Current binary header version.
pub const SHM_HEADER_VERSION: u32 = 1;

/// Fixed byte size of the serialized [`ShmPcmHeader`] (16-byte aligned for `f32` PCM payload).
pub const SHM_HEADER_BYTES: usize = 128;

/// Maximum UTF-8 byte length of an optional embedded output section name inside the header.
pub const SHM_MAX_OUT_NAME_BYTES: usize = 80;

/// Lifecycle stage of the PCM payload stored inside a named shared-memory section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ShmPcmStage {
    /// Raw decoded input audio written by `lyricsync-agent` (e.g., 44.1 kHz stereo for Pass 2 or
    /// 16 kHz mono/stereo for Pass 1).
    RawInput = 0,
    /// Isolated 16 kHz mono vocals written by `lyricsync-worker separate`.
    SeparatedVocals16kMono = 1,
    /// Processing failed; consumer should treat the buffer as invalid.
    Error = 2,
}

impl ShmPcmStage {
    fn from_u32(v: u32) -> Result<Self, ShmError> {
        match v {
            0 => Ok(Self::RawInput),
            1 => Ok(Self::SeparatedVocals16kMono),
            2 => Ok(Self::Error),
            other => Err(ShmError::InvalidHeader(format!("unknown shm stage {other}"))),
        }
    }
}

/// Sample memory layout of the `f32` PCM payload following [`ShmPcmHeader`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ShmPcmLayout {
    /// Interleaved samples (`[L0, R0, L1, R1, ...]`, matching `DecodedPcm::interleaved`).
    Interleaved = 0,
    /// Planar samples (`[L0..Ln, R0..Rn]`).
    Planar = 1,
}

impl ShmPcmLayout {
    fn from_u32(v: u32) -> Result<Self, ShmError> {
        match v {
            0 => Ok(Self::Interleaved),
            1 => Ok(Self::Planar),
            other => Err(ShmError::InvalidHeader(format!("unknown shm layout {other}"))),
        }
    }
}

/// Parsed 128-byte header stored at offset `0` of every LyricSync named PCM pagefile section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShmPcmHeader {
    pub version: u32,
    pub stage: ShmPcmStage,
    pub sample_rate: u32,
    pub channels: u32,
    pub layout: ShmPcmLayout,
    /// Number of PCM frames (samples per channel). Total `f32` count = `num_frames * channels`.
    pub num_frames: u64,
    /// Byte capacity available for PCM payload after the 128-byte header.
    pub payload_capacity_bytes: u64,
    /// Optional separate parent-owned output section name (`Local\LyricSync_...`).
    /// When `None`, `separate` writes 16 kHz mono vocals back in-place unless `--out-shm` is given.
    pub out_shm_name: Option<String>,
}

impl ShmPcmHeader {
    /// Total byte length required to store this header plus `sample_count` `f32` samples.
    #[must_use]
    pub const fn total_mapping_bytes_for_samples(sample_count: usize) -> usize {
        SHM_HEADER_BYTES + sample_count * size_of::<f32>()
    }

    /// Number of `f32` samples currently described by this header (`num_frames * channels`).
    pub fn sample_count(&self) -> Result<usize, ShmError> {
        let frames = usize::try_from(self.num_frames)
            .map_err(|_| ShmError::InvalidHeader("num_frames overflows usize".to_owned()))?;
        let channels = usize::try_from(self.channels)
            .map_err(|_| ShmError::InvalidHeader("channels overflows usize".to_owned()))?;
        frames
            .checked_mul(channels)
            .ok_or_else(|| ShmError::InvalidHeader("sample count overflow".to_owned()))
    }

    /// Serializes this header into its fixed 128-byte little-endian binary representation.
    pub fn encode(&self) -> Result<[u8; SHM_HEADER_BYTES], ShmError> {
        let mut buf = [0u8; SHM_HEADER_BYTES];
        buf[0..8].copy_from_slice(&SHM_MAGIC);
        buf[8..12].copy_from_slice(&self.version.to_le_bytes());
        buf[12..16].copy_from_slice(&(self.stage as u32).to_le_bytes());
        buf[16..20].copy_from_slice(&self.sample_rate.to_le_bytes());
        buf[20..24].copy_from_slice(&self.channels.to_le_bytes());
        buf[24..28].copy_from_slice(&(self.layout as u32).to_le_bytes());
        buf[28..36].copy_from_slice(&self.num_frames.to_le_bytes());
        buf[36..44].copy_from_slice(&self.payload_capacity_bytes.to_le_bytes());

        if let Some(out_name) = self.out_shm_name.as_deref() {
            validate_shm_name(out_name)?;
            let bytes = out_name.as_bytes();
            if bytes.len() > SHM_MAX_OUT_NAME_BYTES {
                return Err(ShmError::InvalidHeader(format!(
                    "out_shm_name exceeds {SHM_MAX_OUT_NAME_BYTES} bytes"
                )));
            }
            buf[44..48].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            buf[48..48 + bytes.len()].copy_from_slice(bytes);
        }

        Ok(buf)
    }

    /// Deserializes a fixed 128-byte little-endian binary header.
    pub fn decode(bytes: &[u8]) -> Result<Self, ShmError> {
        if bytes.len() < SHM_HEADER_BYTES {
            return Err(ShmError::MappingTooSmall {
                actual: bytes.len(),
                required: SHM_HEADER_BYTES,
            });
        }
        if bytes[0..8] != SHM_MAGIC {
            return Err(ShmError::InvalidHeader(
                "missing LSPCM001 shared-memory magic".to_owned(),
            ));
        }

        let version = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if version != SHM_HEADER_VERSION {
            return Err(ShmError::InvalidHeader(format!(
                "unsupported shm header version {version} (expected {SHM_HEADER_VERSION})"
            )));
        }

        let stage = ShmPcmStage::from_u32(u32::from_le_bytes(bytes[12..16].try_into().unwrap()))?;
        let sample_rate = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
        let channels = u32::from_le_bytes(bytes[20..24].try_into().unwrap());
        let layout = ShmPcmLayout::from_u32(u32::from_le_bytes(bytes[24..28].try_into().unwrap()))?;
        let num_frames = u64::from_le_bytes(bytes[28..36].try_into().unwrap());
        let payload_capacity_bytes = u64::from_le_bytes(bytes[36..44].try_into().unwrap());
        let out_name_len = u32::from_le_bytes(bytes[44..48].try_into().unwrap()) as usize;

        if out_name_len > SHM_MAX_OUT_NAME_BYTES {
            return Err(ShmError::InvalidHeader(format!(
                "out_shm_name_len {out_name_len} exceeds {SHM_MAX_OUT_NAME_BYTES}"
            )));
        }
        let out_shm_name = if out_name_len == 0 {
            None
        } else {
            let s = std::str::from_utf8(&bytes[48..48 + out_name_len])
                .map_err(|_| ShmError::InvalidHeader("out_shm_name is not valid UTF-8".to_owned()))?;
            validate_shm_name(s)?;
            Some(s.to_owned())
        };

        Ok(Self {
            version,
            stage,
            sample_rate,
            channels,
            layout,
            num_frames,
            payload_capacity_bytes,
            out_shm_name,
        })
    }
}

/// Errors produced by shared-memory validation, mapping, or PCM encoding/decoding.
#[derive(Debug, Error)]
pub enum ShmError {
    #[error("invalid shared-memory section name {0:?} (must start with 'Local\\\\LyricSync_')")]
    InvalidName(String),

    #[error("shared-memory header error: {0}")]
    InvalidHeader(String),

    #[error("shared-memory mapping too small: have {actual} bytes, need at least {required} bytes")]
    MappingTooSmall { actual: usize, required: usize },

    #[error("Windows named shared memory is only supported on Windows targets")]
    UnsupportedPlatform,

    #[error("Win32 shared-memory call {op} failed for {name:?}: {source}")]
    Os {
        op: &'static str,
        name: String,
        #[source]
        source: io::Error,
    },
}

/// Validates that `name` strictly obeys the `Local\LyricSync_<suffix>` naming boundary.
pub fn validate_shm_name(name: &str) -> Result<(), ShmError> {
    let Some(suffix) = name.strip_prefix(SHM_NAME_PREFIX) else {
        return Err(ShmError::InvalidName(name.to_owned()));
    };
    if suffix.is_empty()
        || suffix.len() > 128
        || !suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(ShmError::InvalidName(name.to_owned()));
    }
    Ok(())
}

/// Access mode for opening an existing parent-owned Windows named pagefile section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShmAccess {
    ReadOnly,
    ReadWrite,
}

/// Decoded PCM payload read out of a shared-memory section.
#[derive(Debug, Clone)]
pub struct ShmPcmPayload {
    pub header: ShmPcmHeader,
    pub samples: Vec<f32>,
}

/// RAII handle to a mapped Windows anonymous pagefile-backed named section (`CreateFileMappingW` /
/// `OpenFileMappingW` + `MapViewOfFile`).
///
/// Automatically calls `UnmapViewOfFile` and `CloseHandle` on drop.
#[cfg(windows)]
pub struct NamedShm {
    name: String,
    handle: windows_sys::Win32::Foundation::HANDLE,
    view: windows_sys::Win32::System::Memory::MEMORY_MAPPED_VIEW_ADDRESS,
    mapped_len: usize,
    writable: bool,
}

#[cfg(windows)]
impl NamedShm {
    /// Creates a new anonymous pagefile-backed named section (`INVALID_HANDLE_VALUE` — zero SSD writes).
    pub fn create(name: &str, byte_len: usize) -> Result<Self, ShmError> {
        use std::ptr::null;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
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

        let wide = to_wide_null(name);
        let size_u64 = byte_len as u64;
        let size_hi = (size_u64 >> 32) as u32;
        let size_lo = (size_u64 & 0xFFFF_FFFF) as u32;

        // SAFETY: `INVALID_HANDLE_VALUE` creates an anonymous pagefile-backed section with no file on disk.
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                null(),
                PAGE_READWRITE,
                size_hi,
                size_lo,
                wide.as_ptr(),
            )
        };
        if handle.is_null() {
            return Err(ShmError::Os {
                op: "CreateFileMappingW",
                name: name.to_owned(),
                source: io::Error::last_os_error(),
            });
        }

        // SAFETY: `handle` is valid; map the requested length from offset 0.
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

        let actual_len = query_region_size(view.Value).max(byte_len);

        Ok(Self {
            name: name.to_owned(),
            handle,
            view,
            mapped_len: actual_len,
            writable: true,
        })
    }

    /// Opens an existing parent-owned Windows named pagefile section via `OpenFileMappingW`
    /// (zero SSD writes).
    pub fn open(name: &str, access: ShmAccess) -> Result<Self, ShmError> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{
            FILE_MAP_ALL_ACCESS, FILE_MAP_READ, MapViewOfFile, OpenFileMappingW,
        };

        validate_shm_name(name)?;
        let wide = to_wide_null(name);
        let desired = match access {
            ShmAccess::ReadOnly => FILE_MAP_READ,
            ShmAccess::ReadWrite => FILE_MAP_ALL_ACCESS,
        };

        // SAFETY: `wide` is NUL-terminated UTF-16.
        let handle = unsafe { OpenFileMappingW(desired, 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(ShmError::Os {
                op: "OpenFileMappingW",
                name: name.to_owned(),
                source: io::Error::last_os_error(),
            });
        }

        // SAFETY: `dwnumberofbytestomap = 0` maps the entire section from offset 0.
        let view = unsafe { MapViewOfFile(handle, desired, 0, 0, 0) };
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

        let mapped_len = query_region_size(view.Value);
        if mapped_len < SHM_HEADER_BYTES {
            let err = ShmError::MappingTooSmall {
                actual: mapped_len,
                required: SHM_HEADER_BYTES,
            };
            unsafe {
                windows_sys::Win32::System::Memory::UnmapViewOfFile(view);
                CloseHandle(handle);
            }
            return Err(err);
        }

        Ok(Self {
            name: name.to_owned(),
            handle,
            view,
            mapped_len,
            writable: access == ShmAccess::ReadWrite,
        })
    }

    /// Returns the validated section name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the total mapped byte length reported by Windows `VirtualQuery`.
    #[must_use]
    pub const fn mapped_len(&self) -> usize {
        self.mapped_len
    }

    /// Returns a read-only view of the mapped bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        // SAFETY: `self.view.Value` is non-null and mapped for at least `self.mapped_len` bytes
        // for the lifetime of `&self`.
        unsafe { std::slice::from_raw_parts(self.view.Value.cast::<u8>(), self.mapped_len) }
    }

    /// Returns a mutable view of the mapped bytes if opened with write access.
    pub fn as_bytes_mut(&mut self) -> Result<&mut [u8], ShmError> {
        if !self.writable {
            return Err(ShmError::InvalidHeader(format!(
                "shared-memory section {:?} was opened read-only",
                self.name
            )));
        }
        // SAFETY: `self.view.Value` is non-null, writable, and uniquely borrowed via `&mut self`.
        Ok(unsafe { std::slice::from_raw_parts_mut(self.view.Value.cast::<u8>(), self.mapped_len) })
    }

    /// Reads and validates the 128-byte [`ShmPcmHeader`] + `f32` PCM sample vector from this section.
    pub fn read_pcm(&self) -> Result<ShmPcmPayload, ShmError> {
        let bytes = self.as_bytes();
        let header = ShmPcmHeader::decode(bytes)?;
        let sample_count = header.sample_count()?;
        let payload_bytes = sample_count
            .checked_mul(size_of::<f32>())
            .ok_or_else(|| ShmError::InvalidHeader("payload byte length overflow".to_owned()))?;
        let required = SHM_HEADER_BYTES
            .checked_add(payload_bytes)
            .ok_or_else(|| ShmError::InvalidHeader("total mapping size overflow".to_owned()))?;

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

    /// Writes a 128-byte [`ShmPcmHeader`] + `f32` PCM samples into this writable section.
    pub fn write_pcm(&mut self, header: &ShmPcmHeader, samples: &[f32]) -> Result<(), ShmError> {
        let expected_samples = header.sample_count()?;
        if samples.len() != expected_samples {
            return Err(ShmError::InvalidHeader(format!(
                "PCM sample length {} does not match header num_frames({}) * channels({}) = {}",
                samples.len(),
                header.num_frames,
                header.channels,
                expected_samples
            )));
        }

        let payload_bytes = samples
            .len()
            .checked_mul(size_of::<f32>())
            .ok_or_else(|| ShmError::InvalidHeader("payload byte length overflow".to_owned()))?;
        let required = SHM_HEADER_BYTES
            .checked_add(payload_bytes)
            .ok_or_else(|| ShmError::InvalidHeader("total mapping size overflow".to_owned()))?;

        let mapped_len = self.mapped_len;
        if mapped_len < required {
            return Err(ShmError::MappingTooSmall {
                actual: mapped_len,
                required,
            });
        }

        let mut normalized_header = header.clone();
        normalized_header.version = SHM_HEADER_VERSION;
        normalized_header.payload_capacity_bytes = (mapped_len - SHM_HEADER_BYTES) as u64;
        let encoded_header = normalized_header.encode()?;

        let bytes = self.as_bytes_mut()?;
        bytes[..SHM_HEADER_BYTES].copy_from_slice(&encoded_header);
        let mut cursor = SHM_HEADER_BYTES;
        for &s in samples {
            bytes[cursor..cursor + 4].copy_from_slice(&s.to_le_bytes());
            cursor += 4;
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for NamedShm {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;

        // SAFETY: Both `view` and `handle` were successfully acquired in `create`/`open` and are
        // released once here in `Drop`.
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

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn query_region_size(ptr: *const core::ffi::c_void) -> usize {
    use std::mem::zeroed;
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};

    // SAFETY: `ptr` is a valid mapped view address.
    unsafe {
        let mut mbi: MEMORY_BASIC_INFORMATION = zeroed();
        let ret = VirtualQuery(ptr, &mut mbi, size_of::<MEMORY_BASIC_INFORMATION>());
        if ret == 0 { 0 } else { mbi.RegionSize }
    }
}

/// Non-Windows stub keeping cross-platform compilation clean.
#[cfg(not(windows))]
pub struct NamedShm;

#[cfg(not(windows))]
impl NamedShm {
    pub fn create(_name: &str, _byte_len: usize) -> Result<Self, ShmError> {
        Err(ShmError::UnsupportedPlatform)
    }

    pub fn open(_name: &str, _access: ShmAccess) -> Result<Self, ShmError> {
        Err(ShmError::UnsupportedPlatform)
    }

    pub fn read_pcm(&self) -> Result<ShmPcmPayload, ShmError> {
        Err(ShmError::UnsupportedPlatform)
    }

    pub fn write_pcm(&mut self, _header: &ShmPcmHeader, _samples: &[f32]) -> Result<(), ShmError> {
        Err(ShmError::UnsupportedPlatform)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_name_validation_enforces_local_lyricsync_prefix() {
        assert!(validate_shm_name("Local\\LyricSync_1234_abcdef0123456789").is_ok());
        assert!(validate_shm_name("Local\\LyricSync_").is_err());
        assert!(validate_shm_name("Global\\LyricSync_1234_abc").is_err());
        assert!(validate_shm_name("Local\\OtherApp_1234").is_err());
        assert!(validate_shm_name("Local\\LyricSync_bad/slash").is_err());
        assert!(validate_shm_name("Local\\LyricSync_bad\\sub").is_err());
    }

    #[test]
    fn shm_header_roundtrip_is_exact_128_bytes() {
        let hdr = ShmPcmHeader {
            version: SHM_HEADER_VERSION,
            stage: ShmPcmStage::RawInput,
            sample_rate: 44_100,
            channels: 2,
            layout: ShmPcmLayout::Interleaved,
            num_frames: 44_100,
            payload_capacity_bytes: 44_100 * 2 * 4,
            out_shm_name: Some("Local\\LyricSync_42_out99".to_owned()),
        };
        let encoded = hdr.encode().unwrap();
        assert_eq!(encoded.len(), SHM_HEADER_BYTES);
        let decoded = ShmPcmHeader::decode(&encoded).unwrap();
        assert_eq!(decoded, hdr);
    }

    #[cfg(windows)]
    #[test]
    fn windows_named_pagefile_mapping_zero_disk_roundtrip() {
        let name = format!("Local\\LyricSync_test_{}_roundtrip", std::process::id());
        let samples = vec![0.25_f32, -0.5, 0.75, -1.0, 0.125, 0.0];
        let total_bytes = ShmPcmHeader::total_mapping_bytes_for_samples(samples.len());

        let mut parent = NamedShm::create(&name, total_bytes).expect("create pagefile shm");
        let hdr = ShmPcmHeader {
            version: SHM_HEADER_VERSION,
            stage: ShmPcmStage::RawInput,
            sample_rate: 44_100,
            channels: 2,
            layout: ShmPcmLayout::Interleaved,
            num_frames: 3,
            payload_capacity_bytes: (samples.len() * 4) as u64,
            out_shm_name: None,
        };
        parent.write_pcm(&hdr, &samples).unwrap();

        // Open the same section via OpenFileMappingW (simulating worker subprocess)
        let mut child = NamedShm::open(&name, ShmAccess::ReadWrite).expect("open pagefile shm");
        let read_back = child.read_pcm().unwrap();
        assert_eq!(read_back.header.sample_rate, 44_100);
        assert_eq!(read_back.header.channels, 2);
        assert_eq!(read_back.header.num_frames, 3);
        assert_eq!(read_back.samples, samples);

        // Overwrite in-place with smaller 16 kHz mono vocals
        let vocals = vec![0.42_f32, -0.17];
        let out_hdr = ShmPcmHeader {
            version: SHM_HEADER_VERSION,
            stage: ShmPcmStage::SeparatedVocals16kMono,
            sample_rate: 16_000,
            channels: 1,
            layout: ShmPcmLayout::Interleaved,
            num_frames: 2,
            payload_capacity_bytes: 0,
            out_shm_name: None,
        };
        child.write_pcm(&out_hdr, &vocals).unwrap();
        drop(child);

        // Parent (or next aligner worker) reads isolated 16 kHz mono vocals back seamlessly
        let final_read = parent.read_pcm().unwrap();
        assert_eq!(final_read.header.stage, ShmPcmStage::SeparatedVocals16kMono);
        assert_eq!(final_read.header.sample_rate, 16_000);
        assert_eq!(final_read.header.channels, 1);
        assert_eq!(final_read.samples, vocals);
    }
}
