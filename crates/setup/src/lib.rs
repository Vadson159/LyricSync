//! 1-click per-user installer and uninstaller (NO UAC / NO Administrator privileges) for LyricSync.

pub mod deploy;
pub mod flow;
pub mod manifest;
pub mod process;
pub mod registry;
pub mod spicetify;
pub mod spotify;
pub mod ui;

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// CLI action requested by command-line arguments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliAction {
    /// Interactive 1-click GUI/message-box flow (default when double-clicked).
    Interactive,
    /// Explicit install (`--install`).
    Install,
    /// Explicit in-place update (`--update --source <dir> --wait-pid <pid>`).
    Update,
    /// Explicit uninstall (`--uninstall`).
    Uninstall,
    /// Print CLI help (`--help` / `-h`).
    Help,
    /// Print version (`--version` / `-V`).
    Version,
}

/// Parsed command-line options for `lyricsync-setup.exe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupOptions {
    pub action: CliAction,
    pub silent: bool,
    pub source_dir: Option<PathBuf>,
    pub wait_pid: Option<u32>,
}

/// Parses command-line arguments (excluding `argv[0]`).
pub fn parse_cli_args<I, S>(args: I) -> Result<SetupOptions, SetupError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut action: Option<CliAction> = None;
    let mut silent = false;
    let mut source_dir: Option<PathBuf> = None;
    let mut wait_pid: Option<u32> = None;

    let set_action = |current: &mut Option<CliAction>, next: CliAction| -> Result<(), SetupError> {
        if let Some(prev) = *current
            && prev != next
        {
            return Err(SetupError::InvalidArgs(
                "cannot combine --install, --update, and --uninstall".to_owned(),
            ));
        }
        *current = Some(next);
        Ok(())
    };

    let parse_pid = |raw: &str| -> Result<u32, SetupError> {
        let pid = raw.trim().parse::<u32>().map_err(|_| {
            SetupError::InvalidArgs(format!("invalid --wait-pid value: {raw:?}"))
        })?;
        if pid == 0 {
            return Err(SetupError::InvalidArgs(
                "--wait-pid must be a positive process ID".to_owned(),
            ));
        }
        Ok(pid)
    };

    let mut iter = args.into_iter();
    while let Some(arg_ref) = iter.next() {
        let arg = arg_ref.as_ref();
        match arg {
            "--install" | "/install" => {
                set_action(&mut action, CliAction::Install)?;
            }
            "--update" | "/update" => {
                set_action(&mut action, CliAction::Update)?;
            }
            "--uninstall" | "/uninstall" => {
                set_action(&mut action, CliAction::Uninstall)?;
            }
            "--silent" | "-s" | "/S" | "/silent" => {
                silent = true;
            }
            "--source" => {
                let val = iter.next().ok_or_else(|| {
                    SetupError::InvalidArgs("--source requires a directory path".to_owned())
                })?;
                source_dir = Some(PathBuf::from(val.as_ref()));
            }
            "--wait-pid" => {
                let val = iter.next().ok_or_else(|| {
                    SetupError::InvalidArgs("--wait-pid requires a process ID".to_owned())
                })?;
                wait_pid = Some(parse_pid(val.as_ref())?);
            }
            "--help" | "-h" | "/?" => {
                return Ok(SetupOptions {
                    action: CliAction::Help,
                    silent,
                    source_dir,
                    wait_pid,
                });
            }
            "--version" | "-V" => {
                return Ok(SetupOptions {
                    action: CliAction::Version,
                    silent,
                    source_dir,
                    wait_pid,
                });
            }
            other => {
                if let Some(rest) = other.strip_prefix("--source=") {
                    source_dir = Some(PathBuf::from(rest));
                } else if let Some(rest) = other.strip_prefix("--wait-pid=") {
                    wait_pid = Some(parse_pid(rest)?);
                } else {
                    return Err(SetupError::InvalidArgs(format!(
                        "unrecognized argument: {other:?}"
                    )));
                }
            }
        }
    }

    let resolved_action = match action {
        Some(a) => a,
        None if silent => {
            return Err(SetupError::InvalidArgs(
                "--silent must be combined with --install, --update, or --uninstall".to_owned(),
            ));
        }
        None => CliAction::Interactive,
    };

    Ok(SetupOptions {
        action: resolved_action,
        silent,
        source_dir,
        wait_pid,
    })
}

/// Errors returned by `lyricsync-setup`.
#[derive(Debug, Error)]
pub enum SetupError {
    #[error(
        "LyricSync Setup cannot run as Administrator.\n\n\
         Spicetify and desktop Spotify live strictly inside your standard Windows user profile \
         (%APPDATA% / %LOCALAPPDATA%), and running elevated breaks Spicetify.\n\n\
         Nothing was modified. Please close this dialog and run lyricsync-setup.exe normally \
         without Administrator privileges."
    )]
    RunningElevated,

    #[error(
        "Microsoft Store version of Spotify detected.\n\n\
         Spicetify only supports the classic desktop version of Spotify.\n\
         Nothing was modified. To switch:\n\
         1. Uninstall Spotify from Windows Settings -> Apps -> Installed Apps.\n\
         2. Download the classic desktop installer from https://www.spotify.com/download/windows/\n\
         3. Open Spotify and sign in once, then run lyricsync-setup.exe again."
    )]
    MicrosoftStoreSpotifyDetected,

    #[error(
        "Classic desktop Spotify was not found at {0}.\n\n\
         Please install classic desktop Spotify from https://www.spotify.com/download/windows/, \
         open it and sign in once, then run lyricsync-setup.exe again."
    )]
    SpotifyNotFound(PathBuf),

    #[error(
        "Spotify preferences file was not found at {0}.\n\n\
         Please launch desktop Spotify and sign in at least once so Spotify initializes its \
         profile, then run lyricsync-setup.exe again."
    )]
    SpotifyPrefsMissing(PathBuf),

    #[error(
        "Incompatible Spicetify v3+ installation detected (version {version}).\n\n\
         LyricSync requires Spicetify v2.x; Spicetify v3 uses a different layout.\n\
         Nothing was modified."
    )]
    IncompatibleSpicetifyV3 { version: String },

    #[error(
        "Unsupported Spicetify version {version} detected (Spicetify v2.x is required).\n\
         Nothing was modified."
    )]
    UnsupportedSpicetifyVersion { version: String },

    #[error("failed to parse Spicetify version from `spicetify -v` output: {raw:?}")]
    SpicetifyVersionParse { raw: String },

    #[error("failed to install Spicetify CLI v2.x: {reason}")]
    SpicetifyInstallFailed { reason: String },

    #[error("Spicetify command failed (`{cmd}`): {detail}")]
    SpicetifyExec { cmd: String, detail: String },

    #[error(
        "Required LyricSync release files are missing from {searched_dir}:\n  - {}\n\n\
         Please extract the entire LyricSync release ZIP archive before running lyricsync-setup.exe.",
        missing.join("\n  - ")
    )]
    MissingPayload {
        missing: Vec<String>,
        searched_dir: PathBuf,
    },

    #[error("required environment variable `{0}` is missing or empty")]
    MissingEnvVar(&'static str),

    #[error("invalid command-line arguments: {0}")]
    InvalidArgs(String),

    #[error("failed to parse manifest at {path}: {reason}")]
    ManifestParse { path: PathBuf, reason: String },

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("Windows API `{op}` failed: {source}")]
    Os {
        op: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("{message}")]
    Internal { message: String },
}
