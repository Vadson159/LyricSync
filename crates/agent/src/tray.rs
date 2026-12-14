//! Zero-clutter native Windows system tray icon (`Shell_NotifyIconW`) with minimal menu.
//!
//! Uses pure Win32 APIs directly (zero heavy GUI toolkit crates, zero external `.ico` files) so
//! `lyricsync-agent.exe` stays comfortably below 10 MB RAM at idle.
//!
//! Menu layout:
//! - Status line (`Idle` / `Auto-Syncing: <Artist - Track>`)
//! - Toggleable `Auto-Sync Enabled` (persisted in SQLite `settings`)
//! - `Clean Cache Now`
//! - `Copy Diagnostic Buffer` (copies last 200 events from 32 KB RAM ring buffer to clipboard)
//! - `Open Cache Folder` (`%LOCALAPPDATA%\LyricSync\`)
//! - Optional `Re-apply Spicetify (Spotify Updated)` (only shown when Spotify updated & wiped
//!   `xpui.spa`; NEVER kills Spotify automatically in the background)
//! - `Exit`

use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use lyricsync_core::{
    RuntimePaths, UpdateAvailableInfo, UpdateStatus, normalize_version_display,
};

use crate::assets::{AssetManager, SpotifyVersionStatus};
use crate::diag::DiagnosticBuffer;
use crate::orchestrator::TrayStatus;
use crate::settings::AgentStorage;
use crate::win_util::{copy_text_to_clipboard, open_folder_in_explorer};

/// Menu command IDs for the Win32 popup context menu.
pub const CMD_STATUS_LINE: usize = 1001;
pub const CMD_TOGGLE_AUTO_SYNC: usize = 1002;
pub const CMD_CLEAN_CACHE_NOW: usize = 1003;
pub const CMD_COPY_DIAGNOSTICS: usize = 1004;
pub const CMD_OPEN_CACHE_FOLDER: usize = 1005;
pub const CMD_REAPPLY_SPICETIFY: usize = 1006;
pub const CMD_EXIT: usize = 1007;
pub const CMD_CHECK_FOR_UPDATES: usize = 1008;
pub const CMD_INSTALL_UPDATE: usize = 1009;

/// Callback invoked from Win32 tray menu items (dispatched non-blockingly onto the async runtime).
pub type TrayActionCallback = Arc<dyn Fn() + Send + Sync>;

/// Mutable display state shared between the HTTP/orchestrator threads and the Win32 tray thread.
#[derive(Debug, Clone)]
pub struct TrayViewState {
    pub status: TrayStatus,
    pub auto_sync_enabled: bool,
    pub spotify_update: SpotifyVersionStatus,
    pub update_available: Option<UpdateAvailableInfo>,
    pub update_status: UpdateStatus,
    pub pending_balloon: Option<(String, String)>,
}

/// Computes `(label, command_id, enabled)` for the tray update menu item.
#[must_use]
pub fn update_menu_item_spec(
    available: Option<&UpdateAvailableInfo>,
    status: &UpdateStatus,
) -> (String, usize, bool) {
    match status {
        UpdateStatus::Checking => ("Checking for Updates...".to_owned(), CMD_CHECK_FOR_UPDATES, false),
        UpdateStatus::Downloading { progress } => (
            format!("Downloading Update ({progress}%)..."),
            CMD_INSTALL_UPDATE,
            false,
        ),
        UpdateStatus::Extracting => ("Extracting Update...".to_owned(), CMD_INSTALL_UPDATE, false),
        UpdateStatus::Applying => ("Applying Update...".to_owned(), CMD_INSTALL_UPDATE, false),
        UpdateStatus::Idle | UpdateStatus::Error { .. } => {
            if let Some(info) = available {
                let ver = normalize_version_display(&info.version);
                (
                    format!("Update Available (v{ver}) \u{2014} Install"),
                    CMD_INSTALL_UPDATE,
                    true,
                )
            } else {
                ("Check for Updates".to_owned(), CMD_CHECK_FOR_UPDATES, true)
            }
        }
    }
}

