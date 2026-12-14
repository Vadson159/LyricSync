//! 1-click per-user installer and uninstaller (NO UAC / NO Administrator privileges) for LyricSync.
//!
//! Supports:
//! - Interactive 1-click GUI/message-box flow (double-click `lyricsync-setup.exe`)
//! - CLI flags: `--install`, `--uninstall`, `--silent`, `--source <dir>`, `--help`, `--version`

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;

use lyricsync_core::RuntimePaths;
use lyricsync_setup::deploy::RemovalOutcome;
use lyricsync_setup::flow::{run_install, run_uninstall, run_update};
use lyricsync_setup::ui::{
    YesNoCancel, ask_yes_no, ask_yes_no_cancel, attach_parent_console_if_available,
    is_running_elevated, show_error, show_info,
};
use lyricsync_setup::{CliAction, SetupError, parse_cli_args};

const HELP_TEXT: &str = "\
LyricSync 1-Click Per-User Setup (No UAC)

USAGE:
  lyricsync-setup.exe [OPTIONS]

OPTIONS:
  --install         Install or repair LyricSync for the current Windows user
  --update          In-place update (replaces binaries & UI only; preserves all user data)
  --uninstall       Completely uninstall LyricSync (zero-byte clean removal)
  --silent, -s      Suppress all dialogs (must be combined with --install, --update, or --uninstall)
  --source <DIR>    Override source release directory containing binaries and spicetify-app/
  --wait-pid <PID>  Wait up to 10s for this agent PID to exit before applying --update
  --version, -V     Print version information
  --help, -h        Show this help message
