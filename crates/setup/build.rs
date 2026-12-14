//! Embeds an `asInvoker` Windows application manifest into `lyricsync-setup.exe`.
//!
//! Without an embedded `requestedExecutionLevel level="asInvoker"` manifest, Windows Installer
//! Detection Technology triggers an automatic UAC elevation prompt for any binary whose filename
//! contains `"setup"`. Embedding this manifest guarantees strictly per-user, zero-UAC execution.

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=CARGO_MANIFEST_DIR");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_os == "windows" && target_env == "msvc" {
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
        let manifest_path = manifest_dir.join("app.manifest");
        println!("cargo:rustc-link-arg-bin=lyricsync-setup=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bin=lyricsync-setup=/MANIFESTINPUT:{}",
            manifest_path.display()
        );
    }
}