/// Shared controller bridging background tasks and the Win32 tray message loop.
pub struct TrayController {
    paths: RuntimePaths,
    storage: Arc<Mutex<AgentStorage>>,
    assets: Arc<AssetManager>,
    diag: Arc<DiagnosticBuffer>,
    view: Mutex<TrayViewState>,
    hwnd_raw: AtomicIsize,
    on_check_for_updates: Mutex<Option<TrayActionCallback>>,
    on_install_update: Mutex<Option<TrayActionCallback>>,
}

impl TrayController {
    /// Creates a new [`TrayController`] synchronized with SQLite `settings`.
    pub fn new(
        paths: RuntimePaths,
        storage: Arc<Mutex<AgentStorage>>,
        assets: Arc<AssetManager>,
        diag: Arc<DiagnosticBuffer>,
        initial_spotify_status: SpotifyVersionStatus,
    ) -> Arc<Self> {
        let auto_sync_enabled = storage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .load_settings()
            .map(|s| s.auto_sync_enabled)
            .unwrap_or(true);

        let initial_balloon = match &initial_spotify_status {
            SpotifyVersionStatus::Updated {
                current_version,
                xpui_wiped,
                ..
            } => {
                let ver_str = current_version.as_deref().unwrap_or("new version");
                let detail = if *xpui_wiped {
                    format!(
                        "Spotify updated to {ver_str} and reset Spicetify. Right-click tray icon to re-apply when ready."
                    )
                } else {
                    format!(
                        "Spotify updated to {ver_str}. Right-click tray icon if LyricSync needs Spicetify re-applied."
                    )
                };
                Some(("LyricSync — Spotify Updated".to_owned(), detail))
            }
            _ => None,
        };

        Arc::new(Self {
            paths,
            storage,
            assets,
            diag,
            view: Mutex::new(TrayViewState {
                status: TrayStatus::Idle,
                auto_sync_enabled,
                spotify_update: initial_spotify_status,
                update_available: None,
                update_status: UpdateStatus::Idle,
                pending_balloon: initial_balloon,
            }),
            hwnd_raw: AtomicIsize::new(0),
            on_check_for_updates: Mutex::new(None),
            on_install_update: Mutex::new(None),
        })
    }

    /// Registers async callbacks for `Check for Updates` and `Update Available — Install`.
    pub fn set_update_callbacks(
        &self,
        on_check: TrayActionCallback,
        on_install: TrayActionCallback,
    ) {
        *self
            .on_check_for_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(on_check);
        *self
            .on_install_update
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(on_install);
    }

    /// Updates cached app update availability & progress and refreshes the tray icon tooltip.
    pub fn set_update_state(
        &self,
        available: Option<UpdateAvailableInfo>,
        status: UpdateStatus,
    ) {
        {
            let mut guard = self.view.lock().unwrap_or_else(|e| e.into_inner());
            guard.update_available = available;
            guard.update_status = status;
        }
        self.request_tray_refresh();
    }

    /// Queues a non-intrusive system tray balloon notification and triggers an immediate refresh.
    pub fn queue_balloon(&self, title: impl Into<String>, body: impl Into<String>) {
        {
            let mut guard = self.view.lock().unwrap_or_else(|e| e.into_inner());
            guard.pending_balloon = Some((title.into(), body.into()));
        }
        self.request_tray_refresh();
    }

    /// Executes `Check for Updates` tray action (explicit user click).
    pub fn handle_check_for_updates(&self) {
        let cb = self
            .on_check_for_updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    /// Executes `Update Available (vX.Y.Z) — Install` tray action (explicit user click).
    pub fn handle_install_update(&self) {
        let cb = self
            .on_install_update
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            cb();
        }
    }