";

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if !raw_args.is_empty() {
        attach_parent_console_if_available();
    }

    let opts = match parse_cli_args(&raw_args) {
        Ok(o) => o,
        Err(err) => {
            show_error("LyricSync Setup", &err.to_string(), !raw_args.is_empty());
            return ExitCode::from(2);
        }
    };

    match opts.action {
        CliAction::Help => {
            show_info("LyricSync Setup — Help", HELP_TEXT, !raw_args.is_empty());
            return ExitCode::SUCCESS;
        }
        CliAction::Version => {
            let ver = format!("lyricsync-setup {}", env!("CARGO_PKG_VERSION"));
            show_info("LyricSync Setup", &ver, !raw_args.is_empty());
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    // Refuse Administrator immediately in EVERY mode before showing any install/uninstall choice.
    match is_running_elevated() {
        Ok(true) => {
            show_error(
                "LyricSync Setup — Administrator Not Allowed",
                &SetupError::RunningElevated.to_string(),
                opts.silent,
            );
            return ExitCode::from(2);
        }
        Err(err) => {
            show_error("LyricSync Setup", &err.to_string(), opts.silent);
            return ExitCode::FAILURE;
        }
        Ok(false) => {}
    }

    let self_exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            show_error(
                "LyricSync Setup",
                &format!("Failed to locate setup executable: {err}"),
                opts.silent,
            );
            return ExitCode::FAILURE;
        }
    };

    let source_dir: PathBuf = opts.source_dir.unwrap_or_else(|| {
        self_exe
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    });

    let chosen_action = match opts.action {
        CliAction::Install => CliAction::Install,
        CliAction::Update => CliAction::Update,
        CliAction::Uninstall => {
            if !opts.silent {
                let confirmed = ask_yes_no(
                    "Uninstall LyricSync",
                    "Remove LyricSync completely from your user account?\n\n\
                     • Stops LyricSync and cleans Spotify/Spicetify integration\n\
                     • Preserves any Spicetify themes & extensions you already had\n\
                     • Deletes %LOCALAPPDATA%\\LyricSync\\ and per-user registry entries\n\n\
                     Continue with uninstall?",
                );
                if !confirmed {
                    return ExitCode::SUCCESS;
                }
            }
            CliAction::Uninstall
        }
        CliAction::Interactive => {
            let already_installed = RuntimePaths::resolve()
                .ok()
                .is_some_and(|p| p.install_manifest_path().is_file());

            if already_installed {
                match ask_yes_no_cancel(
                    "LyricSync Setup",
                    "LyricSync is already installed for your user account.\n\n\
                     • Click YES to Repair / Upgrade LyricSync (keeps your auth key & cache)\n\
                     • Click NO to Uninstall LyricSync completely\n\
                     • Click CANCEL to exit",
                ) {
                    YesNoCancel::Yes => CliAction::Install,
                    YesNoCancel::No => CliAction::Uninstall,
                    YesNoCancel::Cancel => return ExitCode::SUCCESS,
                }
            } else {
                let confirmed = ask_yes_no(
                    "Install LyricSync",
                    "Install LyricSync for your Windows user account? (No Administrator / No UAC)\n\n\
                     • Installs strictly under %LOCALAPPDATA%\\LyricSync\\\n\
                     • Registers the LyricSync Spicetify Custom App & Now Playing sidebar card\n\
                     • Starts the lightweight LyricSync background tray agent",
                );
                if !confirmed {
                    return ExitCode::SUCCESS;
                }
                CliAction::Install
            }
        }
        CliAction::Help | CliAction::Version => unreachable!(),
    };

    match chosen_action {
        CliAction::Install => match run_install(&source_dir, &self_exe) {
            Ok(summary) => {
                let spicetify_note = if summary.installed_spicetify_by_us {
                    format!(
                        "Installed Spicetify v{} (low-overhead mode: inject_css=0, replace_colors=0).",
                        summary.spicetify_version
                    )
                } else {
                    format!(
                        "Integrated with your existing Spicetify v{} (themes & extensions preserved).",
                        summary.spicetify_version
                    )
                };
                show_info(
                    "LyricSync Installed",
                    &format!(
                        "LyricSync is installed and running in your system tray!\n\n\
                         Location: {}\n\
                         {}\n\n\
                         Open Spotify's Lyrics view on any track to enjoy automatic word-level karaoke sync.",
                        summary.install_root.display(),
                        spicetify_note
                    ),
                    opts.silent,
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                show_error("LyricSync Install Failed", &err.to_string(), opts.silent);
                ExitCode::FAILURE
            }
        },
        CliAction::Update => match run_update(&source_dir, &self_exe, opts.wait_pid) {
            Ok(_summary) => ExitCode::SUCCESS,
            Err(err) => {
                show_error("LyricSync Update Failed", &err.to_string(), opts.silent);
                ExitCode::FAILURE
            }
        },
        CliAction::Uninstall => match run_uninstall() {
            Ok(summary) => {
                let cleanup_note = match &summary.removal_outcome {
                    RemovalOutcome::RemovedImmediately => {
                        "All LyricSync files were completely removed (0 bytes remaining)."
                            .to_owned()
                    }
                    RemovalOutcome::RenamedForRunOnce { tombstone_dir, .. } => format!(
                        "Install directory cleared immediately (safe to reinstall right away).\n\
                         Locked binary staged to {} for one-shot cleanup on next sign-in.",
                        tombstone_dir.display()
                    ),
                };
                let spicetify_note = if summary.removed_spicetify {
                    "Restored Spotify and removed Spicetify CLI."
                } else {
                    "Removed only the LyricSync Custom App and sidebar extension (your Spicetify themes & other extensions remain intact)."
                };
                show_info(
                    "LyricSync Uninstalled",
                    &format!("LyricSync has been uninstalled.\n\n{spicetify_note}\n{cleanup_note}"),
                    opts.silent,
                );
                ExitCode::SUCCESS
            }
            Err(err) => {
                show_error("LyricSync Uninstall Failed", &err.to_string(), opts.silent);
                ExitCode::FAILURE
            }
        },
        _ => ExitCode::SUCCESS,
    }
}
