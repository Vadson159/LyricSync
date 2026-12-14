# LyricSync

Zero-click, 100% local karaoke (word-level) lyrics synchronization inside desktop Spotify for Windows.

## Highlights

- **Zero-Click Automatic Karaoke Sync**: Integrates directly into Spotify's native lyrics view. When a playing track lacks synced timings, LyricSync waits for a **2.5-second skip-debounce** and aligns lyrics automatically — with an instant **`Auto-Sync ON/OFF`** toggle in both the Spotify lyrics view and the Windows system tray.
- **100% Local, Low-Resource CPU Inference**: Pure Rust daemon and short-lived ONNX Runtime **CPU Execution Provider** workers (`max(1, physical_cores - 1)` threads, `BELOW_NORMAL` process priority). No Python, PyTorch, CUDA, DirectML, or `ffmpeg.exe`. Workers shut down automatically after 3 minutes idle so RAM returns to near zero.
- **All Languages Supported**: Forced alignment across 1,130+ languages (Latin, Cyrillic, Arabic/Hebrew RTL, Japanese, Korean, Chinese, Thai, Devanagari, and more) with multilingual tokenization, romanization, and word-level karaoke highlighting.
- **Self-Cleaning Cache & Zero Disk Clutter**:
  - Everything lives strictly under `%LOCALAPPDATA%\LyricSync\`.
  - **Zero `.log` files** on disk (bounded 32 KB in-memory diagnostic ring buffer).
  - **Zero `%TEMP%` audio dumps** (all audio decoding and vocal separation stay in RAM / pagefile-backed shared memory).
  - **Zero Spotify `localStorage` writes**.
  - Automatic cache maintenance: bounded 15 MiB SQLite LRU cache, 48-hour post-publish purge, orphan `.download` sweeps, and 30-day TTL eviction for optional Pass 2 models and lazy CJK dictionaries.
- **1-Click Per-User Install & Zero-Byte Uninstall (No UAC)**:
  - Runs strictly as your standard Windows user (`asInvoker`, refuses Administrator elevation so Spicetify never breaks).
  - Preserves existing Spicetify v2.x themes, colors, and extensions untouched — or silently installs Spicetify v2.x with `inject_css 0 replace_colors 0` (zero hover lag on high-refresh/multi-monitor setups) if not yet installed.
  - Registers cleanly in Windows **Settings -> Apps -> Installed Apps** and uninstalls to zero bytes without ever touching `explorer.exe` or Windows services.

## Quick Install (Windows)

> **Requirement**: Classic desktop Spotify (`%APPDATA%\Spotify\Spotify.exe`). The Microsoft Store version is not supported by Spicetify — if detected, setup will exit safely with clear switch instructions without modifying anything.

1. Download the latest `LyricSync-v*-windows-x64.zip` from **GitHub Releases** and extract the archive.
2. Double-click **`lyricsync-setup.exe`** (no UAC prompt).
3. Open Spotify's Lyrics view on any song.

### CLI & Unattended Setup Flags

```powershell
# Interactive 1-click install / repair / uninstall dialog
.\lyricsync-setup.exe

# Unattended per-user install or uninstall (no dialogs)
.\lyricsync-setup.exe --install --silent
.\lyricsync-setup.exe --uninstall --silent
```

To uninstall at any time, use **Windows Settings -> Apps -> Installed Apps -> LyricSync -> Uninstall**, or run `lyricsync-setup.exe --uninstall`.

## Building from Source

Requires Rust `1.85+` (`x86_64-pc-windows-msvc`):

```powershell
cargo check --workspace
cargo test --workspace
cargo clippy --workspace --all-targets
cargo build --release --workspace
```

See [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for the full architecture, security boundary (`127.0.0.1:47821..=47825` + 256-bit `X-LyricSync-Token`), and zero-disk IPC specification.

## License & Runtime Model Attribution

- **Source Code ([`LICENSE`](LICENSE))**: Licensed under the **MIT License**.
- **Forced-Alignment Model Weights (`CC-BY-NC-4.0`)**: The multilingual forced-alignment ONNX weights (**`mms-300m-1130-forced-aligner-ONNX`**, derived from Meta's Massively Multilingual Speech project) are **not included in this repository** and are never committed to git. They are downloaded on demand at runtime into `%LOCALAPPDATA%\LyricSync\cache\models\` from their upstream distribution under the **[Creative Commons Attribution-NonCommercial 4.0 International (`CC-BY-NC-4.0`)](https://creativecommons.org/licenses/by-nc/4.0/)** license. Use of those downloaded weights is subject to `CC-BY-NC-4.0` non-commercial terms.
- **Additional Runtime Components**: Optional Pass 2 vocal separation weights (`htdemucs-ft-vocals-onnx`), ONNX Runtime CPU (`onnxruntime.dll`), unpacked `yt-dlp`, and QuickJS-NG (`qjs.exe`) are distributed under their respective upstream open-source licenses and are not committed to this repository.