    /// Snapshot of current tray UI labels and toggle state.
    #[must_use]
    pub fn snapshot(&self) -> TrayViewState {
        self.view.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Updates the status line (`Idle` / `Auto-Syncing: <Artist - Track>`) and refreshes tooltip.
    pub fn set_status(&self, status: TrayStatus) {
        {
            let mut guard = self.view.lock().unwrap_or_else(|e| e.into_inner());
            guard.status = status;
        }
        self.request_tray_refresh();
    }

    /// Updates the displayed `Auto-Sync Enabled` checkmark (called when `POST /settings` changes it).
    pub fn set_auto_sync_enabled(&self, enabled: bool) {
        {
            let mut guard = self.view.lock().unwrap_or_else(|e| e.into_inner());
            guard.auto_sync_enabled = enabled;
        }
        self.request_tray_refresh();
    }

    /// Updates Spotify version detection status and optionally queues a non-intrusive balloon notice.
    pub fn set_spotify_update_status(&self, status: SpotifyVersionStatus) {
        let mut notify = false;
        {
            let mut guard = self.view.lock().unwrap_or_else(|e| e.into_inner());
            let newly_updated = matches!(status, SpotifyVersionStatus::Updated { .. })
                && !matches!(guard.spotify_update, SpotifyVersionStatus::Updated { .. });
            if newly_updated
                && let SpotifyVersionStatus::Updated {
                    ref current_version,
                    ..
                } = status
            {
                let ver = current_version.as_deref().unwrap_or("a newer version");
                guard.pending_balloon = Some((
                    "LyricSync — Spotify Updated".to_owned(),
                    format!(
                        "Spotify updated to {ver}. Right-click the LyricSync tray icon to re-apply Spicetify when convenient."
                    ),
                ));
                notify = true;
            }
            guard.spotify_update = status;
        }
        if notify {
            self.request_tray_refresh();
        }
    }

    /// Executes `Toggle Auto-Sync Enabled` menu action (persists into SQLite `settings`).
    pub fn handle_toggle_auto_sync(&self) -> bool {
        let new_val = {
            let storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
            match storage.toggle_auto_sync() {
                Ok(v) => v,
                Err(err) => {
                    self.diag
                        .error("tray", format!("Failed to toggle auto_sync_enabled: {err}"));
                    return self.snapshot().auto_sync_enabled;
                }
            }
        };
        {
            let mut guard = self.view.lock().unwrap_or_else(|e| e.into_inner());
            guard.auto_sync_enabled = new_val;
        }
        self.diag.info(
            "tray",
            format!(
                "Auto-Sync {}",
                if new_val { "Enabled" } else { "Disabled" }
            ),
        );
        self.request_tray_refresh();
        new_val
    }

    /// Executes `Clean Cache Now` menu action.
    pub fn handle_clean_cache_now(&self) -> u64 {
        let report = {
            let mut storage = self.storage.lock().unwrap_or_else(|e| e.into_inner());
            self.assets.run_maintenance(&mut storage)
        };
        match report {
            Ok(rep) => {
                let freed = rep.total_freed_bytes();
                let pretty = if freed < 1024 {
                    format!("{freed} B")
                } else if freed < 1024 * 1024 {
                    format!("{:.1} KB", freed as f64 / 1024.0)
                } else {
                    format!("{:.2} MB", freed as f64 / (1024.0 * 1024.0))
                };
                let msg = format!("Freed {pretty} of cached lyrics and stale assets.");
                {
                    let mut guard = self.view.lock().unwrap_or_else(|e| e.into_inner());
                    guard.pending_balloon = Some(("LyricSync Cache Cleaned".to_owned(), msg));
                }
                self.request_tray_refresh();
                freed
            }
            Err(err) => {
                self.diag
                    .error("tray", format!("Clean Cache Now failed: {err}"));
                0
            }
        }
    }

    /// Executes `Copy Diagnostic Buffer` menu action (last 200 events from 32 KB RAM ring buffer).
    pub fn handle_copy_diagnostics(&self) -> bool {
        let text = self.diag.format_for_clipboard();
        match copy_text_to_clipboard(&text) {
            Ok(()) => {
                self.diag
                    .info("tray", "Copied diagnostic ring buffer (up to 200 events) to clipboard");
                true
            }
            Err(err) => {
                self.diag
                    .error("tray", format!("Clipboard copy failed: {err}"));
                false
            }
        }
    }

    /// Executes `Open Cache Folder` menu action (`%LOCALAPPDATA%\LyricSync\`).
    pub fn handle_open_cache_folder(&self) -> bool {
        let root: PathBuf = self.paths.root().to_path_buf();
        match open_folder_in_explorer(&root) {
            Ok(()) => {
                self.diag
                    .info("tray", format!("Opened cache folder {}", root.display()));
                true
            }
            Err(err) => {
                self.diag
                    .error("tray", format!("Failed to open cache folder: {err}"));
                false
            }
        }
    }

    /// User-initiated Spicetify re-apply (ONLY runs when explicitly clicked by the user in the
    /// tray menu — NEVER invoked automatically or killing Spotify mid-song in the background).
    pub fn handle_user_reapply_spicetify(&self) {
        let diag = Arc::clone(&self.diag);
        diag.info(
            "spicetify",
            "User requested Spicetify re-apply from tray menu",
        );
        std::thread::spawn(move || {
            let mut cmd = std::process::Command::new("spicetify");
            cmd.arg("apply");
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            match cmd.output() {
                Ok(out) if out.status.success() => {
                    diag.info("spicetify", "spicetify apply completed successfully");
                }
                Ok(out) => {
                    diag.warn(
                        "spicetify",
                        format!("spicetify apply exited with {}", out.status),
                    );
                }
                Err(err) => {
                    diag.warn("spicetify", format!("spicetify apply failed to launch: {err}"));
                }
            }
        });
    }

    /// Signals the tray message loop to refresh icon tooltip / show pending balloon notification.
    pub fn request_tray_refresh(&self) {
        #[cfg(windows)]
        {
            let raw = self.hwnd_raw.load(Ordering::Relaxed);
            if raw != 0 {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        raw as windows_sys::Win32::Foundation::HWND,
                        WM_APP_REFRESH_TRAY,
                        0,
                        0,
                    );
                }
            }
        }
    }

    /// Requests the native tray message loop to exit cleanly.
    pub fn request_exit(&self) {
        #[cfg(windows)]
        {
            let raw = self.hwnd_raw.load(Ordering::Relaxed);
            if raw != 0 {
                unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                        raw as windows_sys::Win32::Foundation::HWND,
                        windows_sys::Win32::UI::WindowsAndMessaging::WM_CLOSE,
                        0,
                        0,
                    );
                }
            }
        }
    }

    fn take_pending_balloon(&self) -> Option<(String, String)> {
        self.view
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending_balloon
            .take()
    }
}

