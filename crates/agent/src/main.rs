//! Zero-clutter native Windows system tray agent (`lyricsync-agent.exe`).
//!
//! Lifecycle:
//! 1. Acquire `Local\LyricSyncAgentSingleton` mutex (duplicate launches exit cleanly with code 0).
//! 2. Initialize `%LOCALAPPDATA%\LyricSync\` dirs, 32 KB in-memory diagnostic ring buffer (zero
//!    `.log` files), SQLite `cache.sqlite` + `settings` table, and persistent 256-bit `auth.key`.
//! 3. Bind strictly to `127.0.0.1` on the first free port in `47821..=47825`.
//! 4. Run startup cache/asset maintenance, non-intrusive Spotify version check, and schedule
//!    24-hour maintenance + weekly atomic `yt-dlp_win.zip` update checks + 3-minute warm aligner
//!    worker TTL reaping.
//! 5. Run the lightweight Win32 system tray event loop until the user selects `Exit`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lyricsync_core::RuntimePaths;
use lyricsync_agent::assets::{AssetCatalog, AssetManager, MAINTENANCE_INTERVAL};
use lyricsync_agent::diag::DiagnosticBuffer;
use lyricsync_agent::orchestrator::{CancelRequest, OrchestratorConfig, SyncOrchestrator};
use lyricsync_agent::server::{BoundLoopbackServer, ServerState, load_or_create_auth_token};
use lyricsync_agent::settings::{AgentCliAction, AgentStorage, parse_agent_cli_args};
use lyricsync_agent::tray::{TrayController, run_native_tray_loop};
use lyricsync_agent::updater::{
    STARTUP_UPDATE_CHECK_DELAY, UPDATE_CHECK_INTERVAL, UpdateManager,
};
use lyricsync_agent::win_util::{SingleInstanceMutex, SingleInstanceOutcome};
use tokio::sync::watch;

