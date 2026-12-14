# LyricSync Architecture (v16)

LyricSync is a 100% local, low-resource, 1-click karaoke (word-level) lyrics synchronization tool for desktop Spotify on Windows supporting all languages.

## 1. Core Design Invariants

- **Zero external heavy runtimes**: Pure Rust workspace + ONNX Runtime C-API (CPU Execution Provider only) + pure JavaScript Spicetify Custom App (no bundler, no JSX). No Python, PyTorch, CUDA, DirectML, or `ffmpeg.exe`.
- **Zero runtime disk clutter**:
  - Every persistent runtime artifact lives strictly under `%LOCALAPPDATA%\LyricSync\`.
  - **Zero `.log` files on disk**: Diagnostics are held exclusively in a bounded in-memory ring buffer inside `lyricsync-agent`.
  - **Zero `%TEMP%` audio dumps**: Audio capture, resampling, vocal separation, and forced alignment operate entirely in RAM or anonymous pagefile-backed shared memory.
  - **Zero `localStorage` writes in Spotify**: The Spicetify Custom App keeps ephemeral state in memory and reads configuration injected at install time.

## 2. Repository & Workspace Layout

```text
.
├── Cargo.toml                  # Workspace root (edition 2024, resolver 2, LTO thin, strip)
├── LICENSE                     # MIT License (source code)
├── docs/
│   └── ARCHITECTURE.md         # v16 architecture specification
├── spicetify-app/
│   └── manifest.json           # Pure JS Spicetify Custom App (no bundler/JSX)
└── crates/
    ├── core/                   # Shared types, protocol schemas, IPC naming, cache contracts
    ├── text/                   # Multilingual normalization, script detection, alignment tokenization
    ├── audio/                  # Pure-Rust Windows audio capture, decoding, resampling, PCM buffers
    ├── worker/                 # Short-lived ONNX Runtime CPU-EP worker subprocess
    ├── agent/                  # Local HTTP daemon, worker supervisor, 3-tier self-cleaning cache
    └── setup/                  # 1-click per-user installer & uninstaller (no UAC)
```

## 3. Transport & Local Security Boundary

```text
Spotify Desktop (Spicetify Custom App — pure JS)
        │
        │  Direct loopback fetch() (CORS + PNA preflight)
        │  HTTP -> http://127.0.0.1:47821..47825
        │  Origin: https://xpui.app.spotify.com
        │  Header: X-LyricSync-Token: <256-bit hex secret>
        ▼