#[cfg(windows)]
const WM_TRAY_ICON: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_USER + 1;
#[cfg(windows)]
const WM_APP_REFRESH_TRAY: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_USER + 2;
#[cfg(windows)]
const TRAY_ICON_UID: u32 = 1;

/// Runs the native Win32 system tray event loop on the current thread until `Exit` is clicked.
#[cfg(windows)]
pub fn run_native_tray_loop(controller: Arc<TrayController>) -> std::io::Result<()> {
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{NIM_ADD, NIM_DELETE, Shell_NotifyIconW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyIcon, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW,
        MSG, RegisterClassExW, RegisterWindowMessageW, SetWindowLongPtrW, TranslateMessage,
        WNDCLASSEXW,
    };

    use crate::win_util::to_wide_null;

    let hinstance = unsafe { GetModuleHandleW(null()) };
    let class_name = to_wide_null("LyricSyncAgentTrayWindow");
    let window_title = to_wide_null("LyricSync Agent");

    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(tray_wnd_proc),
        hInstance: hinstance,
        lpszClassName: class_name.as_ptr(),
        ..unsafe { zeroed() }
    };
    unsafe {
        RegisterClassExW(&raw const wc);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        return Err(std::io::Error::last_os_error());
    }

    controller
        .hwnd_raw
        .store(hwnd as isize, Ordering::Relaxed);

    let hicon = create_embedded_tray_icon(hinstance);
    let taskbar_msg_name = to_wide_null("TaskbarCreated");
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };

    let ctx = Box::new(TrayWindowContext {
        controller: Arc::clone(&controller),
        hicon,
        taskbar_created_msg,
    });
    let ctx_ptr = Box::into_raw(ctx);
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
    }

    // Add system tray icon (`NIM_ADD`) with initial tooltip and any startup balloon notification.
    let initial_nid = build_notify_icon_data(hwnd, hicon, &controller, true);
    unsafe {
        Shell_NotifyIconW(NIM_ADD, &raw const initial_nid);
    }

    // Native Win32 blocking message loop (0% CPU while idle).
    let mut msg: MSG = unsafe { zeroed() };
    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        unsafe {
            TranslateMessage(&raw const msg);
            DispatchMessageW(&raw const msg);
        }
    }

    // Clean up tray icon, hidden window, icon handle, and heap context.
    let mut remove_nid: windows_sys::Win32::UI::Shell::NOTIFYICONDATAW = unsafe { zeroed() };
    remove_nid.cbSize = size_of::<windows_sys::Win32::UI::Shell::NOTIFYICONDATAW>() as u32;
    remove_nid.hWnd = hwnd;
    remove_nid.uID = TRAY_ICON_UID;
    unsafe {
        Shell_NotifyIconW(NIM_DELETE, &raw const remove_nid);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        DestroyWindow(hwnd);
    }
    controller.hwnd_raw.store(0, Ordering::Relaxed);

    let ctx_box = unsafe { Box::from_raw(ctx_ptr) };
    if !ctx_box.hicon.is_null() {
        unsafe {
            DestroyIcon(ctx_box.hicon);
        }
    }

    Ok(())
}