fn main() -> ExitCode {
    // 0. Handle one-off CLI flags (e.g. `--set-groq-key <KEY>`) BEFORE acquiring the singleton
    //    mutex so keys can be updated even while the background tray agent is running.
    match parse_agent_cli_args(std::env::args().skip(1)) {
        Ok(AgentCliAction::SetGroqKey(key)) => {
            let paths = match RuntimePaths::resolve() {
                Ok(p) => p,
                Err(err) => {
                    eprintln!("lyricsync-agent: failed to resolve runtime paths: {err}");
                    return ExitCode::FAILURE;
                }
            };
            if let Err(err) = paths.ensure_dirs() {
                eprintln!("lyricsync-agent: failed to create runtime dirs: {err}");
                return ExitCode::FAILURE;
            }
            let storage = match AgentStorage::open_from_paths(&paths) {
                Ok(s) => s,
                Err(err) => {
                    eprintln!("lyricsync-agent: failed to open cache.sqlite: {err}");
                    return ExitCode::FAILURE;
                }
            };
            return match storage.set_groq_api_key(&key) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("lyricsync-agent: failed to save groq_api_key: {err}");
                    return ExitCode::FAILURE;
                }
            };
        }
        Ok(AgentCliAction::RunDaemon) => {}
        Err(err) => {
            eprintln!("lyricsync-agent: {err}");
            return ExitCode::FAILURE;
        }
    }

    // 1. Single-instance mutex (`Local\LyricSyncAgentSingleton`): exit cleanly on duplicate launch.
    let _singleton_guard = match SingleInstanceMutex::acquire_default() {
        Ok(SingleInstanceOutcome::Acquired(guard)) => guard,
        Ok(SingleInstanceOutcome::AlreadyRunning) => return ExitCode::SUCCESS,
        Err(_) => return ExitCode::FAILURE,
    };

    // 2. Resolve strictly under `%LOCALAPPDATA%\LyricSync\`.
    let paths = match RuntimePaths::resolve() {
        Ok(p) => p,
        Err(_) => return ExitCode::FAILURE,
    };
    if paths.ensure_dirs().is_err() {
        return ExitCode::FAILURE;
    }

    let diag = Arc::new(DiagnosticBuffer::new());
    diag.info(
        "agent",
        format!(
            "Starting lyricsync-agent v{} (pid={})",
            env!("CARGO_PKG_VERSION"),
            std::process::id()
        ),
    );

    let storage = match AgentStorage::open_from_paths(&paths) {
        Ok(s) => Arc::new(Mutex::new(s)),
        Err(err) => {
            diag.error("storage", format!("Failed to open cache.sqlite: {err}"));
            return ExitCode::FAILURE;
        }
    };

    let auth_token = match load_or_create_auth_token(&paths.auth_key_path()) {
        Ok(tok) => tok,
        Err(err) => {
            diag.error("auth", format!("Failed to load auth.key: {err}"));
            return ExitCode::FAILURE;
        }
    };

    let assets = match AssetManager::new(paths.clone(), AssetCatalog::default(), Arc::clone(&diag))
    {
        Ok(a) => Arc::new(a),
        Err(err) => {
            diag.error("assets", format!("Failed to initialize AssetManager: {err}"));
            return ExitCode::FAILURE;
        }
    };

    let updater = match UpdateManager::new(paths.clone(), Arc::clone(&diag)) {
        Ok(u) => u,
        Err(err) => {
            diag.error("updater", format!("Failed to initialize UpdateManager: {err}"));
            return ExitCode::FAILURE;
        }
    };

    // 3. Startup hygiene: sweep leftover `cache\staging\` (after verifying no `setup.exe --update`
    //    is still active), sweep orphan `*.download`, remove obsolete dict folders, run DB cleanup.
    let staging_clean_on_boot = updater.sweep_staging_dir_if_idle();
    {
        let mut guard = storage.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) = assets.run_maintenance(&mut guard) {
            diag.warn("maintenance", format!("Startup maintenance warning: {err}"));
        }
    }

    // 4. Non-intrusive Spotify version check (NEVER kills Spotify in the background).
    let initial_spotify_status = assets.check_spotify_version();

    let orchestrator = match SyncOrchestrator::new(
        paths.clone(),
        Arc::clone(&storage),
        Arc::clone(&assets),
        Arc::clone(&diag),
        OrchestratorConfig::default(),
    ) {
        Ok(o) => o,
        Err(err) => {
            diag.error("orchestrator", format!("Failed to initialize orchestrator: {err}"));
            return ExitCode::FAILURE;
        }
    };

    let tray_controller = TrayController::new(
        paths.clone(),
        Arc::clone(&storage),
        Arc::clone(&assets),
        Arc::clone(&diag),
        initial_spotify_status,
    );

    // Wire tray status line & settings checkmark updates cleanly.
    {
        let tray_ref = Arc::clone(&tray_controller);
        orchestrator.set_tray_callback(Arc::new(move |status| {
            tray_ref.set_status(status);
        }));
    }

    // 5. Compact 2-worker Tokio runtime to stay well below 10 MB RAM idle.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("lyricsync-io")
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => return ExitCode::FAILURE,
    };

    let bound_server = match runtime.block_on(BoundLoopbackServer::bind_default_range()) {
        Ok(b) => b,
        Err(err) => {
            diag.error("http", format!("Failed to bind 127.0.0.1:47821..=47825: {err}"));
            return ExitCode::FAILURE;
        }
    };

    let server_state = Arc::new(ServerState {
        auth_token,
        port: bound_server.port(),
        storage: Arc::clone(&storage),
        orchestrator: Arc::clone(&orchestrator),
        updater: Arc::clone(&updater),
        diag: Arc::clone(&diag),
        on_settings_changed: Mutex::new(None),
        inflight_translations: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
    });
    {
        let tray_ref = Arc::clone(&tray_controller);
        server_state.set_settings_changed_callback(Arc::new(move |settings| {
            tray_ref.set_auto_sync_enabled(settings.auto_sync_enabled);
        }));
    }

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Wire updater <-> tray menu and graceful self-shutdown on user-triggered update handoff.
    {
        let tray_ref = Arc::clone(&tray_controller);
        updater.set_state_changed_callback(Arc::new(move |available, status| {
            tray_ref.set_update_state(available, status);
        }));
    }
    {
        let orch_ref = Arc::clone(&orchestrator);
        let tray_ref = Arc::clone(&tray_controller);
        let shut_tx = shutdown_tx.clone();
        updater.set_shutdown_callback(Arc::new(move || {
            orch_ref.cancel_sync(CancelRequest {
                job_id: None,
                track_uri: None,
                user_initiated: false,
            });
            let _ = shut_tx.send(true);
            tray_ref.request_exit();
        }));
    }
    {
        let rt_handle_check = runtime.handle().clone();
        let updater_check = Arc::clone(&updater);
        let tray_check = Arc::clone(&tray_controller);
        let rt_handle_install = runtime.handle().clone();
        let updater_install = Arc::clone(&updater);

        tray_controller.set_update_callbacks(
            Arc::new(move || {
                let u = Arc::clone(&updater_check);
                let t = Arc::clone(&tray_check);
                rt_handle_check.spawn(async move {
                    match u.check_for_update(true).await {
                        Ok(Some(manifest)) => {
                            let ver = lyricsync_core::normalize_version_display(&manifest.version);
                            t.queue_balloon(
                                format!("LyricSync v{ver} Available"),
                                "Right-click the LyricSync tray icon or click the Spotify header pill to install.",
                            );
                        }
                        Ok(None) => {
                            t.queue_balloon(
                                "LyricSync Is Up to Date",
                                format!("You are running the latest version (v{}).", u.current_version()),
                            );
                        }
                        Err(err) => {
                            t.queue_balloon(
                                "LyricSync Update Check Failed",
                                err.to_string(),
                            );
                        }
                    }
                });
            }),
            Arc::new(move || {
                let u = Arc::clone(&updater_install);
                rt_handle_install.spawn(async move {
                    let _ = u.trigger_update_async();
                });
            }),
        );
    }

    // If a staging `lyricsync-setup.exe --update` was still tearing down at the exact instant we
    // launched, retry sweeping `cache\staging\` cleanly once it exits.
    if !staging_clean_on_boot {
        let updater_sweep = Arc::clone(&updater);
        let mut rx = shutdown_rx.clone();
        runtime.spawn(async move {
            for _ in 0..20 {
                tokio::select! {
                    _ = rx.changed() => {
                        if *rx.borrow() {
                            return;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                }
                if updater_sweep.sweep_staging_dir_if_idle() {
                    return;
                }
            }
        });
    }

    // Spawn non-blocking GitHub Releases auto-check (10s startup delay + every 24h).
    // NEVER installs or restarts Spotify automatically — only surfaces availability.
    {
        let updater_bg = Arc::clone(&updater);
        let mut rx = shutdown_rx.clone();
        runtime.spawn(async move {
            tokio::select! {
                _ = rx.changed() => {
                    if *rx.borrow() {
                        return;
                    }
                }
                _ = tokio::time::sleep(STARTUP_UPDATE_CHECK_DELAY) => {}
            }
            let _ = updater_bg.check_for_update(false).await;

            let mut daily = tokio::time::interval(UPDATE_CHECK_INTERVAL);
            daily.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            daily.tick().await;

            loop {
                tokio::select! {
                    _ = rx.changed() => {
                        if *rx.borrow() {
                            break;
                        }
                    }
                    _ = daily.tick() => {
                        let _ = updater_bg.sweep_staging_dir_if_idle();
                        let _ = updater_bg.check_for_update(false).await;
                    }
                }
            }
        });
    }

    // 6. Spawn loopback HTTP server on Tokio runtime.
    let http_shutdown = shutdown_rx.clone();
    runtime.spawn(async move {
        bound_server.serve(server_state, http_shutdown).await;
    });

    // 7. Spawn warm Pass 1 aligner 3-minute idle TTL watchdog (checks every 15 seconds).
    {
        let orch = Arc::clone(&orchestrator);
        let mut rx = shutdown_rx.clone();
        runtime.spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(15));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = rx.changed() => {
                        if *rx.borrow() {
                            break;
                        }
                    }
                    _ = ticker.tick() => {
                        orch.reap_idle_worker_if_expired().await;
                    }
                }
            }
        });
    }

    // 8. Spawn 24-hour scheduled maintenance, weekly atomic yt-dlp update check, and periodic
    //    non-intrusive Spotify version check.
    {
        let assets_bg = Arc::clone(&assets);
        let storage_bg = Arc::clone(&storage);
        let orch_bg = Arc::clone(&orchestrator);
        let tray_bg = Arc::clone(&tray_controller);
        let diag_bg = Arc::clone(&diag);
        let mut rx = shutdown_rx.clone();

        runtime.spawn(async move {
            let cancel_flag = AtomicBool::new(false);

            // Initial non-blocking weekly yt-dlp update check shortly after startup (when idle).
            tokio::select! {
                _ = rx.changed() => {
                    if *rx.borrow() {
                        return;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
            if !orch_bg.is_busy()
                && let Err(err) = assets_bg
                    .check_and_update_yt_dlp(&storage_bg, false, &cancel_flag)
                    .await
            {
                diag_bg.warn("yt-dlp", format!("Weekly update check skipped/failed: {err}"));
            }

            let mut daily = tokio::time::interval(MAINTENANCE_INTERVAL);
            daily.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // Skip immediate first tick since startup maintenance already ran.
            daily.tick().await;

            loop {
                tokio::select! {
                    _ = rx.changed() => {
                        if *rx.borrow() {
                            break;
                        }
                    }
                    _ = daily.tick() => {
                        {
                            let mut st = storage_bg.lock().unwrap_or_else(|e| e.into_inner());
                            let _ = assets_bg.run_maintenance(&mut st);
                        }
                        let sp_status = assets_bg.check_spotify_version();
                        tray_bg.set_spotify_update_status(sp_status);

                        if !orch_bg.is_busy() {
                            let _ = assets_bg
                                .check_and_update_yt_dlp(&storage_bg, false, &cancel_flag)
                                .await;
                        }
                    }
                }
            }
        });
    }

    // 9. Run native Win32 system tray loop on the main thread until Exit.
    let tray_result = run_native_tray_loop(Arc::clone(&tray_controller));

    // 10. Clean shutdown: stop HTTP server and terminate any running worker subprocesses cleanly.
    let _ = shutdown_tx.send(true);
    runtime.block_on(orchestrator.shutdown_all());
    runtime.shutdown_timeout(Duration::from_secs(2));

    match tray_result {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
