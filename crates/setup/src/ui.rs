//! Native Win32 token-elevation check, zero-console-flash message boxes, and optional parent
//! console attachment for CLI flags.

use crate::SetupError;

/// User selection from a 3-button Win32 confirmation dialog (`MB_YESNOCANCEL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum YesNoCancel {
    Yes,
    No,
    Cancel,
}

/// Encodes a Rust `&str` as a NUL-terminated UTF-16 `Vec<u16>` for Win32 `*W` APIs.
#[cfg(windows)]
#[must_use]
pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Checks whether the current process token is elevated (Administrator / UAC elevated).
///
/// Always called as Step 1 so `lyricsync-setup.exe` refuses Administrator execution cleanly
/// before touching any files, processes, or registry keys.
pub fn is_running_elevated() -> Result<bool, SetupError> {
    #[cfg(windows)]
    {
        use std::io;
        use std::mem::{size_of, zeroed};
        use std::ptr::null_mut;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::Security::{
            GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
        };
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut token = null_mut();
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok == 0 {
            return Err(SetupError::Os {
                op: "OpenProcessToken",
                source: io::Error::last_os_error(),
            });
        }

        let mut elevation: TOKEN_ELEVATION = unsafe { zeroed() };
        let mut ret_len: u32 = 0;
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                (&raw mut elevation).cast(),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
        };
        let err = if ok == 0 {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        unsafe {
            CloseHandle(token);
        }

        if let Some(source) = err {
            return Err(SetupError::Os {
                op: "GetTokenInformation(TokenElevation)",
                source,
            });
        }

        Ok(elevation.TokenIsElevated != 0)
    }

    #[cfg(not(windows))]
    {
        Ok(false)
    }
}

/// Attaches to the parent console if launched from an existing terminal (`cmd.exe` / PowerShell).
///
/// Does nothing when launched from Explorer or Windows "Installed Apps" (zero console flash).
pub fn attach_parent_console_if_available() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Displays an informational dialog in interactive mode, or prints to stdout in silent/CLI mode.
pub fn show_info(title: &str, message: &str, silent: bool) {
    if silent {
        println!("{title}: {message}");
        return;
    }
    #[cfg(windows)]
    {
        use std::ptr::null_mut;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MessageBoxW,
        };
        let w_title = to_wide_null(title);
        let w_msg = to_wide_null(message);
        unsafe {
            MessageBoxW(
                null_mut(),
                w_msg.as_ptr(),
                w_title.as_ptr(),
                MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
            );
        }
    }
    #[cfg(not(windows))]
    {
        println!("{title}: {message}");
    }
}

/// Displays an error dialog in interactive mode, or prints to stderr in silent/CLI mode.
pub fn show_error(title: &str, message: &str, silent: bool) {
    if silent {
        eprintln!("{title}: {message}");
        return;
    }
    #[cfg(windows)]
    {
        use std::ptr::null_mut;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MessageBoxW,
        };
        let w_title = to_wide_null(title);
        let w_msg = to_wide_null(message);
        unsafe {
            MessageBoxW(
                null_mut(),
                w_msg.as_ptr(),
                w_title.as_ptr(),
                MB_OK | MB_ICONERROR | MB_SETFOREGROUND,
            );
        }
    }
    #[cfg(not(windows))]
    {
        eprintln!("{title}: {message}");
    }
}

/// Prompts the user with a native Yes/No dialog (`MB_YESNO | MB_ICONQUESTION`).
#[must_use]
pub fn ask_yes_no(title: &str, message: &str) -> bool {
    #[cfg(windows)]
    {
        use std::ptr::null_mut;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IDYES, MB_ICONQUESTION, MB_SETFOREGROUND, MB_YESNO, MessageBoxW,
        };
        let w_title = to_wide_null(title);
        let w_msg = to_wide_null(message);
        let rc = unsafe {
            MessageBoxW(
                null_mut(),
                w_msg.as_ptr(),
                w_title.as_ptr(),
                MB_YESNO | MB_ICONQUESTION | MB_SETFOREGROUND,
            )
        };
        rc == IDYES
    }
    #[cfg(not(windows))]
    {
        let _ = (title, message);
        false
    }
}

/// Prompts the user with a native Yes/No/Cancel dialog (`MB_YESNOCANCEL | MB_ICONQUESTION`).
#[must_use]
pub fn ask_yes_no_cancel(title: &str, message: &str) -> YesNoCancel {
    #[cfg(windows)]
    {
        use std::ptr::null_mut;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            IDNO, IDYES, MB_ICONQUESTION, MB_SETFOREGROUND, MB_YESNOCANCEL, MessageBoxW,
        };
        let w_title = to_wide_null(title);
        let w_msg = to_wide_null(message);
        let rc = unsafe {
            MessageBoxW(
                null_mut(),
                w_msg.as_ptr(),
                w_title.as_ptr(),
                MB_YESNOCANCEL | MB_ICONQUESTION | MB_SETFOREGROUND,
            )
        };
        if rc == IDYES {
            YesNoCancel::Yes
        } else if rc == IDNO {
            YesNoCancel::No
        } else {
            YesNoCancel::Cancel
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (title, message);
        YesNoCancel::Cancel
    }
}