#[cfg(windows)]
struct TrayWindowContext {
    controller: Arc<TrayController>,
    hicon: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
    taskbar_created_msg: u32,
}

#[cfg(windows)]
unsafe extern "system" fn tray_wnd_proc(
    hwnd: windows_sys::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows_sys::Win32::Foundation::WPARAM,
    lparam: windows_sys::Win32::Foundation::LPARAM,
) -> windows_sys::Win32::Foundation::LRESULT {
    use windows_sys::Win32::UI::Shell::{NIM_ADD, NIM_MODIFY, Shell_NotifyIconW};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DefWindowProcW, GWLP_USERDATA, GetWindowLongPtrW, PostQuitMessage, WM_CLOSE, WM_COMMAND,
        WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONUP, WM_RBUTTONUP,
    };

    let ctx_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayWindowContext;

    if !ctx_ptr.is_null() {
        let ctx = unsafe { &*ctx_ptr };

        if msg == ctx.taskbar_created_msg && ctx.taskbar_created_msg != 0 {
            let nid = build_notify_icon_data(hwnd, ctx.hicon, &ctx.controller, false);
            unsafe {
                Shell_NotifyIconW(NIM_ADD, &raw const nid);
            }
            return 0;
        }

        if msg == WM_APP_REFRESH_TRAY {
            let nid = build_notify_icon_data(hwnd, ctx.hicon, &ctx.controller, true);
            unsafe {
                Shell_NotifyIconW(NIM_MODIFY, &raw const nid);
            }
            return 0;
        }

        if msg == WM_TRAY_ICON {
            let event = (lparam as u32) & 0xFFFF;
            if event == WM_RBUTTONUP || event == WM_CONTEXTMENU || event == WM_LBUTTONUP {
                show_tray_context_menu(hwnd, &ctx.controller);
                return 0;
            }
        }

        if msg == WM_COMMAND {
            let cmd_id = wparam & 0xFFFF;
            match cmd_id {
                CMD_TOGGLE_AUTO_SYNC => {
                    ctx.controller.handle_toggle_auto_sync();
                }
                CMD_CLEAN_CACHE_NOW => {
                    ctx.controller.handle_clean_cache_now();
                }
                CMD_COPY_DIAGNOSTICS => {
                    ctx.controller.handle_copy_diagnostics();
                }
                CMD_OPEN_CACHE_FOLDER => {
                    ctx.controller.handle_open_cache_folder();
                }
                CMD_REAPPLY_SPICETIFY => {
                    ctx.controller.handle_user_reapply_spicetify();
                }
                CMD_CHECK_FOR_UPDATES => {
                    ctx.controller.handle_check_for_updates();
                }
                CMD_INSTALL_UPDATE => {
                    ctx.controller.handle_install_update();
                }
                CMD_EXIT => {
                    unsafe {
                        PostQuitMessage(0);
                    }
                }
                _ => {}
            }
            return 0;
        }
    }

    if msg == WM_CLOSE || msg == WM_DESTROY {
        unsafe {
            PostQuitMessage(0);
        }
        return 0;
    }

    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