lyricsync-agent (127.0.0.1 loopback-only HTTP server)
```

- **Client Transport**: The Spicetify Custom App talks to the local agent directly via `fetch()` against `http://127.0.0.1:47821–47825` (with `credentials: "omit"` and zero `localStorage` persistence). It intentionally avoids `Spicetify.CosmosAsync` for loopback traffic because Spicetify on Spotify ≥ 1.2.31 rewrites non-Spotify URLs through an external CORS proxy and drops custom request headers. The agent responds to CORS / Private Network Access `OPTIONS` preflights strictly for `Origin: https://xpui.app.spotify.com`. Native Spotify `color-lyrics` lookups are the only external calls made from `spicetify-app` (via `CosmosAsync` / `Platform.LyricsAPI`); all third-party lyrics providers run inside the Rust backend so Spotify's CSP never blocks them.
- **Deterministic Port Range**: `lyricsync-agent` binds strictly to `127.0.0.1` on the first available port in `47821–47825`. The active port is discovered within the same bounded range by the Spicetify client.
- **256-Bit Authentication Token**: Setup generates a cryptographically random 256-bit secret stored strictly under `%LOCALAPPDATA%\LyricSync\` and embedded into the installed Spicetify Custom App bundle. Every request must present a matching `X-LyricSync-Token` header checked in constant time; missing or mismatched tokens receive `401 Unauthorized`.
- **Foreign-`Origin` Rejection**: Any request containing an untrusted/foreign `Origin` header (e.g., from a web browser attempting localhost CSRF or DNS-rebinding attacks) is immediately rejected with `403 Forbidden`, alongside strict `Host` validation (`127.0.0.1:<port>`).

## 3.5. Concurrent Multi-Provider `/resolve` Cascade

Before invoking any local AI alignment, `spicetify-app` fetches Spotify's native `color-lyrics` (rendering `LINE_SYNCED` or `UNSYNCED` immediately for zero perceived latency) and sends `POST /resolve` (`TrackMetadata`, optional `isrc`, and optional parsed `spotify_lyrics`) to `lyricsync-agent`:

1. **Local Cache First**: `POST /resolve` checks SQLite `lyrics_cache` (plus persisted `track_offsets`) and a bounded in-memory LRU cache (`128` entries, 15-minute TTL) first.
2. **Concurrent External Fan-Out (`crates/text`)**: Within a bounded ~5s total timeout, `MultiProviderResolver` queries external providers concurrently with strict metadata verification (normalized title + artist similarity + `±3s` duration tolerance, `±2s` for iTunes Search, and the anti-translation/script guard):
   - **`lrc.red`** (`/s/{isrc}.ttml` and `/search.json`, honoring `Retry-After` on `429`/`503` with mandatory attribution)
   - **`Unison`** (`GET /lyrics`, keyless, in-memory `ETag`/`If-None-Match` cache with mandatory provider + submitter attribution)
   - **`Better Lyrics API`** (`api.betterlyrics.org` + fallback `lyrics-api.boidu.dev`, querying `/getLyrics`, `/qq/getLyrics`, and `/kugou/getLyrics` independently)
   - **`Apple Music`** (iTunes Search `±2s` match -> Paxsenix `/apple-music/lyrics?id=...` only)
   - **`LRCLIB`** (`/api/get` & `/api/search`: `lyricsfile`, `syncedLyrics`, `plainLyrics`)
   - **`KuGou` & `NetEase`** (direct Base64 LRC / YRC word-timed fallbacks)
3. **Strict Quality Selection**: Candidates (including native Spotify `color-lyrics`) are ranked strictly by **`WordSynced / Syllable > LineSynced > Static`**, breaking synced ties by `LocalCache > lrc.red > Apple Music > Unison > Better Lyrics > Spotify > LRCLIB > NetEase > KuGou` and static ties by `Spotify UNSYNCED > Apple Music > lrc.red > Unison > Better Lyrics > LRCLIB`.
4. **Local AI Fallback & Attribution/Publish Isolation**:
   - If `POST /resolve` returns `status: "synced"`, the UI renders live karaoke immediately (with clickable provider attribution credits when present) and skips local AI alignment completely. Pre-synced third-party lyrics are **never** re-published to LRCLIB.
   - Only when `POST /resolve` returns `status: "static"` or `"not_found"` does `spicetify-app` wait its 2.5s playback debounce and trigger `POST /sync`, reusing the resolved static text directly without re-fetching. Only locally aligned lyrics pass through the 5-factor LRCLIB auto-publish gate.

## 4. v16 Pipeline & Worker Subprocess Lifecycle

To keep Spotify playback glitch-free and idle RAM consumption near zero, heavy ML inference never lives permanently inside `lyricsync-agent`. Instead, `lyricsync-agent` supervises short-lived `lyricsync-worker` subprocesses.

```text
                         lyricsync-agent (parent)
                                   │
             owns pagefile-backed CreateFileMapping handle:
                 Local\LyricSync_<pid>_<rand128>
                  ┌────────────────┴────────────────┐
                  │                                 │
                  ▼                                 ▼
   Pass 2 Worker (optional)                Aligner Worker
   htdemucs-ft-vocals-onnx         mms-300m-1130-forced-aligner-ONNX
   • writes isolated vocal PCM      • reads vocal PCM directly from shm
   • exits after 3-min idle TTL     • emits word/char timing offsets
                                    • exits after 3-min idle TTL
