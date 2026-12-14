//! `lyricsync-agent` — zero-clutter loopback HTTP daemon, Windows system tray agent,
//! single-task worker supervisor, parent-owned shared memory broker, and resumable asset manager.

pub mod assets;
pub mod diag;
pub mod orchestrator;
pub mod server;
pub mod settings;
pub mod tray;
pub mod updater;
pub mod win_util;