#[cfg(windows)]
fn show_tray_context_menu(
    hwnd: windows_sys::Win32::Foundation::HWND,
    controller: &TrayController,
) {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, MF_CHECKED, MF_GRAYED,
        MF_SEPARATOR, MF_STRING, MF_UNCHECKED, PostMessageW, SetForegroundWindow, TPM_BOTTOMALIGN,
        TPM_LEFTALIGN, TPM_RIGHTBUTTON, TrackPopupMenu, WM_NULL,
    };

    use crate::win_util::to_wide_null;

    let snap = controller.snapshot();
    let hmenu = unsafe { CreatePopupMenu() };
    if hmenu.is_null() {
        return;
    }

    let status_text = to_wide_null(&snap.status.menu_label());
    let auto_sync_text = to_wide_null("Auto-Sync Enabled");
    let clean_text = to_wide_null("Clean Cache Now");
    let copy_diag_text = to_wide_null("Copy Diagnostic Buffer");
    let open_dir_text = to_wide_null("Open Cache Folder");
    let reapply_text = to_wide_null("Re-apply Spicetify (Spotify Updated)");
    let (update_label, update_cmd, update_enabled) =
        update_menu_item_spec(snap.update_available.as_ref(), &snap.update_status);
    let update_text = to_wide_null(&update_label);
    let exit_text = to_wide_null("Exit");

    unsafe {
        AppendMenuW(hmenu, MF_STRING | MF_GRAYED, CMD_STATUS_LINE, status_text.as_ptr());
        AppendMenuW(hmenu, MF_SEPARATOR, 0, null());

        let auto_flags = MF_STRING
            | if snap.auto_sync_enabled {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
        AppendMenuW(hmenu, auto_flags, CMD_TOGGLE_AUTO_SYNC, auto_sync_text.as_ptr());
        AppendMenuW(hmenu, MF_STRING, CMD_CLEAN_CACHE_NOW, clean_text.as_ptr());
        AppendMenuW(hmenu, MF_STRING, CMD_COPY_DIAGNOSTICS, copy_diag_text.as_ptr());
        AppendMenuW(hmenu, MF_STRING, CMD_OPEN_CACHE_FOLDER, open_dir_text.as_ptr());

        AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
        let update_flags = MF_STRING | if update_enabled { 0 } else { MF_GRAYED };
        AppendMenuW(hmenu, update_flags, update_cmd, update_text.as_ptr());

        if matches!(snap.spotify_update, SpotifyVersionStatus::Updated { .. }) {
            AppendMenuW(hmenu, MF_STRING, CMD_REAPPLY_SPICETIFY, reapply_text.as_ptr());
        }

        AppendMenuW(hmenu, MF_SEPARATOR, 0, null());
        AppendMenuW(hmenu, MF_STRING, CMD_EXIT, exit_text.as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(
            hmenu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            null_mut(),
        );
        // Required per Win32 docs so the popup menu dismisses cleanly on outside clicks.
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(hmenu);
    }
}

#[cfg(windows)]
fn build_notify_icon_data(
    hwnd: windows_sys::Win32::Foundation::HWND,
    hicon: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
    controller: &TrayController,
    include_pending_balloon: bool,
) -> windows_sys::Win32::UI::Shell::NOTIFYICONDATAW {
    use std::mem::{size_of, zeroed};
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NOTIFYICONDATAW,
    };

    let snap = controller.snapshot();
    let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ICON_UID;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY_ICON;
    nid.hIcon = hicon;

    let tooltip = format!("LyricSync — {}", snap.status.menu_label());
    write_wide_fixed(&tooltip, &mut nid.szTip);

    if include_pending_balloon
        && let Some((title, body)) = controller.take_pending_balloon()
    {
        nid.uFlags |= NIF_INFO;
        nid.dwInfoFlags = NIIF_INFO;
        write_wide_fixed(&title, &mut nid.szInfoTitle);
        write_wide_fixed(&body, &mut nid.szInfo);
    }

    nid
}

#[cfg(windows)]
fn write_wide_fixed(src: &str, dst: &mut [u16]) {
    if dst.is_empty() {
        return;
    }
    let max_units = dst.len() - 1;
    let mut idx = 0;
    for unit in src.encode_utf16() {
        if idx >= max_units {
            break;
        }
        dst[idx] = unit;
        idx += 1;
    }
    dst[idx] = 0;
}