```

### Worker Execution Constraints

- **Process Priority**: Spawned with Windows `BELOW_NORMAL_PRIORITY_CLASS` so Spotify audio rendering and foreground applications always retain scheduling priority.
- **CPU Thread Budget**: ONNX Runtime CPU Execution Provider sessions cap intra-op threads to `max(1, physical_cores - 1)`, preventing full-system CPU starvation on low-core machines.
- **3-Minute Idle TTL**: Workers remain warm briefly to amortize model-load cost across consecutive tracks, then terminate cleanly after 3 minutes of inactivity so Windows reclaims 100% of ONNX Runtime arenas and model memory.
- **No `optimized_model_filepath` Duplicate**: ONNX Runtime graph optimization executes purely in memory; `optimized_model_filepath` is never set so no duplicate `.ort` / `.onnx` model copies are ever written to disk.

### Zero-Disk IPC Between Pass 2 and Aligner

- When Pass 2 vocal separation (`htdemucs-ft-vocals-onnx`) is invoked prior to alignment, the parent `lyricsync-agent` creates an anonymous pagefile-backed file mapping via Win32 `CreateFileMappingW(INVALID_HANDLE_VALUE, ...)` named:
  ```text
  Local\LyricSync_<pid>_<rand128>
  ```
  where `<pid>` is the parent agent's process ID and `<rand128>` is 128 bits of CSPRNG hex scoped to the active Windows logon session (`Local\`).
- Pass 2 opens the mapping by name and writes isolated vocal PCM frames directly into shared memory.
- The `aligner` worker (`mms-300m-1130-forced-aligner-ONNX`) then maps the exact same named section read-only to compute multilingual forced alignment against normalized tokens from `crates/text`.
- Because `lyricsync-agent` owns the section handle for the job lifetime, Pass 2 can terminate or release memory before `aligner` starts without touching the filesystem. Closing the parent handle immediately releases the mapping back to Windows.

## 5. Self-Cleaning 3-Tier Cache & Runtime Layout

All runtime files reside strictly under `%LOCALAPPDATA%\LyricSync\`:

```text
%LOCALAPPDATA%\LyricSync\
├── bin\        # lyricsync-agent.exe, lyricsync-worker.exe, lyricsync-setup.exe, onnxruntime.dll
├── models\     # Runtime-fetched ONNX models (verified SHA-256; atomic .download -> .onnx rename)
├── cache\      # SQLite alignment database (bounded size + TTL + automatic LRU eviction)
└── config\     # Per-install auth token & active configuration
```

### 3-Tier Cache Design

1. **Tier 1 — In-Memory Hot Cache (RAM)**:
   - Bounded LRU cache inside `lyricsync-agent` for active and recently played tracks, enabling instant seeks and replays with zero disk reads.
   - Paired with an in-memory diagnostic ring buffer (no `.log` files written to disk).
2. **Tier 2 — Persistent Alignment Cache (SQLite in `%LOCALAPPDATA%\LyricSync\cache\`)**:
   - Stores compact synchronized karaoke timing payloads keyed by track identifier and lyrics/model revision hash.
   - Self-cleaning: enforces hard byte-size and entry-age ceilings via automatic LRU/TTL eviction and incremental vacuuming on startup and background maintenance ticks.
3. **Tier 3 — Managed Model Store & Ephemeral Inference Buffers**:
   - Models are downloaded lazily on first use into `%LOCALAPPDATA%\LyricSync\models\` using `.download` staging files with SHA-256 verification and atomic rename. Any orphaned `.download` artifacts from interrupted runs are automatically purged on agent startup.
   - Raw audio and separated vocal stems exist strictly in RAM / `Local\LyricSync_<pid>_<rand128>` pagefile mappings and are discarded immediately after alignment completes.

## 6. 1-Click Per-User Install & Uninstall (No UAC)

`lyricsync-setup` executes completely within the current Windows user context with **no Administrator elevation and no UAC prompt**:

- **Install**:
  1. Creates `%LOCALAPPDATA%\LyricSync\` (`bin/`, `models/`, `cache/`, `config/`) and deploys the compiled Rust binaries and ONNX Runtime CPU DLL.
  2. Generates the 256-bit `X-LyricSync-Token` and installs the pure-JS Spicetify Custom App under the user's Spicetify `CustomApps` directory, registering it via `spicetify config custom_apps lyricsync` and applying cleanly.
  3. Registers per-user auto-start under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` and launches `lyricsync-agent`.
- **Uninstall**:
  1. Gracefully stops `lyricsync-agent` and any active `lyricsync-worker` subprocesses.
  2. Removes the `HKCU\...\Run` entry.
  3. Unregisters and removes the Spicetify Custom App cleanly.
  4. Deletes `%LOCALAPPDATA%\LyricSync\` in its entirety, leaving zero leftover files, registry keys, or Spotify `localStorage` entries.

## 7. Licensing & Runtime Model Weights Notice

- **Source Code (`MIT`)**: All source code in this repository is licensed under the MIT License (see [`LICENSE`](../LICENSE)).
- **Runtime-Downloaded Model Weights (`CC-BY-NC-4.0`)**: The multilingual forced-alignment model weights (**`mms-300m-1130-forced-aligner-ONNX`**, derived from Meta's Massively Multilingual Speech project) are **not included in this repository and are never committed to git** (enforced by `.gitignore`). They are downloaded on demand at runtime into `%LOCALAPPDATA%\LyricSync\models\` directly from their upstream distribution under the **Creative Commons Attribution-NonCommercial 4.0 International (`CC-BY-NC-4.0`)** license. Users are responsible for complying with the `CC-BY-NC-4.0` non-commercial terms when using those downloaded weights.
- **Additional Runtime Artifacts**: `htdemucs-ft-vocals-onnx` (vocal separation) and the ONNX Runtime CPU shared library are likewise fetched separately at runtime under their respective upstream open-source licenses and never committed to git.