/// Generates a minimal crisp 16x16 Spotify-green music badge icon purely in memory (zero `.ico`
/// files on disk, zero external image decoder crates).
#[cfg(windows)]
fn create_embedded_tray_icon(
    hinstance: windows_sys::Win32::Foundation::HINSTANCE,
) -> windows_sys::Win32::UI::WindowsAndMessaging::HICON {
    use std::ptr::null_mut;
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIcon, IDI_APPLICATION, LoadIconW};

    // 16x16 BGRA XOR bitmap + 1bpp AND mask (32 bytes = 16 rows * 2 bytes).
    let mut xor_bits = [0u8; 16 * 16 * 4];
    let mut and_mask = [0xFFu8; 16 * 2];

    for y in 0..16usize {
        for x in 0..16usize {
            let dx = x as f32 - 7.5;
            let dy = y as f32 - 7.5;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= 7.2 {
                // Clear AND mask bit -> opaque pixel.
                let byte_idx = y * 2 + (x / 8);
                let bit = 7 - (x % 8);
                and_mask[byte_idx] &= !(1u8 << bit);

                // Simple crisp white note stem/bars inside Spotify-green circle (#1DB954).
                let is_glyph = (x == 9 && (3..=10).contains(&y))
                    || (y == 3 && (9..=12).contains(&x))
                    || ((5..=8).contains(&x) && (9..=12).contains(&y));

                let off = (y * 16 + x) * 4;
                if is_glyph {
                    xor_bits[off] = 0xFF; // B
                    xor_bits[off + 1] = 0xFF; // G
                    xor_bits[off + 2] = 0xFF; // R
                    xor_bits[off + 3] = 0xFF; // A
                } else {
                    xor_bits[off] = 0x54; // B
                    xor_bits[off + 1] = 0xB9; // G
                    xor_bits[off + 2] = 0x1D; // R
                    xor_bits[off + 3] = 0xFF; // A
                }
            }
        }
    }

    let icon = unsafe {
        CreateIcon(
            hinstance,
            16,
            16,
            1,
            32,
            and_mask.as_ptr(),
            xor_bits.as_ptr(),
        )
    };
    if !icon.is_null() {
        return icon;
    }

    unsafe { LoadIconW(null_mut(), IDI_APPLICATION) }
}

#[cfg(not(windows))]
pub fn run_native_tray_loop(_controller: Arc<TrayController>) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assets::AssetCatalog;
    use crate::orchestrator::SyncTrigger;

    #[test]
    fn tray_controller_toggles_auto_sync_and_formats_status_labels() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        paths.ensure_dirs().unwrap();
        let storage = Arc::new(Mutex::new(AgentStorage::open_from_paths(&paths).unwrap()));
        let diag = Arc::new(DiagnosticBuffer::new());
        let assets = Arc::new(
            AssetManager::new(paths.clone(), AssetCatalog::default(), Arc::clone(&diag)).unwrap(),
        );

        let ctrl = TrayController::new(
            paths,
            Arc::clone(&storage),
            assets,
            diag,
            SpotifyVersionStatus::Unknown,
        );

        assert_eq!(ctrl.snapshot().status.menu_label(), "Idle");
        assert!(ctrl.snapshot().auto_sync_enabled);

        ctrl.set_status(TrayStatus::Syncing {
            artist: "Daft Punk".to_owned(),
            track: "Instant Crush".to_owned(),
            trigger: SyncTrigger::Auto,
        });
        assert_eq!(
            ctrl.snapshot().status.menu_label(),
            "Auto-Syncing: Daft Punk - Instant Crush"
        );

        assert!(!ctrl.handle_toggle_auto_sync());
        assert!(!storage.lock().unwrap().load_settings().unwrap().auto_sync_enabled);

        assert!(ctrl.handle_toggle_auto_sync());
        assert!(storage.lock().unwrap().load_settings().unwrap().auto_sync_enabled);

        // Verify tray update menu item labels across idle, available, and active states.
        assert_eq!(
            update_menu_item_spec(None, &UpdateStatus::Idle),
            ("Check for Updates".to_owned(), CMD_CHECK_FOR_UPDATES, true)
        );
        let avail = UpdateAvailableInfo {
            version: "0.2.0".to_owned(),
            notes: "Release notes".to_owned(),
        };
        assert_eq!(
            update_menu_item_spec(Some(&avail), &UpdateStatus::Idle),
            (
                "Update Available (v0.2.0) \u{2014} Install".to_owned(),
                CMD_INSTALL_UPDATE,
                true
            )
        );
        assert_eq!(
            update_menu_item_spec(Some(&avail), &UpdateStatus::downloading(45)),
            (
                "Downloading Update (45%)...".to_owned(),
                CMD_INSTALL_UPDATE,
                false
            )
        );
    }
}
