/* global Spicetify, getLyricSyncToken */
/**
 * LyricSync — Unified Zero-Click Karaoke Lyrics Custom App for Spicetify.
 *
 * Pure ES2020+ JavaScript (`Spicetify.React.createElement`, no JSX, no bundler,
 * no external CDNs, zero browser storage writes, zero global token exposure).
 */

function render() {
  return __lyricsyncRender();
}

const __lyricsyncRender = (function () {
  "use strict";

  // ============================================================================
  // Constants
  // ============================================================================

  const APP_ROUTE = "/lyricsync";
  const AGENT_HOST = "127.0.0.1";
  const AGENT_PORTS = [47821, 47822, 47823, 47824, 47825];
  const TOKEN_HEADER = "X-LyricSync-Token";
  const TOKEN_PLACEHOLDER = "__LYRICSYNC_TOKEN_PLACEHOLDER__";

  const AUTO_SYNC_DEBOUNCE_MS = 2500;
  const STATUS_POLL_INTERVAL_MS = 300;
  const UPDATE_POLL_INTERVAL_MS = 500;
  const UPDATE_HEALTH_RECHECK_DELAY_MS = 15000;
  const MAX_AUTO_SYNC_DURATION_MS = 12 * 60 * 1000;
  const OFFSET_STEP_MS = 100;
  const USER_SCROLL_HOLD_MS = 4000;
  const NAV_HOOK_GUARD = Symbol.for("lyricsync.navigationHook.v1");
  const SETTINGS_SYNC_EVENT = "lyricsync:settings-changed";
  const DEFAULT_GROQ_API_BASE = "https://api.groq.com/openai/v1";
  const DEFAULT_GROQ_MODEL = "openai/gpt-oss-120b";

  const TRANSLATE_LANGUAGES = [
    { code: "ru", label: "RU", name: "Russian" },
    { code: "en", label: "EN", name: "English" },
    { code: "pl", label: "PL", name: "Polish" },
    { code: "es", label: "ES", name: "Spanish" },
    { code: "uk", label: "UK", name: "Ukrainian" },
    { code: "de", label: "DE", name: "German" },
    { code: "fr", label: "FR", name: "French" },
    { code: "ja", label: "JA", name: "Japanese" },
    { code: "ko", label: "KO", name: "Korean" },
    { code: "zh", label: "ZH", name: "Chinese" },
  ];

  const GROQ_MODEL_PRESETS = [
    { id: "openai/gpt-oss-120b", label: "GPT-OSS 120B (Default)" },
    { id: "qwen/qwen3.8-27b", label: "Qwen 3.8 27B" },
    { id: "openai/gpt-oss-20b", label: "GPT-OSS 20B (Fast)" },
  ];

  const FONT_PRESETS = [
    { id: "default", label: "Spotify Default", stack: "var(--font-family, inherit)" },
    { id: "segoe", label: "Segoe UI / System", stack: '"Segoe UI", system-ui, -apple-system, sans-serif' },
    { id: "geometric", label: "Modern Sans (Trebuchet)", stack: '"Segoe UI Variable", "Trebuchet MS", "Montserrat", sans-serif' },
    { id: "humanist", label: "Clean Sans (Verdana)", stack: '"Verdana", "Tahoma", sans-serif' },
    { id: "serif", label: "Editorial Serif (Georgia)", stack: '"Georgia", "Cambria", "Times New Roman", serif' },
    { id: "mono", label: "Monospace (Consolas)", stack: '"Cascadia Mono", "Consolas", "Courier New", monospace' },
    { id: "custom", label: "Custom System Font...", stack: "" },
  ];

  const DEFAULT_LYRICS_STYLE = Object.freeze({
    lyrics_font_family: "default",
    lyrics_custom_font: "",
    lyrics_font_size: 100,
    sidebar_font_size: 100,
    lyrics_font_weight: 700,
    lyrics_line_height: 142,
    lyrics_letter_spacing: -15,
    lyrics_align: "left",
    lyrics_active_color: "",
    lyrics_inactive_opacity: 38,
    translation_font_family: "same",
    translation_custom_font: "",
    translation_font_size: 72,
    translation_font_weight: 500,
    translation_italic: false,
    translation_color: "",
    translation_opacity: 78,
    translation_spacing: 3,
  });

  function sanitizeCustomFontName(raw) {
    if (typeof raw !== "string") return "";
    return raw
      .replace(/[^0-9A-Za-z\u00C0-\u024F\u0400-\u04FF _-]/g, "")
      .trim()
      .replace(/\s+/g, " ")
      .slice(0, 80);
  }

  function sanitizeHexColor(raw) {
    if (typeof raw !== "string") return "";
    const trimmed = raw.trim();
    if (!trimmed) return "";
    const hex = trimmed.startsWith("#") ? trimmed.slice(1) : trimmed;
    if (/^[0-9a-fA-F]{6}$/.test(hex)) {
      return "#" + hex.toLowerCase();
    }
    if (/^[0-9a-fA-F]{3}$/.test(hex)) {
      return (
        "#" +
        hex
          .toLowerCase()
          .split("")
          .map((c) => c + c)
          .join("")
      );
    }
    return "";
  }

  function clampNumber(val, min, max, fallback) {
    const n = Number(val);
    if (!Number.isFinite(n)) return fallback;
    return Math.max(min, Math.min(max, Math.round(n)));
  }

  function normalizeLyricsStyle(raw) {
    const src = raw && typeof raw === "object" ? raw : {};
    const validLyricsPresets = new Set(["default", "segoe", "geometric", "humanist", "serif", "mono", "custom"]);
    const validTrPresets = new Set(["same", "default", "segoe", "geometric", "humanist", "serif", "mono", "custom"]);

    const lfRaw = typeof src.lyrics_font_family === "string" ? src.lyrics_font_family.trim().toLowerCase() : "default";
    const tfRaw = typeof src.translation_font_family === "string" ? src.translation_font_family.trim().toLowerCase() : "same";
    const alignRaw = typeof src.lyrics_align === "string" ? src.lyrics_align.trim().toLowerCase() : "left";

    const lWeight = clampNumber(src.lyrics_font_weight, 400, 800, 700);
    const tWeight = clampNumber(src.translation_font_weight, 400, 700, 500);

    return {
      lyrics_font_family: validLyricsPresets.has(lfRaw) ? lfRaw : "default",
      lyrics_custom_font: sanitizeCustomFontName(src.lyrics_custom_font),
      lyrics_font_size: clampNumber(src.lyrics_font_size, 70, 180, 100),
      sidebar_font_size: clampNumber(src.sidebar_font_size, 70, 160, 100),
      lyrics_font_weight: Math.round(lWeight / 100) * 100,
      lyrics_line_height: clampNumber(src.lyrics_line_height, 115, 200, 142),
      lyrics_letter_spacing: clampNumber(src.lyrics_letter_spacing, -40, 120, -15),
      lyrics_align: alignRaw === "center" || alignRaw === "right" ? alignRaw : "left",
      lyrics_active_color: sanitizeHexColor(src.lyrics_active_color),
      lyrics_inactive_opacity: clampNumber(src.lyrics_inactive_opacity, 15, 85, 38),
      translation_font_family: validTrPresets.has(tfRaw) ? tfRaw : "same",
      translation_custom_font: sanitizeCustomFontName(src.translation_custom_font),
      translation_font_size: clampNumber(src.translation_font_size, 50, 120, 72),
      translation_font_weight: Math.round(tWeight / 100) * 100,
      translation_italic: Boolean(src.translation_italic),
      translation_color: sanitizeHexColor(src.translation_color),
      translation_opacity: clampNumber(src.translation_opacity, 30, 100, 78),
      translation_spacing: clampNumber(src.translation_spacing, 0, 16, 3),
    };
  }

  function resolveFontStack(preset, customFont, inheritedStack) {
    if (preset === "same" && inheritedStack) {
      return inheritedStack;
    }
    if (preset === "custom") {
      const clean = sanitizeCustomFontName(customFont);
      if (clean) {
        return '"' + clean + '", var(--font-family, system-ui, sans-serif)';
      }
      return "var(--font-family, inherit)";
    }
    const found = FONT_PRESETS.find((p) => p.id === preset);
    return found && found.stack ? found.stack : "var(--font-family, inherit)";
  }

  function hexToRgba(hex, alpha) {
    const clean = sanitizeHexColor(hex);
    if (!clean) return "";
    const r = parseInt(clean.slice(1, 3), 16);
    const g = parseInt(clean.slice(3, 5), 16);
    const b = parseInt(clean.slice(5, 7), 16);
    return "rgba(" + r + ", " + g + ", " + b + ", " + alpha.toFixed(2) + ")";
  }

  function buildMainStyleInlineVars(style) {
    const s = normalizeLyricsStyle(style);
    const lyricsFont = resolveFontStack(s.lyrics_font_family, s.lyrics_custom_font, null);
    const trFont = resolveFontStack(s.translation_font_family, s.translation_custom_font, lyricsFont);
    const inactiveOp = s.lyrics_inactive_opacity / 100;
    const pastOp = Math.min(0.88, inactiveOp + 0.18);
    const activeColor = s.lyrics_active_color || "var(--ls-text)";
    const dimColor = s.lyrics_active_color
      ? hexToRgba(s.lyrics_active_color, inactiveOp)
      : "rgba(var(--spice-rgb-text, 255, 255, 255), " + inactiveOp.toFixed(2) + ")";
    const origin =
      s.lyrics_align === "center"
        ? "center center"
        : s.lyrics_align === "right"
          ? "right center"
          : "left center";

    return {
      "--ls-lyrics-font": lyricsFont,
      "--ls-lyrics-scale": (s.lyrics_font_size / 100).toFixed(2),
      "--ls-lyrics-weight": String(s.lyrics_font_weight),
      "--ls-lyrics-line-height": (s.lyrics_line_height / 100).toFixed(2),
      "--ls-lyrics-letter-spacing": (s.lyrics_letter_spacing / 1000).toFixed(3) + "em",
      "--ls-lyrics-align": s.lyrics_align,
      "--ls-lyrics-origin": origin,
      "--ls-lyrics-active-color": activeColor,
      "--ls-lyrics-dim-color": dimColor,
      "--ls-lyrics-inactive-opacity": inactiveOp.toFixed(2),
      "--ls-lyrics-past-opacity": pastOp.toFixed(2),
      "--ls-tr-font": trFont,
      "--ls-tr-scale": (s.translation_font_size / 100).toFixed(2) + "em",
      "--ls-tr-scale-num": (s.translation_font_size / 100).toFixed(2),
      "--ls-tr-weight": String(s.translation_font_weight),
      "--ls-tr-style": s.translation_italic ? "italic" : "normal",
      "--ls-tr-color": s.translation_color || activeColor,
      "--ls-tr-opacity": (s.translation_opacity / 100).toFixed(2),
      "--ls-tr-gap": s.translation_spacing + "px",
    };
  }

  function applyGlobalStyleVars(style) {
    if (typeof document === "undefined" || !document.documentElement) return;
    const vars = buildMainStyleInlineVars(style);
    const rootEl = document.documentElement;
    rootEl.style.setProperty("--ls-global-lyrics-font", vars["--ls-lyrics-font"]);
    rootEl.style.setProperty("--ls-global-lyrics-scale", vars["--ls-lyrics-scale"]);
    rootEl.style.setProperty("--ls-global-lyrics-weight", vars["--ls-lyrics-weight"]);
    rootEl.style.setProperty("--ls-global-lyrics-line-height", vars["--ls-lyrics-line-height"]);
    rootEl.style.setProperty("--ls-global-lyrics-letter-spacing", vars["--ls-lyrics-letter-spacing"]);
    rootEl.style.setProperty("--ls-global-lyrics-align", vars["--ls-lyrics-align"]);
    if (style && style.lyrics_active_color) {
      rootEl.style.setProperty("--ls-global-lyrics-active-color", style.lyrics_active_color);
    } else {
      rootEl.style.removeProperty("--ls-global-lyrics-active-color");
    }
    rootEl.style.setProperty("--ls-global-lyrics-inactive-opacity", vars["--ls-lyrics-inactive-opacity"]);
  }

  // Strict module-private agent discovery state (in-memory only, never persisted to browser storage)
  const agentSession = {
    activePort: null,
    discoveringPromise: null,
  };

  // Module-private in-memory update pill dismissal for the current session only (zero browser storage)
  const updateUiSession = {
    dismissedVersion: null,
  };

  // ============================================================================
  // Isolated Token Access (Never Exposed on Global `window`)
  // ============================================================================

  function readAuthToken() {
    try {
      if (typeof getLyricSyncToken === "function") {
        const raw = getLyricSyncToken();
        if (typeof raw === "string") {
          const trimmed = raw.trim();
          if (trimmed && trimmed !== TOKEN_PLACEHOLDER) {
            return trimmed;
          }
        }
      }
    } catch (_) {
      // Expected when loaded as the startup navigation extension without token.js
    }
    return "";
  }

  // ============================================================================
  // Pure Utility Helpers
  // ============================================================================

  function collapseWhitespace(str) {
    return typeof str === "string" ? str.trim().replace(/\s+/g, " ") : "";
  }

  function isLocalUri(uri) {
    return typeof uri === "string" && uri.startsWith("spotify:local:");
  }

  function extractSpotifyTrackId(uri) {
    if (typeof uri !== "string" || isLocalUri(uri) || !uri.startsWith("spotify:track:")) {
      return "";
    }
    const tail = uri.slice("spotify:track:".length).split(/[?#]/)[0];
    return /^[A-Za-z0-9]{22}$/.test(tail) ? tail : "";
  }

  function isSafeHttpUrl(url) {
    return typeof url === "string" && (url.startsWith("https://") || url.startsWith("http://"));
  }

  function isNativeLyricsPath(pathname) {
    return pathname === "/lyrics" || pathname.startsWith("/lyrics/");
  }

  function isAppPath(pathname) {
    return pathname === APP_ROUTE || pathname.startsWith(APP_ROUTE + "/");
  }

  function detectTextDirection(text) {
    if (typeof text !== "string" || !text) {
      return "auto";
    }
    for (let i = 0; i < text.length; i += 1) {
      const code = text.charCodeAt(i);
      if (
        (code >= 0x0590 && code <= 0x05ff) || // Hebrew
        (code >= 0x0600 && code <= 0x06ff) || // Arabic
        (code >= 0x0700 && code <= 0x07bf) || // Syriac, Arabic Supp, Thaana
        (code >= 0x08a0 && code <= 0x08ff) || // Arabic Extended-A
        (code >= 0xfb50 && code <= 0xfdff) || // Arabic Presentation Forms-A
        (code >= 0xfe70 && code <= 0xfeff)    // Arabic Presentation Forms-B
      ) {
        return "rtl";
      }
      if (
        (code >= 0x0041 && code <= 0x005a) || // A-Z
        (code >= 0x0061 && code <= 0x007a) || // a-z
        (code >= 0x00c0 && code <= 0x024f) || // Latin Extended
        (code >= 0x0370 && code <= 0x052f) || // Greek, Cyrillic
        (code >= 0x3040 && code <= 0x9fff) || // CJK / Kana
        (code >= 0xac00 && code <= 0xd7af)    // Hangul
      ) {
        return "ltr";
      }
    }
    return "auto";
  }

  function formatOffsetMs(offsetMs) {
    const n = Number.isFinite(offsetMs) ? Math.round(offsetMs) : 0;
    if (n > 0) return "+" + n + " ms";
    return n + " ms";
  }

  function formatSkipReason(reason) {
    switch (reason) {
      case "user_cancelled":
        return "Auto-sync paused for this track (cancelled).";
      case "instrumental":
        return "Detected as instrumental.";
      case "lyrics_not_found":
        return "No lyrics found automatically.";
      case "download_failed":
        return "Audio could not be fetched automatically.";
      case "alignment_failed":
        return "Automatic alignment did not complete.";
      case "duration_exceeds_12m":
        return "Track exceeds 12 minutes.";
      case "local_track_requires_audio_path":
        return "Local file requires selecting audio from disk.";
      case "auto_sync_disabled":
        return "Auto-Sync is currently OFF.";
      default:
        return reason ? String(reason) : "";
    }
  }

  function parsePublishStatus(raw, publishedBool, heldBool, heldReasons) {
    if (typeof raw === "string") {
      switch (raw) {
        case "Published":
          return { kind: "published", reasons: [] };
        case "Publishing":
          return { kind: "publishing", reasons: [] };
        case "Failed":
          return { kind: "failed", reasons: [] };
        case "NotApplicable":
          return { kind: "not_applicable", reasons: [] };
        case "HeldForReview":
          return {
            kind: "held_for_review",
            reasons: Array.isArray(heldReasons) ? heldReasons : [],
          };
        default:
          break;
      }
    } else if (raw && typeof raw === "object") {
      if (raw.HeldForReview && typeof raw.HeldForReview === "object") {
        const reasons = Array.isArray(raw.HeldForReview.reasons)
          ? raw.HeldForReview.reasons
          : Array.isArray(heldReasons)
            ? heldReasons
            : [];
        return { kind: "held_for_review", reasons };
      }
      if (raw.Failed !== undefined) {
        return { kind: "failed", reasons: [] };
      }
    }

    if (publishedBool) {
      return { kind: "published", reasons: [] };
    }
    if (heldBool) {
      return {
        kind: "held_for_review",
        reasons: Array.isArray(heldReasons) ? heldReasons : [],
      };
    }
    return { kind: "not_applicable", reasons: [] };
  }

  function formatProviderDisplayLabel(providerKey, attribution, explicitLabel) {
    if (typeof explicitLabel === "string" && explicitLabel.trim()) {
      return explicitLabel.trim();
    }
    if (attribution && typeof attribution.provider_name === "string" && attribution.provider_name.trim()) {
      const name = attribution.provider_name.trim();
      if (/^lyrics\s+from\s+unison$/i.test(name)) return "Unison";
      if (/^netease\s+cloud\s+music$/i.test(name)) return "NetEase";
      return name;
    }
    switch (providerKey) {
      case "spotify":
      case "spotify_unsynced":
        return "Spotify";
      case "lrc_red":
        return "lrc.red";
      case "apple_music":
        return "Apple Music";
      case "unison":
        return "Unison";
      case "better_lyrics":
        return "Better Lyrics";
      case "lrclib":
      case "lrclib_plain":
        return "LRCLIB";
      case "netease":
        return "NetEase";
      case "kugou":
        return "KuGou";
      case "local_cache":
      case "local_synced":
      case "local_pass2":
        return "Local AI";
      default:
        return "";
    }
  }

  function formatHoldReasons(reasons) {
    if (!Array.isArray(reasons) || reasons.length === 0) {
      return "Held for quick verification before publishing to LRCLIB.";
    }
    const labels = reasons.map((raw) => {
      const s = String(raw || "");
      if (s.includes("DurationMismatch")) return "audio duration differed slightly from Spotify";
      if (s.includes("LowMeanConfidence")) return "alignment confidence below auto-publish threshold";
      if (s.includes("Structural")) return "minor timing anomaly detected";
      if (s.includes("UnexpandedRepetitionMarker")) return "possible repetition marker in lyrics";
      if (s.includes("Instrumental") || s.includes("InsufficientVocalActivity")) return "low vocal activity detected";
      if (s.includes("auto_publish_disabled")) return "auto-publish is disabled in settings";
      if (s.includes("alignment_diagnostics")) return "alignment diagnostics requested review";
      return s;
    });
    return "Held because: " + Array.from(new Set(labels)).join("; ") + ".";
  }

  function formatStatusBannerText(status, trigger, isPass2) {
    const state = status && status.state ? status.state : "idle";
    const prefix = isPass2
      ? "Refining"
      : trigger === "auto"
        ? "Auto-syncing"
        : "Syncing";

    switch (state) {
      case "downloading_model": {
        const rawProg = Number(status.progress);
        const pct = Number.isFinite(rawProg)
          ? Math.max(0, Math.min(100, Math.round(rawProg * 100)))
          : null;
        return (
          prefix +
          ": Downloading model (first time)..." +
          (pct !== null && pct > 0 ? " " + pct + "%" : "")
        );
      }
      case "fetching_lyrics":
        return prefix + ": Finding lyrics...";
      case "fetching_audio":
        return prefix + ": Fetching audio...";
      case "aligning_pass1":
        return prefix + ": Syncing words...";
      case "separating_vocals":
        return prefix + ": Separating vocals...";
      case "aligning_pass2":
        return prefix + ": Syncing words (vocal split)...";
      default:
        return prefix + "...";
    }
  }

  function isActiveJobState(state) {
    return (
      state === "downloading_model" ||
      state === "fetching_lyrics" ||
      state === "fetching_audio" ||
      state === "aligning_pass1" ||
      state === "separating_vocals" ||
      state === "aligning_pass2"
    );
  }

  function normalizeUpdateVersion(raw) {
    if (typeof raw !== "string") return "";
    const trimmed = raw.trim();
    return /^[vV]\d/.test(trimmed) ? trimmed.slice(1) : trimmed;
  }

  function formatUpdateVersionTag(raw) {
    const clean = normalizeUpdateVersion(raw);
    return clean ? "v" + clean : "";
  }

  function isActiveUpdateState(state) {
    return (
      state === "checking" ||
      state === "downloading" ||
      state === "extracting" ||
      state === "applying"
    );
  }

  function formatUpdatePillLabel(info, status) {
    const state = (status && status.state) || "idle";
    switch (state) {
      case "checking":
        return "Preparing update...";
      case "downloading": {
        const rawPct = Number(status && status.progress);
        const pct = Number.isFinite(rawPct)
          ? Math.max(0, Math.min(100, Math.round(rawPct)))
          : 0;
        return "Downloading update " + pct + "%...";
      }
      case "extracting":
        return "Extracting update...";
      case "applying":
        return "Applying update...";
      case "error":
        return "Update failed \u2014 Retry";
      default: {
        const verTag = formatUpdateVersionTag(info && info.version);
        return verTag ? "Update " + verTag : "Update available";
      }
    }
  }

  function buildUpdateTooltip(info, status) {
    const state = (status && status.state) || "idle";
    if (state === "error" && status && typeof status.message === "string" && status.message.trim()) {
      return "Update failed: " + status.message.trim() + " \u2014 Click to retry";
    }
    if (state === "applying") {
      return "Applying LyricSync update \u2014 Briefly restarts Spotify";
    }
    const verTag = formatUpdateVersionTag(info && info.version);
    const rawNotes = info && typeof info.notes === "string" ? info.notes.trim() : "";
    const shortNotes =
      rawNotes.length > 260 ? rawNotes.slice(0, 257).trimEnd() + "\u2026" : rawNotes;
    if (shortNotes) {
      return shortNotes + "\n\nBriefly restarts Spotify";
    }
    return (
      (verTag ? "Install LyricSync " + verTag : "Install LyricSync update") +
      " \u2014 Briefly restarts Spotify"
    );
  }

  function getPlayerProgressMs() {
    if (typeof Spicetify === "undefined" || !Spicetify.Player) {
      return 0;
    }
    if (typeof Spicetify.Player.getProgress === "function") {
      const p = Number(Spicetify.Player.getProgress());
      if (Number.isFinite(p) && p >= 0) return p;
    }
    if (typeof Spicetify.Player.getProgressMs === "function") {
      const p = Number(Spicetify.Player.getProgressMs());
      if (Number.isFinite(p) && p >= 0) return p;
    }
    return 0;
  }

  function isPlayerPlaying() {
    if (typeof Spicetify === "undefined" || !Spicetify.Player) {
      return false;
    }
    if (typeof Spicetify.Player.isPlaying === "function") {
      return Boolean(Spicetify.Player.isPlaying());
    }
    return Boolean(Spicetify.Player.data && !Spicetify.Player.data.isPaused);
  }

  /**
   * Extracts normalized track metadata from `Spicetify.Player.data`.
   * Strictly guards against non-track items (`type !== "track"`, e.g. podcasts,
   * audiobooks, ads).
   */
  function extractTrackMetadata(playerData) {
    if (!playerData || !playerData.item) {
      return null;
    }
    const item = playerData.item;
    const uri = typeof item.uri === "string" ? item.uri : "";
    const type = typeof item.type === "string" ? item.type : "";
    const meta = item.metadata || {};

    if (type !== "track") {
      return {
        isNonTrack: true,
        type: type || "unknown",
        spotify_uri: uri,
        track_name: meta.title || item.name || "",
      };
    }

    const localFlag =
      isLocalUri(uri) ||
      item.isLocal === true ||
      meta.is_local === "true" ||
      meta.is_local === true;

    if (!uri.startsWith("spotify:track:") && !localFlag) {
      return {
        isNonTrack: true,
        type: type || "unknown",
        spotify_uri: uri,
        track_name: meta.title || item.name || "",
      };
    }

    const title = meta.title || item.name || "";
    let artist = meta.artist_name || "";
    if (!artist && Array.isArray(item.artists) && item.artists.length > 0) {
      artist = item.artists
        .map((a) => (a && typeof a.name === "string" ? a.name : ""))
        .filter(Boolean)
        .join(", ");
    }
    if (!artist && typeof meta.artist_name_1 === "string") {
      artist = meta.artist_name_1;
    }

    const album =
      meta.album_title ||
      (item.album && typeof item.album.name === "string" ? item.album.name : "") ||
      "";

    let rawDuration = Number(playerData.duration);
    if (!Number.isFinite(rawDuration) || rawDuration <= 0) {
      rawDuration = Number(meta.duration);
    }
    if (
      (!Number.isFinite(rawDuration) || rawDuration <= 0) &&
      typeof Spicetify !== "undefined" &&
      Spicetify.Player &&
      typeof Spicetify.Player.getDuration === "function"
    ) {
      rawDuration = Number(Spicetify.Player.getDuration());
    }
    const durationMs =
      Number.isFinite(rawDuration) && rawDuration > 0 ? Math.round(rawDuration) : 0;

    const trackId = localFlag ? "" : extractSpotifyTrackId(uri);

    const rawIsrc =
      meta.isrc ||
      meta.external_id_isrc ||
      (item.externalIds && item.externalIds.isrc) ||
      item.isrc ||
      "";
    const isrc =
      typeof rawIsrc === "string" && /^[A-Za-z0-9]{8,16}$/.test(rawIsrc.trim())
        ? rawIsrc.trim().toUpperCase()
        : "";

    const rawImage =
      meta.image_xlarge_url || meta.image_large_url || meta.image_url || "";
    let imageUrl = "";
    if (typeof rawImage === "string" && rawImage) {
      if (rawImage.startsWith("spotify:image:")) {
        imageUrl = "https://i.scdn.co/image/" + rawImage.slice("spotify:image:".length);
      } else if (rawImage.startsWith("https://") || rawImage.startsWith("http://")) {
        imageUrl = rawImage;
      }
    }

    return {
      isNonTrack: false,
      spotify_uri: uri,
      track_id: trackId,
      isrc,
      track_name: title,
      artist_name: artist,
      album_name: album,
      duration_ms: durationMs,
      is_local: localFlag,
      image_url: imageUrl,
    };
  }

  // ============================================================================
  // Navigation Hook (Bottom-Bar Microphone Button + `/lyrics` Intercept)
  // ============================================================================

  function installNavigationHook() {
    if (typeof globalThis === "undefined" || typeof document === "undefined") {
      return;
    }
    if (globalThis[NAV_HOOK_GUARD]) {
      return;
    }
    globalThis[NAV_HOOK_GUARD] = true;

    let lastNonLyricsPath = "/";
    let attempts = 0;

    function syncLyricsButtonUi(pathname) {
      const btn = document.querySelector('button[data-testid="lyrics-button"]');
      if (!btn) return;
      const active = isAppPath(pathname);
      if (active) {
        btn.setAttribute("data-lyricsync-active", "true");
        btn.setAttribute("aria-pressed", "true");
      } else {
        btn.removeAttribute("data-lyricsync-active");
        btn.setAttribute("aria-pressed", "false");
      }
      // Keep the semantic lyrics button clickable whenever a music track is active,
      // even if Spotify itself has no official lyrics for that track.
      const currentItem =
        typeof Spicetify !== "undefined" &&
        Spicetify.Player &&
        Spicetify.Player.data &&
        Spicetify.Player.data.item;
      if (currentItem && currentItem.type === "track") {
        if (btn.disabled) btn.disabled = false;
        if (btn.getAttribute("aria-disabled") === "true") {
          btn.setAttribute("aria-disabled", "false");
        }
      }
    }

    function attach() {
      if (
        typeof Spicetify === "undefined" ||
        !Spicetify.Platform ||
        !Spicetify.Platform.History
      ) {
        attempts += 1;
        if (attempts < 300) {
          setTimeout(attach, 200);
        }
        return;
      }

      const history = Spicetify.Platform.History;

      function handleLocation(loc) {
        const pathname = (loc && typeof loc.pathname === "string" && loc.pathname) || "/";
        if (isNativeLyricsPath(pathname)) {
          history.replace(APP_ROUTE);
          return;
        }
        if (!isAppPath(pathname)) {
          lastNonLyricsPath = pathname;
        }
        syncLyricsButtonUi(pathname);
      }

      if (history.location) {
        handleLocation(history.location);
      }

      if (typeof history.listen === "function") {
        history.listen(handleLocation);
      }

      // Capture-phase click interception on Spotify's semantic lyrics button:
      // prevents any flash of Spotify's native `/lyrics` view.
      document.addEventListener(
        "click",
        (event) => {
          const target = event.target;
          if (!target || typeof target.closest !== "function") return;
          const btn = target.closest('button[data-testid="lyrics-button"]');
          if (!btn) return;

          event.preventDefault();
          event.stopPropagation();
          if (typeof event.stopImmediatePropagation === "function") {
            event.stopImmediatePropagation();
          }

          const curPath =
            (history.location && history.location.pathname) || "/";
          if (isAppPath(curPath)) {
            if (typeof history.goBack === "function" && lastNonLyricsPath && !isAppPath(lastNonLyricsPath)) {
              history.goBack();
            } else {
              history.push(lastNonLyricsPath || "/");
            }
          } else {
            history.push(APP_ROUTE);
          }
        },
        true
      );

      // Re-sync lyrics button enabled/active state when tracks change (no lyrics fetching here!).
      if (Spicetify.Player && typeof Spicetify.Player.addEventListener === "function") {
        Spicetify.Player.addEventListener("songchange", () => {
          const curPath = (history.location && history.location.pathname) || "/";
          setTimeout(() => syncLyricsButtonUi(curPath), 50);
        });
      }
    }

    attach();
  }

  // ============================================================================
  // Lyrics Parsers (Spotify `color-lyrics`, Lyricsfile Draft 1.0 YAML, `.lrc`)
  // ============================================================================

  function normalizeSyncedLines(rawLines, durationMs) {
    if (!Array.isArray(rawLines) || rawLines.length === 0) {
      return [];
    }

    const cleaned = [];
    for (let i = 0; i < rawLines.length; i += 1) {
      const line = rawLines[i];
      if (!line) continue;
      const startMs = Math.max(0, Math.round(Number(line.start_ms) || 0));
      const rawEnd = Number(line.end_ms);
      const endMs = Number.isFinite(rawEnd) && rawEnd > startMs ? Math.round(rawEnd) : 0;
      const text = typeof line.text === "string" ? line.text : "";

      let words = [];
      if (Array.isArray(line.words) && line.words.length > 0) {
        words = line.words
          .filter((w) => w && typeof w.text === "string")
          .map((w) => {
            const ws = Math.max(0, Math.round(Number(w.start_ms) || 0));
            const weRaw = Number(w.end_ms);
            const we = Number.isFinite(weRaw) && weRaw > ws ? Math.round(weRaw) : ws;
            return { text: w.text, start_ms: ws, end_ms: we };
          });
        if (text) {
          words = recoverWordWhitespace(text, words);
        }
      }

      cleaned.push({
        start_ms: startMs,
        end_ms: endMs,
        text: text || words.map((w) => w.text).join(""),
        words,
      });
    }

    cleaned.sort((a, b) => a.start_ms - b.start_ms);

    const trackDur = Number.isFinite(durationMs) && durationMs > 0 ? Math.round(durationMs) : 0;

    for (let i = 0; i < cleaned.length; i += 1) {
      const line = cleaned[i];
      const nextStart = i + 1 < cleaned.length ? cleaned[i + 1].start_ms : 0;
      if (line.end_ms <= line.start_ms) {
        if (nextStart > line.start_ms) {
          line.end_ms = nextStart;
        } else if (trackDur > line.start_ms) {
          line.end_ms = trackDur;
        } else {
          line.end_ms = line.start_ms + 4000;
        }
      }
      if (line.words.length > 0) {
        for (let j = 0; j < line.words.length; j += 1) {
          const w = line.words[j];
          if (w.end_ms <= w.start_ms) {
            const nextWordStart = j + 1 < line.words.length ? line.words[j + 1].start_ms : line.end_ms;
            w.end_ms = Math.max(w.start_ms + 120, nextWordStart);
          }
        }
      }
    }

    return cleaned;
  }

  function recoverWordWhitespace(lineText, words) {
    if (!lineText || !Array.isArray(words) || words.length === 0) {
      return words;
    }
    const rawConcat = words.map((w) => w.text).join("");
    if (rawConcat === lineText) {
      return words;
    }

    let cursor = 0;
    const out = [];

    // Preserve any leading whitespace if the first token does not already carry it
    let leadingWs = "";
    if (!/^\s/.test(words[0].text)) {
      const m = lineText.slice(cursor).match(/^\s+/);
      if (m) {
        leadingWs = m[0];
        cursor += leadingWs.length;
      }
    }

    for (let i = 0; i < words.length; i += 1) {
      const token = words[i].text;
      const rest = lineText.slice(cursor);
      let matched = "";

      if (rest.startsWith(token)) {
        matched = token;
      } else {
        const trimmed = token.replace(/\s+$/, "");
        if (trimmed && rest.startsWith(trimmed)) {
          matched = trimmed;
        } else {
          // Divergence: keep original tokens untouched so we never corrupt or drop characters
          return words;
        }
      }
      cursor += matched.length;

      let display = (i === 0 ? leadingWs : "") + matched;
      const after = lineText.slice(cursor);
      const nextHasLeadingWs = i + 1 < words.length && /^\s/.test(words[i + 1].text);
      if (!nextHasLeadingWs) {
        const wsMatch = after.match(/^\s+/);
        if (wsMatch) {
          display += wsMatch[0];
          cursor += wsMatch[0].length;
        }
      }

      out.push({
        text: display,
        start_ms: words[i].start_ms,
        end_ms: words[i].end_ms,
      });
    }

    return cursor === lineText.length ? out : words;
  }

  function unwrapSpotifyLyricsObject(response) {
    if (!response || typeof response !== "object") {
      return null;
    }
    let root = response;
    if (root.body !== undefined) {
      const unwrapped = parseCosmosJson(root.body);
      if (unwrapped) {
        root = unwrapped;
      }
    }
    if (root.lyrics && typeof root.lyrics === "object" && Array.isArray(root.lyrics.lines)) {
      return root.lyrics;
    }
    if (Array.isArray(root.lines)) {
      return root;
    }
    return null;
  }

  function extractSpotifyEntryText(entry) {
    if (!entry) return "";
    if (typeof entry.words === "string") {
      return entry.words;
    }
    if (Array.isArray(entry.words)) {
      return entry.words
        .map((p) => (typeof p === "string" ? p : String((p && (p.words || p.text)) || "")))
        .join("");
    }
    if (typeof entry.text === "string") {
      return entry.text;
    }
    return "";
  }

  function parseSpotifyColorLyrics(response, durationMs) {
    const lyricsObj = unwrapSpotifyLyricsObject(response);
    if (!lyricsObj || !Array.isArray(lyricsObj.lines) || lyricsObj.lines.length === 0) {
      return null;
    }

    const rawSyncType = String(lyricsObj.syncType || "").toUpperCase();
    const rawLines = lyricsObj.lines;

    // Determine effective sync type (never drop valid lines if syncType is omitted).
    let effectiveSyncType = rawSyncType;
    if (!effectiveSyncType) {
      let distinctTimestamps = 0;
      let prevTs = -1;
      for (let i = 0; i < rawLines.length; i += 1) {
        const ts = Number(rawLines[i] && rawLines[i].startTimeMs);
        if (Number.isFinite(ts) && ts > 0 && ts !== prevTs) {
          distinctTimestamps += 1;
          prevTs = ts;
        }
      }
      effectiveSyncType = distinctTimestamps >= 2 ? "LINE_SYNCED" : "UNSYNCED";
    }

    if (
      effectiveSyncType === "LINE_SYNCED" ||
      effectiveSyncType === "WORD_SYNCED" ||
      effectiveSyncType === "SYLLABLE_SYNCED"
    ) {
      let hasWordTimings = false;
      const mapped = [];

      for (let i = 0; i < rawLines.length; i += 1) {
        const entry = rawLines[i];
        if (!entry) continue;
        const startMs = Number(entry.startTimeMs);
        if (!Number.isFinite(startMs)) continue;

        let lineText = "";
        const words = [];

        if (Array.isArray(entry.syllables) && entry.syllables.length > 0) {
          for (let s = 0; s < entry.syllables.length; s += 1) {
            const syl = entry.syllables[s];
            if (!syl) continue;
            const sStart = Number(syl.startTimeMs);
            const sEnd = Number(syl.endTimeMs);
            const sText =
              typeof syl.words === "string"
                ? syl.words
                : typeof syl.text === "string"
                  ? syl.text
                  : "";
            if (Number.isFinite(sStart) && sText) {
              words.push({
                text: sText,
                start_ms: Math.max(0, Math.round(sStart)),
                end_ms: Number.isFinite(sEnd) ? Math.max(0, Math.round(sEnd)) : 0,
              });
              hasWordTimings = true;
            }
          }
        }

        if (typeof entry.words === "string") {
          lineText = entry.words;
        } else if (Array.isArray(entry.words)) {
          for (let w = 0; w < entry.words.length; w += 1) {
            const part = entry.words[w];
            if (typeof part === "string") {
              lineText += part;
            } else if (part && typeof part === "object") {
              const wText = typeof part.words === "string" ? part.words : String(part.text || "");
              const wStart = Number(part.startTimeMs);
              const wEnd = Number(part.endTimeMs);
              lineText += wText;
              if (Number.isFinite(wStart) && wText) {
                words.push({
                  text: wText,
                  start_ms: Math.max(0, Math.round(wStart)),
                  end_ms: Number.isFinite(wEnd) ? Math.max(0, Math.round(wEnd)) : 0,
                });
                hasWordTimings = true;
              }
            }
          }
        } else if (typeof entry.text === "string") {
          lineText = entry.text;
        }

        if (!lineText && words.length > 0) {
          lineText = words.map((w) => w.text).join("");
        }

        // Skip trailing empty end-marker lines if they have no words and no text
        if (!lineText.trim() && i === rawLines.length - 1) {
          continue;
        }

        const endMs = Number(entry.endTimeMs);
        mapped.push({
          start_ms: Math.max(0, Math.round(startMs)),
          end_ms: Number.isFinite(endMs) && endMs > startMs ? Math.round(endMs) : 0,
          text: lineText || "\u266A",
          words,
        });
      }

      const normalized = normalizeSyncedLines(mapped, durationMs);
      if (normalized.length > 0) {
        return {
          kind: "synced",
          sync_type: hasWordTimings ? "WORD_SYNCED" : "LINE_SYNCED",
          sync_mode: hasWordTimings ? "word_synced" : "line_synced",
          lines: normalized,
          plain: normalized.map((l) => l.text).join("\n"),
        };
      }
    }

    // Always preserve UNSYNCED (or fallback plain lines) so they render immediately and
    // feed Source #1 into `POST /resolve` and auto-sync.
    const plain = rawLines
      .map(extractSpotifyEntryText)
      .join("\n")
      .trim();

    if (!plain) return null;
    return {
      kind: "unsynced",
      sync_type: "UNSYNCED",
      lines: [],
      plain,
    };
  }

  function decodeYamlScalar(raw) {
    if (typeof raw !== "string") return "";
    const trimmed = raw.trim();
    if (!trimmed) return "";

    if (trimmed.startsWith('"') && trimmed.endsWith('"') && trimmed.length >= 2) {
      let out = "";
      for (let i = 1; i < trimmed.length - 1; i += 1) {
        const ch = trimmed[i];
        if (ch === "\\" && i + 1 < trimmed.length - 1) {
          const next = trimmed[i + 1];
          i += 1;
          switch (next) {
            case '"':
              out += '"';
              break;
            case "\\":
              out += "\\";
              break;
            case "n":
              out += "\n";
              break;
            case "r":
              out += "\r";
              break;
            case "t":
              out += "\t";
              break;
            case "0":
              out += "\0";
              break;
            case "u": {
              const hex = trimmed.slice(i + 1, i + 5);
              if (/^[0-9a-fA-F]{4}$/.test(hex)) {
                out += String.fromCharCode(parseInt(hex, 16));
                i += 4;
              } else {
                out += "u";
              }
              break;
            }
            case "U": {
              const hex = trimmed.slice(i + 1, i + 9);
              if (/^[0-9a-fA-F]{8}$/.test(hex)) {
                out += String.fromCodePoint(parseInt(hex, 16));
                i += 8;
              } else {
                out += "U";
              }
              break;
            }
            default:
              out += next;
              break;
          }
        } else {
          out += ch;
        }
      }
      return out;
    }

    if (trimmed.startsWith("'") && trimmed.endsWith("'") && trimmed.length >= 2) {
      return trimmed.slice(1, -1).replace(/''/g, "'");
    }

    return trimmed;
  }

  function splitYamlKeyValue(segment) {
    const idx = segment.indexOf(":");
    if (idx <= 0) return null;
    const key = segment.slice(0, idx).trim();
    const value = segment.slice(idx + 1).trim();
    return { key, value };
  }

  /**
   * Pure-JS parser for Lyricsfile Draft 1.0 YAML (matching `crates/core/src/lyricsfile.rs`).
   * Preserves exact trailing whitespace on word `text` fields for spaced languages and
   * never injects artificial spaces for spaceless scripts (CJK, Thai, Lao, Khmer, Myanmar).
   */
  function parseLyricsfileYaml(yamlText, durationMs) {
    if (typeof yamlText !== "string" || !yamlText.trim()) {
      return null;
    }

    const rawLines = yamlText.replace(/\r\n/g, "\n").replace(/\r/g, "\n").split("\n");
    let section = "";
    let metaOffsetMs = 0;
    let instrumental = false;
    let language = null;
    let plainLines = [];
    let plainBlockIndent = -1;

    const lines = [];
    let currentLine = null;
    let currentWord = null;
    let inWords = false;
    let lineItemIndent = -1;
    let wordItemIndent = -1;

    for (let i = 0; i < rawLines.length; i += 1) {
      const raw = rawLines[i];
      const indentMatch = raw.match(/^(\s*)/);
      const indent = indentMatch ? indentMatch[1].length : 0;
      const trimmed = raw.trim();

      if (section === "plain_block") {
        if (!trimmed) {
          plainLines.push("");
          continue;
        }
        if (plainBlockIndent < 0) {
          if (indent === 0) {
            section = "";
          } else {
            plainBlockIndent = indent;
          }
        }
        if (section === "plain_block") {
          if (indent >= plainBlockIndent) {
            plainLines.push(raw.slice(plainBlockIndent));
            continue;
          }
          section = "";
        }
      }

      if (!trimmed || trimmed.startsWith("#")) {
        continue;
      }

      if (indent === 0) {
        currentLine = null;
        currentWord = null;
        inWords = false;
        lineItemIndent = -1;
        wordItemIndent = -1;

        const kv = splitYamlKeyValue(trimmed);
        if (!kv) continue;
        if (kv.key === "metadata") {
          section = "metadata";
        } else if (kv.key === "lines") {
          section = "lines";
        } else if (kv.key === "plain") {
          if (kv.value === "|" || kv.value === "|-" || kv.value === "|+") {
            section = "plain_block";
            plainBlockIndent = -1;
          } else if (kv.value) {
            plainLines = [decodeYamlScalar(kv.value)];
            section = "";
          }
        } else {
          section = "";
        }
        continue;
      }

      if (section === "metadata") {
        const kv = splitYamlKeyValue(trimmed);
        if (!kv) continue;
        if (kv.key === "offset_ms") {
          const parsed = Number(kv.value);
          if (Number.isFinite(parsed)) metaOffsetMs = Math.round(parsed);
        } else if (kv.key === "instrumental") {
          instrumental = kv.value.toLowerCase() === "true";
        } else if (kv.key === "language") {
          language = decodeYamlScalar(kv.value) || null;
        }
        continue;
      }

      if (section === "lines") {
        if (trimmed.startsWith("- ")) {
          const afterDash = trimmed.slice(2).trim();
          const kv = splitYamlKeyValue(afterDash);

          if (!inWords || (lineItemIndent >= 0 && indent <= lineItemIndent)) {
            lineItemIndent = indent;
            inWords = false;
            currentWord = null;
            wordItemIndent = -1;
            currentLine = { text: "", start_ms: 0, end_ms: 0, words: [] };
            lines.push(currentLine);
            if (kv) applyLineField(currentLine, kv.key, kv.value);
          } else {
            wordItemIndent = indent;
            currentWord = { text: "", start_ms: 0, end_ms: 0 };
            if (currentLine) currentLine.words.push(currentWord);
            if (kv) applyWordField(currentWord, kv.key, kv.value);
          }
          continue;
        }

        const kv = splitYamlKeyValue(trimmed);
        if (!kv || !currentLine) continue;

        if (kv.key === "words" && !kv.value) {
          inWords = true;
          currentWord = null;
          continue;
        }

        if (inWords && currentWord && wordItemIndent >= 0 && indent > wordItemIndent) {
          applyWordField(currentWord, kv.key, kv.value);
        } else {
          if (lineItemIndent >= 0 && indent <= lineItemIndent + 2) {
            inWords = false;
            currentWord = null;
          }
          if (inWords && currentWord) {
            applyWordField(currentWord, kv.key, kv.value);
          } else {
            applyLineField(currentLine, kv.key, kv.value);
          }
        }
      }
    }

    const normalized = normalizeSyncedLines(lines, durationMs);
    if (normalized.length === 0 && !instrumental) {
      return null;
    }

    const hasWords = normalized.some((l) => l.words && l.words.length > 0);
    const plain = plainLines.join("\n").trim() || normalized.map((l) => l.text).join("\n");

    return {
      sync_mode:
        normalized.length === 0 ? "unsynced" : hasWords ? "word_synced" : "line_synced",
      lines: normalized,
      plain,
      offset_ms: metaOffsetMs,
      instrumental: normalized.length === 0 && instrumental,
      language,
      source_label: null,
      lrclib_publish_status: "NotApplicable",
    };
  }

  function applyLineField(line, key, value) {
    if (key === "text") {
      line.text = decodeYamlScalar(value);
    } else if (key === "start_ms") {
      const n = Number(value);
      if (Number.isFinite(n)) line.start_ms = Math.max(0, Math.round(n));
    } else if (key === "end_ms") {
      const n = Number(value);
      if (Number.isFinite(n)) line.end_ms = Math.max(0, Math.round(n));
    }
  }

  function applyWordField(word, key, value) {
    if (key === "text") {
      word.text = decodeYamlScalar(value);
    } else if (key === "start_ms") {
      const n = Number(value);
      if (Number.isFinite(n)) word.start_ms = Math.max(0, Math.round(n));
    } else if (key === "end_ms") {
      const n = Number(value);
      if (Number.isFinite(n)) word.end_ms = Math.max(0, Math.round(n));
    }
  }

  function parseLrcTimestampToMs(minStr, secStr, fracStr) {
    const mins = parseInt(minStr, 10) || 0;
    const secs = parseInt(secStr, 10) || 0;
    let ms = 0;
    if (fracStr) {
      if (fracStr.length === 1) ms = parseInt(fracStr, 10) * 100;
      else if (fracStr.length === 2) ms = parseInt(fracStr, 10) * 10;
      else ms = parseInt(fracStr.slice(0, 3), 10);
    }
    return mins * 60 * 1000 + secs * 1000 + ms;
  }

  function parseLrc(lrcText, durationMs) {
    if (typeof lrcText !== "string" || !lrcText.trim()) {
      return null;
    }

    const rawLines = lrcText.replace(/\r\n/g, "\n").replace(/\r/g, "\n").split("\n");
    const lineTagRe = /\[(\d{1,3}):(\d{2})(?:[.:](\d{1,3}))?\]/g;
    const offsetTagRe = /^\[offset\s*:\s*([+-]?\d+)\s*\]$/i;
    const enhancedWordRe = /<(\d{1,3}):(\d{2})(?:[.:](\d{1,3}))?>([^<]*)/g;

    let offsetMs = 0;
    let hasEnhancedWords = false;
    const entries = [];

    for (let i = 0; i < rawLines.length; i += 1) {
      const raw = rawLines[i].trim();
      if (!raw) continue;

      const offsetMatch = raw.match(offsetTagRe);
      if (offsetMatch) {
        const parsed = parseInt(offsetMatch[1], 10);
        if (Number.isFinite(parsed)) offsetMs = parsed;
        continue;
      }

      const timestamps = [];
      let match;
      let lastIndex = 0;
      lineTagRe.lastIndex = 0;
      while ((match = lineTagRe.exec(raw)) !== null) {
        timestamps.push(parseLrcTimestampToMs(match[1], match[2], match[3]));
        lastIndex = lineTagRe.lastIndex;
      }

      if (timestamps.length === 0) continue;
      const body = raw.slice(lastIndex).trim();

      let words = [];
      let plainLine = body;

      if (body.includes("<")) {
        const parsedWords = [];
        enhancedWordRe.lastIndex = 0;
        let wMatch;
        while ((wMatch = enhancedWordRe.exec(body)) !== null) {
          const wStart = parseLrcTimestampToMs(wMatch[1], wMatch[2], wMatch[3]);
          const wText = wMatch[4];
          if (wText) {
            parsedWords.push({ text: wText, start_ms: wStart, end_ms: 0 });
          }
        }
        if (parsedWords.length > 0) {
          hasEnhancedWords = true;
          words = parsedWords;
          plainLine = parsedWords.map((w) => w.text).join("");
        }
      }

      for (let t = 0; t < timestamps.length; t += 1) {
        const startMs = timestamps[t];
        const shiftedWords =
          t === 0
            ? words
            : words.map((w) => ({
                text: w.text,
                start_ms: Math.max(0, startMs + (w.start_ms - timestamps[0])),
                end_ms: 0,
              }));
        entries.push({
          start_ms: startMs,
          end_ms: 0,
          text: plainLine || "\u266A",
          words: shiftedWords,
        });
      }
    }

    const normalized = normalizeSyncedLines(entries, durationMs);
    if (normalized.length === 0) return null;

    return {
      sync_mode: hasEnhancedWords ? "word_synced" : "line_synced",
      lines: normalized,
      plain: normalized.map((l) => l.text).join("\n"),
      offset_ms: offsetMs,
    };
  }

  function normalizeAttribution(raw) {
    if (!raw || typeof raw !== "object" || typeof raw.provider_name !== "string") {
      return null;
    }
    const providerName = raw.provider_name.trim();
    if (!providerName) return null;
    return {
      provider_name: providerName,
      provider_url: isSafeHttpUrl(raw.provider_url) ? raw.provider_url.trim() : null,
      submitter_name:
        typeof raw.submitter_name === "string" && raw.submitter_name.trim()
          ? raw.submitter_name.trim()
          : null,
      submitter_url: isSafeHttpUrl(raw.submitter_url) ? raw.submitter_url.trim() : null,
    };
  }

  function documentFromAgentData(doc, yaml, lrc, durationMs) {
    if (doc && Array.isArray(doc.lines)) {
      const normalized = normalizeSyncedLines(doc.lines, durationMs);
      const hasLines = normalized.length > 0;
      const hasWords =
        hasLines &&
        doc.sync_mode === "word_synced" &&
        normalized.some((l) => l.words && l.words.length > 0);
      return {
        sync_mode: !hasLines ? "unsynced" : hasWords ? "word_synced" : "line_synced",
        lines: normalized,
        plain: doc.plain || normalized.map((l) => l.text).join("\n"),
        instrumental: !hasLines && Boolean(doc.instrumental),
        source: doc.source || null,
        source_label:
          typeof doc.source_label === "string" && doc.source_label.trim()
            ? doc.source_label.trim()
            : null,
        lrclib_publish_status: doc.lrclib_publish_status || "NotApplicable",
        offset_ms: Number.isFinite(Number(doc.offset_ms)) ? Math.round(Number(doc.offset_ms)) : 0,
        attribution: normalizeAttribution(doc.attribution),
      };
    }
    if (typeof yaml === "string" && yaml.trim()) {
      const parsed = parseLyricsfileYaml(yaml, durationMs);
      if (parsed) return parsed;
    }
    if (typeof lrc === "string" && lrc.trim()) {
      const parsed = parseLrc(lrc, durationMs);
      if (parsed) return parsed;
    }
    return null;
  }

  // ============================================================================
  // Native Spotify `color-lyrics` Fetcher (CosmosAsync + Platform.LyricsAPI)
  // ============================================================================
  // External lyrics APIs are NEVER called directly from the Spotify renderer;
  // they are queried concurrently by our local Rust agent via `POST /resolve`.

  function parseCosmosJson(raw) {
    if (typeof raw === "string") {
      try {
        return JSON.parse(raw);
      } catch (_) {
        return null;
      }
    }
    return raw && typeof raw === "object" ? raw : null;
  }

  async function trySpotifyLyricsApi(track) {
    if (
      typeof Spicetify === "undefined" ||
      !Spicetify.Platform ||
      !Spicetify.Platform.LyricsAPI
    ) {
      return null;
    }
    const api = Spicetify.Platform.LyricsAPI;
    const candidateFns = [
      "getLyrics",
      "getColorLyrics",
      "fetchLyrics",
      "getTrackLyrics",
    ];
    for (let i = 0; i < candidateFns.length; i += 1) {
      const fnName = candidateFns[i];
      if (typeof api[fnName] !== "function") continue;
      const argVariants = [track.track_id, track.spotify_uri];
      for (let a = 0; a < argVariants.length; a += 1) {
        try {
          const raw = await api[fnName](argVariants[a]);
          const parsed = parseSpotifyColorLyrics(parseCosmosJson(raw), track.duration_ms);
          if (parsed) return parsed;
        } catch (_) {
          // Try next signature/fallback cleanly
        }
      }
    }
    return null;
  }

  async function fetchSpotifyColorLyrics(track) {
    if (!track || track.is_local || isLocalUri(track.spotify_uri)) {
      return null;
    }
    const trackId = track.track_id || extractSpotifyTrackId(track.spotify_uri);
    if (!trackId) {
      return null;
    }
    if (typeof Spicetify === "undefined") {
      return null;
    }

    const url =
      "https://spclient.wg.spotify.com/color-lyrics/v2/track/" +
      encodeURIComponent(trackId) +
      "?format=json&vocalRemoval=false&market=from_token";

    const appVersion =
      (Spicetify.Platform &&
        typeof Spicetify.Platform.version === "string" &&
        Spicetify.Platform.version) ||
      "";
    const headers = {
      "app-platform": "WebPlayer",
      "spotify-app-version": appVersion,
    };

    if (Spicetify.CosmosAsync && typeof Spicetify.CosmosAsync.get === "function") {
      // Attempt 1: CosmosAsync.get with WebPlayer + spotify-app-version headers
      try {
        const raw = await Spicetify.CosmosAsync.get(url, null, headers);
        const parsed = parseSpotifyColorLyrics(parseCosmosJson(raw), track.duration_ms);
        if (parsed) return parsed;
      } catch (_) {
        // Fall through to headerless CosmosAsync fallback
      }

      // Attempt 2: Fallback call without extra headers (handles Spicetify versions that reject
      // the 3rd headers argument on CosmosAsync.get)
      try {
        const raw = await Spicetify.CosmosAsync.get(url);
        const parsed = parseSpotifyColorLyrics(parseCosmosJson(raw), track.duration_ms);
        if (parsed) return parsed;
      } catch (_) {
        // Fall through to Platform.LyricsAPI if available
      }
    }

    // Attempt 3: Inspect Spicetify.Platform.LyricsAPI if exposed by this Spotify build
    return trySpotifyLyricsApi(track);
  }

  // ============================================================================
  // Local Loopback Agent Client (direct `fetch` to 127.0.0.1:47821-47825)
  // ============================================================================
  // Note: Do NOT route loopback calls through `Spicetify.CosmosAsync` — on Spotify >= 1.2.31
  // Spicetify wraps CosmosAsync in a JS proxy that ignores the 3rd `headers` argument
  // (dropping `X-LyricSync-Token`) and rewrites non-Spotify URLs through `cors-proxy.spicetify.app`.

  function extractHttpStatus(err) {
    if (!err || typeof err !== "object") return 0;
    const status = Number(err.status || err.statusCode || (err.response && err.response.status));
    return Number.isFinite(status) ? status : 0;
  }

  function extractErrorMessage(err, fallback) {
    if (!err) return fallback;
    if (typeof err === "string") return err;
    if (err.body && typeof err.body === "object" && typeof err.body.error === "string") {
      return err.body.error;
    }
    if (typeof err.error === "string") return err.error;
    if (typeof err.message === "string" && err.message) return err.message;
    return fallback;
  }

  async function rawAgentCall(port, method, path, body, token) {
    if (typeof fetch !== "function") {
      throw new Error("fetch API is unavailable");
    }
    const url = "http://" + AGENT_HOST + ":" + port + path;
    const headers = {
      Accept: "application/json",
      [TOKEN_HEADER]: token,
    };
    const init = {
      method,
      mode: "cors",
      credentials: "omit",
      cache: "no-store",
      headers,
    };
    if (method !== "GET" && method !== "HEAD") {
      headers["Content-Type"] = "application/json";
      init.body = JSON.stringify(body || {});
    }

    const controller = typeof AbortController === "function" ? new AbortController() : null;
    let timer = null;
    if (controller) {
      init.signal = controller.signal;
      const timeoutMs =
        path === "/health"
          ? 2000
          : path === "/update" || path === "/update/install"
            ? 5000
            : path === "/publish"
              ? 120000
              : path === "/translate"
                ? 25000
                : path === "/resolve"
                  ? 10000
                  : 15000;
      timer = setTimeout(() => {
        try {
          controller.abort();
        } catch (_) {
          // ignore
        }
      }, timeoutMs);
    }

    let resp;
    try {
      resp = await fetch(url, init);
    } finally {
      if (timer !== null) {
        clearTimeout(timer);
      }
    }

    let data = null;
    try {
      const text = await resp.text();
      if (text) {
        data = JSON.parse(text);
      }
    } catch (_) {
      data = null;
    }

    if (!resp.ok) {
      const err = new Error(
        (data && typeof data.error === "string" && data.error) ||
          "HTTP " + resp.status
      );
      err.status = resp.status;
      err.body = data;
      throw err;
    }

    return data;
  }

  async function discoverAgentPort(forceRescan) {
    const token = readAuthToken();
    if (!token) {
      return { ok: false, reason: "missing_token" };
    }
    if (!forceRescan && agentSession.activePort) {
      return { ok: true, port: agentSession.activePort, health: null };
    }
    if (agentSession.discoveringPromise) {
      return agentSession.discoveringPromise;
    }

    agentSession.discoveringPromise = (async () => {
      let sawUnauthorized = false;
      for (let i = 0; i < AGENT_PORTS.length; i += 1) {
        const port = AGENT_PORTS[i];
        try {
          const health = await rawAgentCall(port, "GET", "/health", null, token);
          if (health && health.ok === true) {
            agentSession.activePort = port;
            return { ok: true, port, health };
          }
        } catch (err) {
          if (extractHttpStatus(err) === 401) {
            sawUnauthorized = true;
          }
        }
      }
      agentSession.activePort = null;
      return {
        ok: false,
        reason: sawUnauthorized ? "unauthorized" : "unreachable",
      };
    })();

    try {
      return await agentSession.discoveringPromise;
    } finally {
      agentSession.discoveringPromise = null;
    }
  }

  async function agentRequest(method, path, body) {
    const token = readAuthToken();
    if (!token) {
      return { ok: false, errorType: "missing_token", error: "Authentication token not configured." };
    }

    let port = agentSession.activePort;
    if (!port) {
      const disc = await discoverAgentPort(false);
      if (!disc.ok) {
        return { ok: false, errorType: disc.reason, error: "Local LyricSync agent unreachable." };
      }
      port = disc.port;
    }

    try {
      const data = await rawAgentCall(port, method, path, body, token);
      if (data && data.ok === false && typeof data.error === "string") {
        return { ok: false, errorType: "api_error", error: data.error, data };
      }
      return { ok: true, data };
    } catch (err) {
      const status = extractHttpStatus(err);
      if (status === 401 || status === 403) {
        return {
          ok: false,
          errorType: "unauthorized",
          error: "Agent rejected X-LyricSync-Token (re-run lyricsync-setup).",
        };
      }
      if (status >= 400 && status < 500) {
        return {
          ok: false,
          errorType: "http_" + status,
          error: extractErrorMessage(err, "Request rejected (" + status + ")."),
        };
      }

      // Connection failed on remembered port -> re-scan 47821..47825 once
      agentSession.activePort = null;
      const redisc = await discoverAgentPort(true);
      if (!redisc.ok) {
        return { ok: false, errorType: redisc.reason, error: "Local LyricSync agent unreachable." };
      }
      try {
        const retryData = await rawAgentCall(redisc.port, method, path, body, token);
        if (retryData && retryData.ok === false && typeof retryData.error === "string") {
          return { ok: false, errorType: "api_error", error: retryData.error, data: retryData };
        }
        return { ok: true, data: retryData };
      } catch (retryErr) {
        return {
          ok: false,
          errorType: "network",
          error: extractErrorMessage(retryErr, "Local LyricSync agent request failed."),
        };
      }
    }
  }

  function agentGetHealth() {
    return agentRequest("GET", "/health", null);
  }

  function agentGetUpdate() {
    return agentRequest("GET", "/update", null);
  }

  function agentPostUpdateInstall() {
    return agentRequest("POST", "/update/install", {});
  }

  function agentGetSettings() {
    return agentRequest("GET", "/settings", null);
  }

  function agentPostSettings(patch) {
    return agentRequest("POST", "/settings", patch);
  }

  function agentGetLyrics(spotifyUri) {
    return agentRequest("GET", "/lyrics?uri=" + encodeURIComponent(spotifyUri), null);
  }

  function agentPostResolve(payload) {
    return agentRequest("POST", "/resolve", payload);
  }

  function agentPostSync(payload) {
    return agentRequest("POST", "/sync", payload);
  }

  function agentGetStatus(jobId) {
    const qs = jobId ? "?job_id=" + encodeURIComponent(jobId) : "";
    return agentRequest("GET", "/status" + qs, null);
  }

  function agentPostConfirm(payload) {
    return agentRequest("POST", "/confirm", payload);
  }

  function agentPostOffset(spotifyUri, offsetMs) {
    return agentRequest("POST", "/offset", {
      spotify_uri: spotifyUri,
      offset_ms: Math.round(offsetMs),
    });
  }

  function agentPostPublish(spotifyUri, jobId) {
    return agentRequest("POST", "/publish", {
      spotify_uri: spotifyUri,
      job_id: jobId || null,
    });
  }

  function agentPostCancel(jobId, trackUri, userInitiated) {
    return agentRequest("POST", "/cancel", {
      job_id: jobId || null,
      track_uri: trackUri || null,
      user_initiated: Boolean(userInitiated),
    });
  }

  function agentPostTranslate(payload) {
    return agentRequest("POST", "/translate", payload);
  }

  // ============================================================================
  // Binary Search Active Line Helper
  // ============================================================================

  function findActiveLineIndex(lines, posMs) {
    if (!Array.isArray(lines) || lines.length === 0) {
      return -1;
    }
    if (posMs < lines[0].start_ms) {
      return -1;
    }
    let lo = 0;
    let hi = lines.length - 1;
    let best = 0;
    while (lo <= hi) {
      const mid = (lo + hi) >> 1;
      if (lines[mid].start_ms <= posMs) {
        best = mid;
        lo = mid + 1;
      } else {
        hi = mid - 1;
      }
    }
    return best;
  }

  // ============================================================================
  // Pure-JS Inline SVG Icons (Zero External CDNs)
  // ============================================================================

  function createMusicIcon(h, size) {
    return h(
      "svg",
      {
        width: size,
        height: size,
        viewBox: "0 0 24 24",
        fill: "currentColor",
        "aria-hidden": "true",
      },
      h("path", {
        d: "M12 3v10.55A4 4 0 1 0 14 17V7h4V3h-6z",
      })
    );
  }

  function createMicIcon(h, size) {
    return h(
      "svg",
      {
        width: size,
        height: size,
        viewBox: "0 0 24 24",
        fill: "currentColor",
        "aria-hidden": "true",
      },
      h("path", {
        d: "M12 1a4 4 0 0 0-4 4v6a4 4 0 0 0 8 0V5a4 4 0 0 0-4-4zm-6 10a1 1 0 0 0-2 0 8 8 0 0 0 7 7.93V21H8a1 1 0 1 0 0 2h8a1 1 0 1 0 0-2h-3v-2.07A8 8 0 0 0 20 11a1 1 0 1 0-2 0 6 6 0 0 1-12 0z",
      })
    );
  }

  // ============================================================================
  // Unified Lyrics Custom App React Component
  // ============================================================================

  function createAppComponent() {
    const React = Spicetify.React;
    const h = React.createElement;
    const { useState, useEffect, useRef, useCallback } = React;

    return function LyricSyncApp() {
      // Current track metadata
      const [track, setTrack] = useState(null);
      // Agent connectivity & persisted settings (loaded from SQLite via agent, never browser storage)
      const [agentStatus, setAgentStatus] = useState("checking"); // checking | ready | unreachable | missing_token | unauthorized
      const [autoSyncEnabled, setAutoSyncEnabled] = useState(true);
      const [settingsBusy, setSettingsBusy] = useState(false);

      // Unobtrusive app update state (populated solely from local agent `GET /health` & `GET /update`)
      const [updateAvailable, setUpdateAvailable] = useState(null); // { version, notes } | null
      const [updateStatus, setUpdateStatus] = useState({ state: "idle" });
      const [updateDismissed, setUpdateDismissed] = useState(false);

      // Real-time lyrics translation settings & BYOK state (persisted strictly in SQLite `settings`)
      const [translateEnabled, setTranslateEnabled] = useState(false);
      const [translateTargetLang, setTranslateTargetLang] = useState("ru");
      const [groqModel, setGroqModel] = useState(DEFAULT_GROQ_MODEL);
      const [groqApiBase, setGroqApiBase] = useState(DEFAULT_GROQ_API_BASE);
      const [hasGroqKey, setHasGroqKey] = useState(false);
      const [groqKeyPreview, setGroqKeyPreview] = useState(null);
      const [showTranslateDrawer, setShowTranslateDrawer] = useState(false);
      const [groqKeyInput, setGroqKeyInput] = useState("");
      const [groqApiBaseInput, setGroqApiBaseInput] = useState(DEFAULT_GROQ_API_BASE);
      const [translateSettingsBusy, setTranslateSettingsBusy] = useState(false);
      const [translateFeedback, setTranslateFeedback] = useState(null);

      // Lyrics & translation typography/style settings (persisted in SQLite `settings`, synced across all views)
      const [lyricsStyle, setLyricsStyle] = useState(DEFAULT_LYRICS_STYLE);
      const [showStyleDrawer, setShowStyleDrawer] = useState(false);
      const [topbarNeedsOffset, setTopbarNeedsOffset] = useState(false);

      // Active track translations (non-blocking background state, 1-to-1 aligned with displayed lines)
      const [translations, setTranslations] = useState([]);
      const [translationStatus, setTranslationStatus] = useState("idle"); // idle | loading | ok | same_language | no_api_key | rate_limited | error
      const [translationError, setTranslationError] = useState(null);
      const [translationModelUsed, setTranslationModelUsed] = useState(null);
      const [translateNonce, setTranslateNonce] = useState(0);

      // Lyrics presentation state
      // viewKind: "idle" | "non_track" | "loading" | "synced" | "static" | "instrumental" | "empty"
      const [viewKind, setViewKind] = useState("idle");
      // sourceKind: "spotify" | "local_cache" | "local_synced" | "local_pass2" | "lrclib" | "spotify_unsynced" | "lrclib_plain" | null
      const [sourceKind, setSourceKind] = useState(null);
      const [sourceLabel, setSourceLabel] = useState(null);
      const [syncMode, setSyncMode] = useState("unsynced");
      const [lines, setLines] = useState([]);
      const [staticText, setStaticText] = useState("");
      const [docPlain, setDocPlain] = useState("");
      const [docLyricsSource, setDocLyricsSource] = useState(null);
      const [attribution, setAttribution] = useState(null);
      const [offsetMs, setOffsetMs] = useState(0);

      // Sync job & progress banner state
      const [jobState, setJobState] = useState(null); // { jobId, status, progressPct, trigger, isPass2 }
      const [skipReason, setSkipReason] = useState(null);
      const [longTrackPaused, setLongTrackPaused] = useState(false);
      const [errorMessage, setErrorMessage] = useState(null);

      // Inline fallback states (zero popups / zero browser tabs)
      const [confirmation, setConfirmation] = useState(null); // { jobId, previewLines, provider }
      const [needsLyricsInput, setNeedsLyricsInput] = useState(false);
      const [pastedLyrics, setPastedLyrics] = useState("");
      const [localAudioPath, setLocalAudioPath] = useState("");
      const [localFileName, setLocalFileName] = useState("");

      // LRCLIB publish gate state (NEVER shown for spotify:local:)
      const [publishedToLrclib, setPublishedToLrclib] = useState(false);
      const [publishStatus, setPublishStatus] = useState({ kind: "not_applicable", reasons: [] });
      const [autoPublishHeld, setAutoPublishHeld] = useState(false);
      const [autoPublishReasons, setAutoPublishReasons] = useState([]);
      const [showPublishReview, setShowPublishReview] = useState(false);
      const [publishBusy, setPublishBusy] = useState(false);
      const [publishError, setPublishError] = useState(null);

      // Karaoke playback & auto-scroll state
      const [activeLineIndex, setActiveLineIndex] = useState(-1);
      const [userScrolling, setUserScrolling] = useState(false);

      // Mutable refs for race-free async pipeline, timers, and 60fps animation
      const mountedRef = useRef(true);
      const runIdRef = useRef(0);
      const currentUriRef = useRef("");
      const currentTrackRef = useRef(null);
      const autoSyncEnabledRef = useRef(true);
      const translateEnabledRef = useRef(false);
      const lyricsStyleRef = useRef(DEFAULT_LYRICS_STYLE);
      const styleSaveTimerRef = useRef(null);
      const translateSeqRef = useRef(0);
      const lastTranslateReqKeyRef = useRef("");
      const forceRefreshTranslateRef = useRef(false);
      const spotifyUnsyncedRef = useRef(null);
      const resolvedStaticRef = useRef(null); // { text, source }
      const activeJobRef = useRef(null); // { jobId, trackUri, trigger, isPass2 }
      const pendingAutoSyncRef = useRef(null); // { runId, track, unsyncedText }
      const debounceTimerRef = useRef(null);
      const pollTimerRef = useRef(null);
      const publishPollTimerRef = useRef(null);
      const updatePollTimerRef = useRef(null);
      const updateRecheckTimerRef = useRef(null);
      const updateStatusRef = useRef({ state: "idle" });
      const updateAvailableRef = useRef(null);
      const lastLocalAudioPathRef = useRef("");
      const lastJobIdRef = useRef(null);

      const linesRef = useRef([]);
      const syncModeRef = useRef("line_synced");
      const offsetMsRef = useRef(0);
      const activeLineIdxRef = useRef(-1);
      const lastPaintedPosRef = useRef(-1);
      const lineNodeRefs = useRef([]);
      const wordSpanRefs = useRef(new Map());
      const stageRef = useRef(null);
      const fileInputRef = useRef(null);
      const rafIdRef = useRef(0);
      const userScrollingRef = useRef(false);
      const scrollResumeTimerRef = useRef(null);
      const programmaticScrollUntilRef = useRef(0);

      linesRef.current = lines;
      syncModeRef.current = syncMode;
      offsetMsRef.current = offsetMs;
      autoSyncEnabledRef.current = autoSyncEnabled;
      translateEnabledRef.current = translateEnabled;
      lyricsStyleRef.current = lyricsStyle;

      const applySettingsSnapshot = useCallback((data, broadcast) => {
        if (!data || typeof data !== "object") return;
        if (typeof data.auto_sync_enabled === "boolean") {
          autoSyncEnabledRef.current = data.auto_sync_enabled;
          setAutoSyncEnabled(data.auto_sync_enabled);
        }
        if (typeof data.translate_enabled === "boolean") {
          translateEnabledRef.current = data.translate_enabled;
          setTranslateEnabled(data.translate_enabled);
        }
        if (typeof data.translate_target_lang === "string" && data.translate_target_lang.trim()) {
          setTranslateTargetLang(data.translate_target_lang.trim().toLowerCase());
        }
        if (typeof data.groq_model === "string" && data.groq_model.trim()) {
          setGroqModel(data.groq_model.trim());
        }
        if (typeof data.groq_api_base === "string" && data.groq_api_base.trim()) {
          const base = data.groq_api_base.trim();
          setGroqApiBase(base);
          setGroqApiBaseInput(base);
        }
        if (typeof data.has_groq_key === "boolean") {
          setHasGroqKey(data.has_groq_key);
        }
        if (data.groq_key_preview !== undefined) {
          setGroqKeyPreview(typeof data.groq_key_preview === "string" ? data.groq_key_preview : null);
        }
        if (data.style && typeof data.style === "object") {
          const normalizedStyle = normalizeLyricsStyle(data.style);
          lyricsStyleRef.current = normalizedStyle;
          setLyricsStyle(normalizedStyle);
          applyGlobalStyleVars(normalizedStyle);
        }
        if (broadcast && typeof window !== "undefined" && typeof CustomEvent === "function") {
          try {
            window.dispatchEvent(
              new CustomEvent(SETTINGS_SYNC_EVENT, {
                detail: Object.assign({}, data, { _source: "main" }),
              })
            );
          } catch (_) {
            // ignore
          }
        }
      }, []);

      // ----------------------------------------------------------------------
      // Timer & Cancellation Helpers
      // ----------------------------------------------------------------------

      const clearDebounceTimer = useCallback(() => {
        if (debounceTimerRef.current !== null) {
          clearTimeout(debounceTimerRef.current);
          debounceTimerRef.current = null;
        }
        pendingAutoSyncRef.current = null;
      }, []);

      const clearPollTimer = useCallback(() => {
        if (pollTimerRef.current !== null) {
          clearTimeout(pollTimerRef.current);
          pollTimerRef.current = null;
        }
      }, []);

      const clearPublishPollTimer = useCallback(() => {
        if (publishPollTimerRef.current !== null) {
          clearTimeout(publishPollTimerRef.current);
          publishPollTimerRef.current = null;
        }
      }, []);

      const clearUpdatePollTimer = useCallback(() => {
        if (updatePollTimerRef.current !== null) {
          clearTimeout(updatePollTimerRef.current);
          updatePollTimerRef.current = null;
        }
      }, []);

      const clearUpdateRecheckTimer = useCallback(() => {
        if (updateRecheckTimerRef.current !== null) {
          clearTimeout(updateRecheckTimerRef.current);
          updateRecheckTimerRef.current = null;
        }
      }, []);

      const applyUpdateSnapshot = useCallback((avail, status) => {
        if (avail && typeof avail === "object" && typeof avail.version === "string" && avail.version.trim()) {
          const normalized = {
            version: normalizeUpdateVersion(avail.version),
            notes: typeof avail.notes === "string" ? avail.notes : "",
          };
          updateAvailableRef.current = normalized;
          setUpdateAvailable(normalized);
          setUpdateDismissed(updateUiSession.dismissedVersion === normalized.version);
        } else if (avail === null) {
          updateAvailableRef.current = null;
          setUpdateAvailable(null);
          setUpdateDismissed(false);
        }

        if (status && typeof status === "object" && typeof status.state === "string") {
          updateStatusRef.current = status;
          setUpdateStatus(status);
        }
      }, []);

      const pollUpdateProgress = useCallback(async () => {
        clearUpdatePollTimer();
        if (!mountedRef.current) return;

        const res = await agentGetUpdate();
        if (!mountedRef.current) return;

        if (!res.ok) {
          // Once the agent enters `applying`, it gracefully exits so `lyricsync-setup --update`
          // can swap binaries and briefly restart Spotify — keep showing "Applying update..." cleanly.
          if (updateStatusRef.current && updateStatusRef.current.state === "applying") {
            return;
          }
          const errStatus = {
            state: "error",
            message: res.error || "Lost connection to local LyricSync agent.",
          };
          updateStatusRef.current = errStatus;
          setUpdateStatus(errStatus);
          return;
        }

        const data = res.data || {};
        applyUpdateSnapshot(
          data.update_available !== undefined ? data.update_available : undefined,
          data.update_status
        );

        const nextState = data.update_status && data.update_status.state;
        if (isActiveUpdateState(nextState)) {
          updatePollTimerRef.current = setTimeout(() => {
            pollUpdateProgress();
          }, UPDATE_POLL_INTERVAL_MS);
        }
      }, [clearUpdatePollTimer, applyUpdateSnapshot]);

      const syncUpdateFromHealthPayload = useCallback(
        (health) => {
          if (!health || typeof health !== "object") return;
          applyUpdateSnapshot(
            health.update_available !== undefined ? health.update_available : null,
            health.update_status || { state: "idle" }
          );
          if (health.update_status && isActiveUpdateState(health.update_status.state)) {
            if (updatePollTimerRef.current === null) {
              updatePollTimerRef.current = setTimeout(() => {
                pollUpdateProgress();
              }, UPDATE_POLL_INTERVAL_MS);
            }
          }
        },
        [applyUpdateSnapshot, pollUpdateProgress]
      );

      const pollPublishLifecycle = useCallback(
        async (runId, trackUri, attempt) => {
          clearPublishPollTimer();
          if (!mountedRef.current || runIdRef.current !== runId || attempt >= 30) {
            return;
          }
          const res = await agentGetLyrics(trackUri);
          if (!mountedRef.current || runIdRef.current !== runId) return;
          if (!res.ok || !res.data || !res.data.found) return;

          const nextStatus = parsePublishStatus(
            res.data.lrclib_publish_status ||
              (res.data.document && res.data.document.lrclib_publish_status),
            Boolean(res.data.published_to_lrclib),
            false,
            []
          );
          setPublishStatus(nextStatus);
          setPublishedToLrclib(nextStatus.kind === "published");
          if (nextStatus.kind === "held_for_review" || nextStatus.kind === "failed") {
            setAutoPublishHeld(true);
            setAutoPublishReasons(nextStatus.reasons || []);
          } else if (nextStatus.kind === "published" || nextStatus.kind === "not_applicable") {
            setAutoPublishHeld(false);
          }

          if (nextStatus.kind === "publishing") {
            publishPollTimerRef.current = setTimeout(() => {
              pollPublishLifecycle(runId, trackUri, attempt + 1);
            }, 1500);
          }
        },
        [clearPublishPollTimer]
      );

      const cancelActiveJobOnAgent = useCallback(
        (userInitiated) => {
          clearDebounceTimer();
          clearPollTimer();
          clearPublishPollTimer();
          const active = activeJobRef.current;
          activeJobRef.current = null;
          if (active && (active.jobId || active.trackUri)) {
            agentPostCancel(active.jobId, active.trackUri, Boolean(userInitiated)).catch(() => {});
          }
        },
        [clearDebounceTimer, clearPollTimer, clearPublishPollTimer]
      );

      // ----------------------------------------------------------------------
      // 60fps Karaoke Frame Updater (Zero React Re-renders Per Frame)
      // ----------------------------------------------------------------------

      const paintWordSpansForLine = useCallback((lineIdx, effectivePosMs) => {
        if (syncModeRef.current !== "word_synced" || lineIdx < 0) return;
        const line = linesRef.current[lineIdx];
        if (!line || !Array.isArray(line.words) || line.words.length === 0) return;

        for (let wIdx = 0; wIdx < line.words.length; wIdx += 1) {
          const span = wordSpanRefs.current.get(lineIdx + ":" + wIdx);
          if (!span) continue;
          const word = line.words[wIdx];
          if (effectivePosMs >= word.end_ms) {
            if (!span.classList.contains("lyricsync-word--sung")) {
              span.classList.add("lyricsync-word--sung");
              span.classList.remove("lyricsync-word--upcoming");
              span.style.removeProperty("--ls-word-fill");
            }
          } else if (effectivePosMs <= word.start_ms) {
            if (!span.classList.contains("lyricsync-word--upcoming")) {
              span.classList.add("lyricsync-word--upcoming");
              span.classList.remove("lyricsync-word--sung");
              span.style.removeProperty("--ls-word-fill");
            }
          } else {
            span.classList.remove("lyricsync-word--sung");
            span.classList.remove("lyricsync-word--upcoming");
            const dur = Math.max(1, word.end_ms - word.start_ms);
            const pct = Math.max(0, Math.min(100, ((effectivePosMs - word.start_ms) / dur) * 100));
            span.style.setProperty("--ls-word-fill", pct.toFixed(1) + "%");
          }
        }
      }, []);

      const updateKaraokeFrame = useCallback(() => {
        const curLines = linesRef.current;
        if (!curLines || curLines.length === 0) return;
        const effectivePosMs = Math.max(0, getPlayerProgressMs() + offsetMsRef.current);
        const idx = findActiveLineIndex(curLines, effectivePosMs);

        if (idx === activeLineIdxRef.current && effectivePosMs === lastPaintedPosRef.current) {
          return;
        }
        lastPaintedPosRef.current = effectivePosMs;

        if (idx !== activeLineIdxRef.current) {
          activeLineIdxRef.current = idx;
          setActiveLineIndex(idx);
        }

        if (idx >= 0) {
          paintWordSpansForLine(idx, effectivePosMs);
        }
      }, [paintWordSpansForLine]);

      // Start/stop requestAnimationFrame loop only when viewing synced lyrics
      useEffect(() => {
        if (viewKind !== "synced" || lines.length === 0) {
          if (rafIdRef.current) {
            cancelAnimationFrame(rafIdRef.current);
            rafIdRef.current = 0;
          }
          return undefined;
        }

        let stopped = false;

        function tick() {
          if (stopped || !mountedRef.current) return;
          updateKaraokeFrame();
          rafIdRef.current = requestAnimationFrame(tick);
        }

        updateKaraokeFrame();
        rafIdRef.current = requestAnimationFrame(tick);

        return () => {
          stopped = true;
          if (rafIdRef.current) {
            cancelAnimationFrame(rafIdRef.current);
            rafIdRef.current = 0;
          }
        };
      }, [viewKind, lines, updateKaraokeFrame]);

      // Smoothly auto-scroll active line into center view unless user scrolled manually
      useEffect(() => {
        if (viewKind !== "synced" || activeLineIndex < 0 || userScrollingRef.current) {
          return;
        }
        const node = lineNodeRefs.current[activeLineIndex];
        if (node && typeof node.scrollIntoView === "function") {
          programmaticScrollUntilRef.current = Date.now() + 550;
          node.scrollIntoView({ behavior: "smooth", block: "center" });
        }
      }, [viewKind, activeLineIndex]);

      // Paint active line word fills immediately after activeLineIndex changes
      useEffect(() => {
        lastPaintedPosRef.current = -1;
        if (viewKind === "synced" && activeLineIndex >= 0) {
          const effectivePosMs = Math.max(0, getPlayerProgressMs() + offsetMsRef.current);
          lastPaintedPosRef.current = effectivePosMs;
          paintWordSpansForLine(activeLineIndex, effectivePosMs);
        }
      }, [viewKind, activeLineIndex, lines, syncMode, offsetMs, paintWordSpansForLine]);

      // ----------------------------------------------------------------------
      // Status Polling (300ms) & Live Swap on Ready
      // ----------------------------------------------------------------------

      const pollJobStatus = useCallback(
        async (runId, jobId, trackObj, trigger, isPass2) => {
          clearPollTimer();
          if (!mountedRef.current || runIdRef.current !== runId) return;

          const res = await agentGetStatus(jobId);
          if (!mountedRef.current || runIdRef.current !== runId) return;

          if (!res.ok) {
            if (res.errorType === "unreachable" || res.errorType === "missing_token" || res.errorType === "unauthorized") {
              setAgentStatus(res.errorType);
            }
            activeJobRef.current = null;
            setJobState(null);
            setErrorMessage(res.error || "Lost connection to local LyricSync agent.");
            return;
          }

          const payload = res.data;
          if (!payload || !payload.status) {
            pollTimerRef.current = setTimeout(() => {
              pollJobStatus(runId, jobId, trackObj, trigger, isPass2);
            }, STATUS_POLL_INTERVAL_MS);
            return;
          }

          const st = payload.status;
          const stateName = st.state || "idle";

          if (isActiveJobState(stateName)) {
            setJobState({
              jobId,
              status: st,
              progressPct: Number(payload.progress_pct) || 0,
              trigger,
              isPass2,
            });
            pollTimerRef.current = setTimeout(() => {
              pollJobStatus(runId, jobId, trackObj, trigger, isPass2);
            }, STATUS_POLL_INTERVAL_MS);
            return;
          }

          if (stateName === "needs_confirmation") {
            const preview = payload.confirmation_preview;
            const previewLines =
              preview && Array.isArray(preview.preview_lines)
                ? preview.preview_lines.slice(0, 3)
                : [];
            setJobState(null);
            setNeedsLyricsInput(false);
            setConfirmation({
              jobId,
              previewLines,
              provider: (preview && preview.provider) || null,
            });
            return;
          }

          if (stateName === "needs_lyrics_input") {
            setJobState(null);
            setConfirmation(null);
            setNeedsLyricsInput(true);
            return;
          }

          if (stateName === "ready") {
            activeJobRef.current = null;
            lastJobIdRef.current = jobId;
            setJobState(null);
            setConfirmation(null);
            setNeedsLyricsInput(false);
            setErrorMessage(null);
            setSkipReason(null);
            setLongTrackPaused(false);
            setShowPublishReview(false);
            setPublishError(null);

            const parsed = documentFromAgentData(
              payload.document,
              null,
              null,
              trackObj.duration_ms
            );

            if (parsed && parsed.instrumental && parsed.lines.length === 0) {
              setLines([]);
              setSyncMode("unsynced");
              setAttribution(null);
              setSourceLabel(null);
              setSourceKind(null);
              setPublishStatus({ kind: "not_applicable", reasons: [] });
              setPublishedToLrclib(false);
              setAutoPublishHeld(false);
              setViewKind("instrumental");
              return;
            }

            if (parsed && parsed.lines.length > 0) {
              activeLineIdxRef.current = -1;
              wordSpanRefs.current.clear();
              const nextSrcLabel = formatProviderDisplayLabel(
                isPass2 ? "local_pass2" : "local_synced",
                parsed.attribution,
                payload.source_label || parsed.source_label || "Local AI"
              );
              const localTrack = Boolean(trackObj.is_local || isLocalUri(trackObj.spotify_uri));
              const nextPubStatus = localTrack
                ? { kind: "not_applicable", reasons: [] }
                : parsePublishStatus(
                    payload.lrclib_publish_status || parsed.lrclib_publish_status,
                    Boolean(payload.published_to_lrclib),
                    Boolean(payload.auto_publish_held),
                    payload.auto_publish_reasons
                  );

              setLines(parsed.lines);
              setSyncMode(parsed.sync_mode);
              setDocPlain(parsed.plain || "");
              setDocLyricsSource(parsed.source || null);
              setAttribution(parsed.attribution || null);
              setOffsetMs(parsed.offset_ms || 0);
              setSourceKind(isPass2 ? "local_pass2" : "local_synced");
              setSourceLabel(nextSrcLabel || "Local AI");
              setViewKind("synced");

              setPublishStatus(nextPubStatus);
              setPublishedToLrclib(nextPubStatus.kind === "published");
              setAutoPublishHeld(
                !localTrack &&
                  (nextPubStatus.kind === "held_for_review" || nextPubStatus.kind === "failed")
              );
              setAutoPublishReasons(
                nextPubStatus.reasons.length > 0
                  ? nextPubStatus.reasons
                  : Array.isArray(payload.auto_publish_reasons)
                    ? payload.auto_publish_reasons
                    : []
              );

              if (nextPubStatus.kind === "publishing") {
                publishPollTimerRef.current = setTimeout(() => {
                  pollPublishLifecycle(runId, trackObj.spotify_uri, 0);
                }, 1500);
              }
              return;
            }

            setErrorMessage("Alignment completed without synchronized lines.");
            return;
          }

          if (stateName === "skipped") {
            activeJobRef.current = null;
            setJobState(null);
            const reason = st.reason || "skipped";
            if (reason === "duration_exceeds_12m") {
              setLongTrackPaused(true);
            } else {
              setSkipReason(reason);
            }
            return;
          }

          if (stateName === "error") {
            activeJobRef.current = null;
            setJobState(null);
            setErrorMessage(st.message || "Synchronization failed.");
            return;
          }

          // Idle (e.g. cancelled)
          activeJobRef.current = null;
          setJobState(null);
        },
        [clearPollTimer, pollPublishLifecycle]
      );

      // ----------------------------------------------------------------------
      // Start Sync Job Helper (Auto, Manual, Pass 2, Local Audio, Pasted Lyrics)
      // ----------------------------------------------------------------------

      const startSyncJob = useCallback(
        async (runId, trackObj, options) => {
          if (!mountedRef.current || runIdRef.current !== runId) return;
          if (!trackObj || trackObj.isNonTrack) return;

          const trigger = (options && options.trigger) || "manual";
          const forcePass2 = Boolean(options && options.forcePass2);
          const ignoreInstrumental = Boolean(options && options.ignoreInstrumental);
          const userLyrics = (options && options.userLyrics) || null;
          const localPath = (options && options.localAudioPath) || null;
          const unsynced =
            options && options.spotifyUnsyncedLyrics !== undefined
              ? options.spotifyUnsyncedLyrics
              : spotifyUnsyncedRef.current;

          clearDebounceTimer();
          clearPollTimer();
          clearPublishPollTimer();
          setErrorMessage(null);
          setConfirmation(null);
          if (userLyrics) {
            setNeedsLyricsInput(false);
          }

          if (localPath) {
            lastLocalAudioPathRef.current = localPath;
          }

          const resolvedStatic = resolvedStaticRef.current;
          const resolvedStaticText =
            options && options.resolvedStaticLyrics !== undefined
              ? options.resolvedStaticLyrics
              : resolvedStatic && resolvedStatic.text
                ? resolvedStatic.text
                : null;
          const resolvedStaticSource =
            options && options.resolvedStaticSource !== undefined
              ? options.resolvedStaticSource
              : resolvedStatic && resolvedStatic.source
                ? resolvedStatic.source
                : null;

          const reqPayload = {
            trigger,
            track: {
              spotify_uri: trackObj.spotify_uri,
              track_name: trackObj.track_name,
              artist_name: trackObj.artist_name,
              album_name: trackObj.album_name,
              duration_ms: trackObj.duration_ms,
              is_local: Boolean(trackObj.is_local || isLocalUri(trackObj.spotify_uri)),
            },
            spotify_unsynced_lyrics: unsynced || null,
            resolved_static_lyrics: userLyrics ? null : resolvedStaticText || null,
            resolved_static_source: userLyrics ? null : resolvedStaticSource || null,
            user_lyrics: userLyrics || null,
            force_pass2: forcePass2,
            ignore_instrumental: ignoreInstrumental,
            local_audio_path: localPath || null,
            lang_hint: null,
          };

          const res = await agentPostSync(reqPayload);
          if (!mountedRef.current || runIdRef.current !== runId) return;

          if (!res.ok) {
            if (res.errorType === "unreachable" || res.errorType === "missing_token" || res.errorType === "unauthorized") {
              setAgentStatus(res.errorType);
            }
            setErrorMessage(res.error || "Could not start sync job.");
            return;
          }

          setAgentStatus("ready");
          const data = res.data || {};

          if (data.skipped) {
            const reason = data.skip_reason || "skipped";
            if (reason === "duration_exceeds_12m") {
              setLongTrackPaused(true);
            } else {
              setSkipReason(reason);
            }
            return;
          }

          if (data.accepted && data.job_id) {
            setSkipReason(null);
            setLongTrackPaused(false);
            activeJobRef.current = {
              jobId: data.job_id,
              trackUri: trackObj.spotify_uri,
              trigger,
              isPass2: forcePass2,
            };
            lastJobIdRef.current = data.job_id;
            const initialStatus = data.status || { state: "fetching_lyrics" };
            setJobState({
              jobId: data.job_id,
              status: initialStatus,
              progressPct: 10,
              trigger,
              isPass2: forcePass2,
            });
            pollJobStatus(runId, data.job_id, trackObj, trigger, forcePass2);
          }
        },
        [clearDebounceTimer, clearPollTimer, clearPublishPollTimer, pollJobStatus]
      );

      // ----------------------------------------------------------------------
      // Step 4 — 2.5s Playback Debounce Scheduler
      // ----------------------------------------------------------------------

      const scheduleAutoSyncDebounce = useCallback(
        (runId, trackObj, unsyncedText) => {
          clearDebounceTimer();
          if (!mountedRef.current || runIdRef.current !== runId) return;
          if (!autoSyncEnabledRef.current) return;
          if (!trackObj || trackObj.isNonTrack) return;
          if (trackObj.is_local || isLocalUri(trackObj.spotify_uri)) return;
          if (trackObj.duration_ms > MAX_AUTO_SYNC_DURATION_MS) {
            setLongTrackPaused(true);
            return;
          }

          pendingAutoSyncRef.current = { runId, track: trackObj, unsyncedText };
          if (!isPlayerPlaying()) {
            // Wait quietly until user resumes playback, then begin the 2.5s debounce
            return;
          }

          debounceTimerRef.current = setTimeout(() => {
            debounceTimerRef.current = null;
            if (!mountedRef.current || runIdRef.current !== runId) return;
            if (!autoSyncEnabledRef.current) return;
            const liveUri =
              typeof Spicetify !== "undefined" &&
              Spicetify.Player &&
              Spicetify.Player.data &&
              Spicetify.Player.data.item &&
              Spicetify.Player.data.item.uri;
            if (liveUri && liveUri !== trackObj.spotify_uri) return;
            if (!isPlayerPlaying()) {
              pendingAutoSyncRef.current = { runId, track: trackObj, unsyncedText };
              return;
            }
            pendingAutoSyncRef.current = null;
            startSyncJob(runId, trackObj, {
              trigger: "auto",
              spotifyUnsyncedLyrics: unsyncedText,
              forcePass2: false,
            });
          }, AUTO_SYNC_DEBOUNCE_MS);
        },
        [clearDebounceTimer, startSyncJob]
      );

      // ----------------------------------------------------------------------
      // Multi-Provider Resolve + Automatic Zero-Click Sync Pipeline
      // (Runs ONLY When Mounted on Track; Zero Direct External API Calls)
      // ----------------------------------------------------------------------

      const runTrackPipeline = useCallback(
        async (forceReload) => {
          const playerData =
            typeof Spicetify !== "undefined" && Spicetify.Player
              ? Spicetify.Player.data
              : null;
          const nextTrack = extractTrackMetadata(playerData);

          if (!nextTrack) {
            if (currentUriRef.current !== "") {
              cancelActiveJobOnAgent(false);
              runIdRef.current += 1;
              currentUriRef.current = "";
              currentTrackRef.current = null;
              spotifyUnsyncedRef.current = null;
              resolvedStaticRef.current = null;
              setTrack(null);
              setViewKind("idle");
              setLines([]);
              setStaticText("");
              setAttribution(null);
              setJobState(null);
              setConfirmation(null);
              setNeedsLyricsInput(false);
              setErrorMessage(null);
              setSkipReason(null);
              setLongTrackPaused(false);
              translateSeqRef.current += 1;
              lastTranslateReqKeyRef.current = "";
              setTranslations([]);
              setTranslationStatus("idle");
              setTranslationError(null);
              setTranslationModelUsed(null);
            }
            return;
          }

          const nextKey = nextTrack.isNonTrack
            ? "__nontrack__:" + nextTrack.spotify_uri + ":" + nextTrack.type
            : nextTrack.spotify_uri;

          if (!forceReload && nextKey === currentUriRef.current) {
            return;
          }

          // Immediately cancel any previous track's sync job (`user_initiated: false`)
          cancelActiveJobOnAgent(false);

          const runId = runIdRef.current + 1;
          runIdRef.current = runId;
          currentUriRef.current = nextKey;
          currentTrackRef.current = nextTrack;
          spotifyUnsyncedRef.current = null;
          resolvedStaticRef.current = null;
          lastLocalAudioPathRef.current = "";
          lastJobIdRef.current = null;
          activeLineIdxRef.current = -1;
          wordSpanRefs.current.clear();

          setTrack(nextTrack);
          setLines([]);
          setStaticText("");
          setDocPlain("");
          setDocLyricsSource(null);
          setAttribution(null);
          setSourceKind(null);
          setSourceLabel(null);
          setSyncMode("unsynced");
          setOffsetMs(0);
          setActiveLineIndex(-1);
          setJobState(null);
          setConfirmation(null);
          setNeedsLyricsInput(false);
          setPastedLyrics("");
          setLocalAudioPath("");
          setLocalFileName("");
          setSkipReason(null);
          setLongTrackPaused(false);
          setErrorMessage(null);
          setPublishedToLrclib(false);
          setPublishStatus({ kind: "not_applicable", reasons: [] });
          setAutoPublishHeld(false);
          setAutoPublishReasons([]);
          setShowPublishReview(false);
          setPublishError(null);
          translateSeqRef.current += 1;
          lastTranslateReqKeyRef.current = "";
          setTranslations([]);
          setTranslationStatus("idle");
          setTranslationError(null);
          setTranslationModelUsed(null);
          userScrollingRef.current = false;
          setUserScrolling(false);

          // Strict guard: never run auto-sync on non-track items (podcasts, audiobooks, ads)
          if (nextTrack.isNonTrack) {
            setViewKind("non_track");
            return;
          }

          setViewKind("loading");

          // ------------------------------------------------------------------
          // Step 1 — Native Spotify `color-lyrics` via CosmosAsync / LyricsAPI
          // ------------------------------------------------------------------
          let spotifyRenderedSynced = false;
          let spotifySyncMode = "line_synced";
          let spotifyUnsyncedText = null;
          let spotifyLyricsPayload = null;

          if (!nextTrack.is_local) {
            const spotifyRes = await fetchSpotifyColorLyrics(nextTrack);
            if (!mountedRef.current || runIdRef.current !== runId) return;

            if (spotifyRes && spotifyRes.kind === "synced" && spotifyRes.lines.length > 0) {
              // Render native Spotify synced lyrics immediately for zero perceived latency,
              // while still querying `POST /resolve` in the background to check local cache
              // or upgrade smoothly if word-synced lyrics are available.
              spotifyRenderedSynced = true;
              spotifySyncMode = spotifyRes.sync_mode;
              setLines(spotifyRes.lines);
              setSyncMode(spotifyRes.sync_mode);
              setDocPlain(spotifyRes.plain || "");
              setAttribution({ provider_name: "Spotify" });
              setSourceKind("spotify");
              setSourceLabel("Spotify");
              setPublishStatus({ kind: "not_applicable", reasons: [] });
              setViewKind("synced");
              spotifyLyricsPayload = {
                sync_type: spotifyRes.sync_type || "LINE_SYNCED",
                lines: spotifyRes.lines,
                plain_text: spotifyRes.plain || null,
              };
            } else if (spotifyRes && spotifyRes.kind === "unsynced" && spotifyRes.plain) {
              // Immediately render UNSYNCED static lyrics so user can read them right away,
              // and forward them to `POST /resolve` as Source #1.
              spotifyUnsyncedText = spotifyRes.plain;
              spotifyUnsyncedRef.current = spotifyUnsyncedText;
              resolvedStaticRef.current = {
                text: spotifyUnsyncedText,
                source: "spotify_unsynced",
              };
              setStaticText(spotifyUnsyncedText);
              setAttribution({ provider_name: "Spotify" });
              setSourceKind("spotify_unsynced");
              setSourceLabel("Spotify");
              setSyncMode("unsynced");
              setViewKind("static");
              spotifyLyricsPayload = {
                sync_type: "UNSYNCED",
                lines: [],
                plain_text: spotifyUnsyncedText,
              };
            }
          }

          // ------------------------------------------------------------------
          // Step 2 — Local Agent Multi-Provider Resolve (`POST /resolve`)
          // ------------------------------------------------------------------
          let agentAvailable = false;
          let effectiveAutoSync = autoSyncEnabledRef.current;
          let autoSkippedReason = null;

          const disc = await discoverAgentPort(false);
          if (!mountedRef.current || runIdRef.current !== runId) return;

          if (disc.ok) {
            agentAvailable = true;
            setAgentStatus("ready");
            if (disc.health) {
              if (typeof disc.health.auto_sync_enabled === "boolean") {
                effectiveAutoSync = disc.health.auto_sync_enabled;
                autoSyncEnabledRef.current = effectiveAutoSync;
                setAutoSyncEnabled(effectiveAutoSync);
              }
              syncUpdateFromHealthPayload(disc.health);
            }
            const settingsRes = await agentGetSettings();
            if (!mountedRef.current || runIdRef.current !== runId) return;
            if (settingsRes.ok && settingsRes.data) {
              applySettingsSnapshot(settingsRes.data, false);
              if (typeof settingsRes.data.auto_sync_enabled === "boolean") {
                effectiveAutoSync = settingsRes.data.auto_sync_enabled;
              }
            } else if (
              !settingsRes.ok &&
              (settingsRes.errorType === "unreachable" ||
                settingsRes.errorType === "missing_token" ||
                settingsRes.errorType === "unauthorized")
            ) {
              agentAvailable = false;
              setAgentStatus(settingsRes.errorType);
            }

            if (agentAvailable) {
              const resolveRes = await agentPostResolve({
                track: {
                  spotify_uri: nextTrack.spotify_uri,
                  track_name: nextTrack.track_name,
                  artist_name: nextTrack.artist_name,
                  album_name: nextTrack.album_name,
                  duration_ms: nextTrack.duration_ms,
                  is_local: Boolean(nextTrack.is_local || isLocalUri(nextTrack.spotify_uri)),
                },
                isrc: nextTrack.isrc || null,
                spotify_lyrics: spotifyLyricsPayload,
              });
              if (!mountedRef.current || runIdRef.current !== runId) return;

              if (resolveRes.ok && resolveRes.data) {
                const resolved = resolveRes.data;
                const savedOffsetMs = Number.isFinite(Number(resolved.offset_ms))
                  ? Math.round(Number(resolved.offset_ms))
                  : 0;
                autoSkippedReason = resolved.auto_skipped_reason || null;

                if (resolved.status === "synced" && resolved.document) {
                  const parsedDoc = documentFromAgentData(
                    resolved.document,
                    null,
                    null,
                    nextTrack.duration_ms
                  );
                  if (parsedDoc && parsedDoc.lines.length > 0) {
                    const shouldUpgrade =
                      !spotifyRenderedSynced ||
                      Boolean(resolved.from_local_cache) ||
                      (parsedDoc.sync_mode === "word_synced" && spotifySyncMode !== "word_synced") ||
                      (resolved.provider && resolved.provider !== "spotify");

                    setOffsetMs(savedOffsetMs !== 0 ? savedOffsetMs : parsedDoc.offset_ms || 0);
                    if (shouldUpgrade) {
                      activeLineIdxRef.current = -1;
                      wordSpanRefs.current.clear();
                      const resolvedSourceKind = resolved.from_local_cache
                        ? "local_cache"
                        : resolved.provider || "external";
                      const resolvedSourceLabel = formatProviderDisplayLabel(
                        resolvedSourceKind,
                        parsedDoc.attribution,
                        resolved.source_label || parsedDoc.source_label
                      );
                      const localTrack = Boolean(
                        nextTrack.is_local || isLocalUri(nextTrack.spotify_uri)
                      );
                      const resolvedPubStatus = localTrack
                        ? { kind: "not_applicable", reasons: [] }
                        : parsePublishStatus(
                            resolved.lrclib_publish_status || parsedDoc.lrclib_publish_status,
                            Boolean(resolved.published_to_lrclib),
                            false,
                            []
                          );

                      setLines(parsedDoc.lines);
                      setSyncMode(parsedDoc.sync_mode);
                      setDocPlain(parsedDoc.plain || "");
                      setDocLyricsSource(parsedDoc.source || null);
                      setAttribution(parsedDoc.attribution || null);
                      setPublishStatus(resolvedPubStatus);
                      setPublishedToLrclib(resolvedPubStatus.kind === "published");
                      setAutoPublishHeld(
                        !localTrack &&
                          !parsedDoc.attribution &&
                          (resolvedPubStatus.kind === "held_for_review" ||
                            resolvedPubStatus.kind === "failed")
                      );
                      setAutoPublishReasons(resolvedPubStatus.reasons || []);
                      setSourceKind(resolvedSourceKind);
                      setSourceLabel(resolvedSourceLabel || null);
                      setViewKind("synced");

                      if (resolvedPubStatus.kind === "publishing") {
                        publishPollTimerRef.current = setTimeout(() => {
                          pollPublishLifecycle(runId, nextTrack.spotify_uri, 0);
                        }, 1500);
                      }
                    }
                    // Synced lyrics resolved -> STOP cleanly (do NOT run local AI alignment)
                    return;
                  }
                }

                // If Spotify already rendered native synced lyrics, keep them and STOP.
                if (spotifyRenderedSynced) {
                  setOffsetMs(savedOffsetMs);
                  return;
                }

                if (resolved.status === "static" && resolved.document && resolved.document.plain) {
                  const staticPlain = String(resolved.document.plain).trim();
                  if (staticPlain) {
                    const attr = normalizeAttribution(resolved.document.attribution);
                    const sKind =
                      resolved.provider === "spotify"
                        ? "spotify_unsynced"
                        : resolved.provider || "plain";
                    resolvedStaticRef.current = {
                      text: staticPlain,
                      source: resolved.document.source || null,
                    };
                    setStaticText(staticPlain);
                    setAttribution(attr);
                    setSourceKind(sKind);
                    setSourceLabel(
                      formatProviderDisplayLabel(
                        sKind,
                        attr,
                        resolved.source_label || resolved.document.source_label
                      ) || null
                    );
                    setSyncMode("unsynced");
                    setViewKind("static");
                  }
                } else if (
                  (resolved.status === "instrumental" || resolved.instrumental === true) &&
                  !spotifyUnsyncedText
                ) {
                  setLines([]);
                  setSyncMode("unsynced");
                  setSourceKind(null);
                  setSourceLabel(null);
                  setPublishStatus({ kind: "not_applicable", reasons: [] });
                  setViewKind("instrumental");
                  return;
                } else if (!spotifyUnsyncedText) {
                  setViewKind("empty");
                }
              } else if (
                !resolveRes.ok &&
                (resolveRes.errorType === "unreachable" ||
                  resolveRes.errorType === "missing_token" ||
                  resolveRes.errorType === "unauthorized")
              ) {
                agentAvailable = false;
                setAgentStatus(resolveRes.errorType);
              }
            }
          } else {
            setAgentStatus(disc.reason || "unreachable");
          }

          // If native Spotify synced lyrics are already displayed (even if agent is offline), STOP.
          if (spotifyRenderedSynced) {
            return;
          }

          if (!agentAvailable) {
            if (!spotifyUnsyncedText) {
              setViewKind("empty");
            }
            return;
          }

          // ------------------------------------------------------------------
          // Step 3 — Automatic Zero-Click Sync (2.5s Playback Debounce)
          // ------------------------------------------------------------------
          if (nextTrack.is_local) {
            // Local files never auto-run yt-dlp and never publish to LRCLIB
            return;
          }

          if (nextTrack.duration_ms > MAX_AUTO_SYNC_DURATION_MS) {
            setLongTrackPaused(true);
            return;
          }

          if (autoSkippedReason) {
            setSkipReason(autoSkippedReason);
            return;
          }

          if (!effectiveAutoSync) {
            return;
          }

          scheduleAutoSyncDebounce(runId, nextTrack, spotifyUnsyncedText);
        },
        [
          cancelActiveJobOnAgent,
          scheduleAutoSyncDebounce,
          pollPublishLifecycle,
          applySettingsSnapshot,
          syncUpdateFromHealthPayload,
        ]
      );

      // Read `update_available` from local agent `GET /health` when ready (zero GitHub calls from Spotify).
      // Includes one delayed follow-up check so the pill appears shortly after the agent's 10s startup check.
      useEffect(() => {
        if (agentStatus !== "ready") {
          clearUpdateRecheckTimer();
          return undefined;
        }

        let cancelled = false;
        const refreshHealthUpdate = async () => {
          const res = await agentGetHealth();
          if (cancelled || !mountedRef.current || !res.ok || !res.data) return;
          syncUpdateFromHealthPayload(res.data);
        };

        refreshHealthUpdate();
        if (!updateAvailableRef.current && !isActiveUpdateState(updateStatusRef.current.state)) {
          clearUpdateRecheckTimer();
          updateRecheckTimerRef.current = setTimeout(() => {
            updateRecheckTimerRef.current = null;
            if (!cancelled && mountedRef.current && !updateAvailableRef.current) {
              refreshHealthUpdate();
            }
          }, UPDATE_HEALTH_RECHECK_DELAY_MS);
        }

        return () => {
          cancelled = true;
          clearUpdateRecheckTimer();
        };
      }, [agentStatus, clearUpdateRecheckTimer, syncUpdateFromHealthPayload]);

      // ----------------------------------------------------------------------
      // Non-Blocking Background Lyrics Translation (`POST /translate`)
      // ----------------------------------------------------------------------

      useEffect(() => {
        if (!translateEnabled || agentStatus !== "ready" || !track || track.isNonTrack) {
          translateSeqRef.current += 1;
          lastTranslateReqKeyRef.current = "";
          setTranslations([]);
          setTranslationStatus("idle");
          setTranslationError(null);
          setTranslationModelUsed(null);
          return;
        }

        let inputLines = null;
        if (viewKind === "synced" && lines.length > 0) {
          inputLines = lines.map((l) => (l && typeof l.text === "string" ? l.text : ""));
        } else if (viewKind === "static" && staticText.trim()) {
          inputLines = staticText.split(/\r?\n/);
        }

        if (!inputLines || inputLines.length === 0) {
          return;
        }

        const firstLine = inputLines[0] || "";
        const lastLine = inputLines[inputLines.length - 1] || "";
        const reqKey = [
          track.spotify_uri,
          translateTargetLang,
          viewKind,
          inputLines.length,
          firstLine,
          lastLine,
          translateNonce,
        ].join("\u001f");

        if (lastTranslateReqKeyRef.current === reqKey) {
          return;
        }
        lastTranslateReqKeyRef.current = reqKey;

        const forceRefresh = Boolean(forceRefreshTranslateRef.current);
        forceRefreshTranslateRef.current = false;

        const seq = translateSeqRef.current + 1;
        translateSeqRef.current = seq;
        setTranslationStatus("loading");
        setTranslationError(null);

        agentPostTranslate({
          spotify_uri: track.spotify_uri,
          lines: inputLines,
          target_lang: translateTargetLang,
          force_refresh: forceRefresh,
        }).then((res) => {
          if (!mountedRef.current || translateSeqRef.current !== seq) return;
          if (!res.ok || !res.data) {
            setTranslations([]);
            setTranslationStatus("error");
            setTranslationError((res && res.error) || "Translation request failed.");
            return;
          }
          const payload = res.data;
          if (payload.status === "ok" && Array.isArray(payload.translations)) {
            setTranslations(payload.translations);
            setTranslationStatus("ok");
            setTranslationError(null);
            setTranslationModelUsed(payload.model_used || null);
          } else if (payload.status === "same_language") {
            setTranslations([]);
            setTranslationStatus("same_language");
            setTranslationError(null);
            setTranslationModelUsed(null);
          } else if (payload.status === "no_api_key") {
            setTranslations([]);
            setTranslationStatus("no_api_key");
            setTranslationError(null);
            setTranslationModelUsed(null);
          } else if (payload.status === "rate_limited") {
            setTranslations([]);
            setTranslationStatus("rate_limited");
            setTranslationError(payload.error || "Translation rate-limited — try again shortly.");
            setTranslationModelUsed(null);
          } else {
            setTranslations([]);
            setTranslationStatus("error");
            setTranslationError(payload.error || "Translation failed.");
            setTranslationModelUsed(null);
          }
        });
      }, [
        translateEnabled,
        translateTargetLang,
        agentStatus,
        track,
        viewKind,
        lines,
        staticText,
        translateNonce,
      ]);

      // Ensure Spotify's `.main-topBar-container` never traps clicks on `.lyricsync-header`,
      // and detect legacy Spotify layouts where visible topbar buttons actually occupy the top 64px.
      useEffect(() => {
        if (typeof document === "undefined") return undefined;
        const mainView = document.querySelector(".Root__main-view");
        if (mainView) {
          mainView.classList.add("lyricsync-active-view");
          const topBar = mainView.querySelector(".main-topBar-container");
          if (topBar) {
            const buttons = topBar.querySelectorAll("button, a");
            let hasVisibleControl = false;
            for (let i = 0; i < buttons.length; i += 1) {
              const rect = buttons[i].getBoundingClientRect();
              if (rect.width > 4 && rect.height > 4) {
                hasVisibleControl = true;
                break;
              }
            }
            setTopbarNeedsOffset(hasVisibleControl);
          }
        }
        return () => {
          if (mainView) {
            mainView.classList.remove("lyricsync-active-view");
          }
        };
      }, []);

      // Receive bidirectional settings updates (e.g. style edits made in the right-sidebar mini window)
      useEffect(() => {
        if (typeof window === "undefined" || typeof window.addEventListener !== "function") {
          return undefined;
        }
        const onExternalSettings = (ev) => {
          const data = ev && ev.detail;
          if (!data || typeof data !== "object" || data._source === "main") return;
          applySettingsSnapshot(data, false);
        };
        window.addEventListener(SETTINGS_SYNC_EVENT, onExternalSettings);
        return () => {
          window.removeEventListener(SETTINGS_SYNC_EVENT, onExternalSettings);
        };
      }, [applySettingsSnapshot]);

      // ----------------------------------------------------------------------
      // Mount / Unmount & Spotify Player Event Subscriptions
      // ----------------------------------------------------------------------

      useEffect(() => {
        mountedRef.current = true;
        runTrackPipeline(true);

        const onSongChange = () => {
          if (!mountedRef.current) return;
          runTrackPipeline(false);
        };

        const onPlayPause = () => {
          if (!mountedRef.current) return;
          updateKaraokeFrame();
          const pending = pendingAutoSyncRef.current;
          if (!pending || runIdRef.current !== pending.runId) return;
          if (!isPlayerPlaying()) {
            // Pause the 2.5s playback debounce while paused so it only fires after active playback
            if (debounceTimerRef.current !== null) {
              clearTimeout(debounceTimerRef.current);
              debounceTimerRef.current = null;
            }
          } else if (debounceTimerRef.current === null && autoSyncEnabledRef.current) {
            scheduleAutoSyncDebounce(pending.runId, pending.track, pending.unsyncedText);
          }
        };

        if (typeof Spicetify !== "undefined" && Spicetify.Player && typeof Spicetify.Player.addEventListener === "function") {
          Spicetify.Player.addEventListener("songchange", onSongChange);
          Spicetify.Player.addEventListener("onplaypause", onPlayPause);
        }

        return () => {
          mountedRef.current = false;
          runIdRef.current += 1;
          cancelActiveJobOnAgent(false);
          clearUpdatePollTimer();
          clearUpdateRecheckTimer();
          if (scrollResumeTimerRef.current !== null) {
            clearTimeout(scrollResumeTimerRef.current);
            scrollResumeTimerRef.current = null;
          }
          if (styleSaveTimerRef.current !== null) {
            clearTimeout(styleSaveTimerRef.current);
            styleSaveTimerRef.current = null;
          }
          if (rafIdRef.current) {
            cancelAnimationFrame(rafIdRef.current);
            rafIdRef.current = 0;
          }
          if (typeof Spicetify !== "undefined" && Spicetify.Player && typeof Spicetify.Player.removeEventListener === "function") {
            Spicetify.Player.removeEventListener("songchange", onSongChange);
            Spicetify.Player.removeEventListener("onplaypause", onPlayPause);
          }
        };
      }, [
        runTrackPipeline,
        updateKaraokeFrame,
        scheduleAutoSyncDebounce,
        cancelActiveJobOnAgent,
        clearUpdatePollTimer,
        clearUpdateRecheckTimer,
      ]);

      // ----------------------------------------------------------------------
      // User Action Handlers
      // ----------------------------------------------------------------------

      const handleToggleAutoSync = useCallback(async () => {
        if (settingsBusy) return;
        const nextValue = !autoSyncEnabledRef.current;
        setSettingsBusy(true);
        setAutoSyncEnabled(nextValue);
        autoSyncEnabledRef.current = nextValue;

        const res = await agentPostSettings({ auto_sync_enabled: nextValue });
        if (!mountedRef.current) return;
        setSettingsBusy(false);

        if (!res.ok) {
          // Roll back UI toggle if agent refused/unreachable
          setAutoSyncEnabled(!nextValue);
          autoSyncEnabledRef.current = !nextValue;
          if (res.errorType === "unreachable" || res.errorType === "missing_token" || res.errorType === "unauthorized") {
            setAgentStatus(res.errorType);
          }
          return;
        }

        const confirmed =
          res.data && typeof res.data.auto_sync_enabled === "boolean"
            ? res.data.auto_sync_enabled
            : nextValue;
        applySettingsSnapshot(res.data, true);
        setAutoSyncEnabled(confirmed);
        autoSyncEnabledRef.current = confirmed;

        if (!confirmed) {
          clearDebounceTimer();
        } else {
          // If turning Auto-Sync ON while viewing an unsynced, eligible track, schedule debounce cleanly
          const curTrack = currentTrackRef.current;
          if (
            curTrack &&
            !curTrack.isNonTrack &&
            !curTrack.is_local &&
            viewKind !== "synced" &&
            viewKind !== "instrumental" &&
            !activeJobRef.current &&
            !skipReason &&
            !longTrackPaused &&
            !confirmation &&
            !needsLyricsInput
          ) {
            scheduleAutoSyncDebounce(runIdRef.current, curTrack, spotifyUnsyncedRef.current);
          }
        }
      }, [
        settingsBusy,
        clearDebounceTimer,
        viewKind,
        skipReason,
        longTrackPaused,
        confirmation,
        needsLyricsInput,
        scheduleAutoSyncDebounce,
        applySettingsSnapshot,
      ]);

      const handleToggleTranslate = useCallback(async () => {
        if (translateSettingsBusy) return;
        const nextValue = !translateEnabledRef.current;
        setTranslateSettingsBusy(true);
        setTranslateEnabled(nextValue);
        translateEnabledRef.current = nextValue;
        setTranslateFeedback(null);

        if (nextValue && !hasGroqKey) {
          setShowStyleDrawer(false);
          setShowTranslateDrawer(true);
        }

        const res = await agentPostSettings({ translate_enabled: nextValue });
        if (!mountedRef.current) return;
        setTranslateSettingsBusy(false);

        if (!res.ok) {
          setTranslateEnabled(!nextValue);
          translateEnabledRef.current = !nextValue;
          setTranslateFeedback(res.error || "Failed to update translation setting.");
          return;
        }
        applySettingsSnapshot(res.data, true);
      }, [translateSettingsBusy, hasGroqKey, applySettingsSnapshot]);

      const updateStyleFields = useCallback(
        (partial, immediateSave) => {
          const merged = normalizeLyricsStyle(
            Object.assign({}, lyricsStyleRef.current, partial)
          );
          lyricsStyleRef.current = merged;
          setLyricsStyle(merged);
          applyGlobalStyleVars(merged);

          if (typeof window !== "undefined" && typeof CustomEvent === "function") {
            try {
              window.dispatchEvent(
                new CustomEvent(SETTINGS_SYNC_EVENT, {
                  detail: { style: merged, _source: "main" },
                })
              );
            } catch (_) {
              // ignore
            }
          }

          if (styleSaveTimerRef.current !== null) {
            clearTimeout(styleSaveTimerRef.current);
            styleSaveTimerRef.current = null;
          }

          const persist = () => {
            styleSaveTimerRef.current = null;
            agentPostSettings({ style: lyricsStyleRef.current }).then((res) => {
              if (!mountedRef.current || !res || !res.ok || !res.data) return;
              if (res.data.style) {
                const confirmed = normalizeLyricsStyle(res.data.style);
                lyricsStyleRef.current = confirmed;
                setLyricsStyle(confirmed);
                applyGlobalStyleVars(confirmed);
              }
            });
          };

          if (immediateSave) {
            persist();
          } else {
            styleSaveTimerRef.current = setTimeout(persist, 220);
          }
        },
        []
      );

      const handleResetStyle = useCallback(() => {
        updateStyleFields(DEFAULT_LYRICS_STYLE, true);
      }, [updateStyleFields]);

      const handleSelectTargetLang = useCallback(
        async (langCode) => {
          if (translateSettingsBusy || !langCode) return;
          setTranslateSettingsBusy(true);
          setTranslateTargetLang(langCode);
          setTranslateFeedback(null);
          lastTranslateReqKeyRef.current = "";

          const res = await agentPostSettings({ translate_target_lang: langCode });
          if (!mountedRef.current) return;
          setTranslateSettingsBusy(false);

          if (!res.ok) {
            setTranslateFeedback(res.error || "Failed to save target language.");
            return;
          }
          applySettingsSnapshot(res.data, true);
        },
        [translateSettingsBusy, applySettingsSnapshot]
      );

      const handleSelectGroqModel = useCallback(
        async (modelId) => {
          if (translateSettingsBusy || !modelId) return;
          setTranslateSettingsBusy(true);
          setGroqModel(modelId);
          setTranslateFeedback(null);

          const res = await agentPostSettings({ groq_model: modelId });
          if (!mountedRef.current) return;
          setTranslateSettingsBusy(false);

          if (!res.ok) {
            setTranslateFeedback(res.error || "Failed to save model preset.");
            return;
          }
          applySettingsSnapshot(res.data, true);
          setTranslateFeedback("Saved model preset.");
        },
        [translateSettingsBusy, applySettingsSnapshot]
      );

      const handleSaveGroqConfig = useCallback(async () => {
        if (translateSettingsBusy) return;
        const keyTrimmed = groqKeyInput.trim();
        const baseTrimmed = groqApiBaseInput.trim();
        const patch = {};
        if (keyTrimmed) {
          patch.groq_api_key = keyTrimmed;
          if (!translateEnabledRef.current) {
            patch.translate_enabled = true;
          }
        }
        if (baseTrimmed !== groqApiBase) {
          patch.groq_api_base = baseTrimmed;
        }
        if (Object.keys(patch).length === 0) {
          setTranslateFeedback("Enter an API key or update the API base URL first.");
          return;
        }

        setTranslateSettingsBusy(true);
        setTranslateFeedback(null);
        const res = await agentPostSettings(patch);
        if (!mountedRef.current) return;
        setTranslateSettingsBusy(false);

        if (!res.ok) {
          setTranslateFeedback(res.error || "Failed to save API settings.");
          return;
        }
        setGroqKeyInput("");
        applySettingsSnapshot(res.data, true);
        lastTranslateReqKeyRef.current = "";
        setTranslateNonce((n) => n + 1);
        setTranslateFeedback(keyTrimmed ? "API key saved locally in SQLite." : "API endpoint saved.");
      }, [translateSettingsBusy, groqKeyInput, groqApiBaseInput, groqApiBase, applySettingsSnapshot]);

      const handleClearGroqKey = useCallback(async () => {
        if (translateSettingsBusy) return;
        setTranslateSettingsBusy(true);
        setTranslateFeedback(null);
        const res = await agentPostSettings({ groq_api_key: "" });
        if (!mountedRef.current) return;
        setTranslateSettingsBusy(false);

        if (!res.ok) {
          setTranslateFeedback(res.error || "Failed to clear API key.");
          return;
        }
        setGroqKeyInput("");
        applySettingsSnapshot(res.data, true);
        setTranslateFeedback("API key removed.");
      }, [translateSettingsBusy, applySettingsSnapshot]);

      const handleForceRefreshTranslation = useCallback(() => {
        forceRefreshTranslateRef.current = true;
        lastTranslateReqKeyRef.current = "";
        setTranslateNonce((n) => n + 1);
      }, []);

      const handleCancelClick = useCallback(() => {
        cancelActiveJobOnAgent(true);
        setJobState(null);
        setSkipReason("user_cancelled");
      }, [cancelActiveJobOnAgent]);

      const handleManualSync = useCallback(() => {
        const curTrack = currentTrackRef.current;
        if (!curTrack || curTrack.isNonTrack) return;
        startSyncJob(runIdRef.current, curTrack, {
          trigger: "manual",
          forcePass2: false,
        });
      }, [startSyncJob]);

      const handleOverrideInstrumentalSync = useCallback(() => {
        const curTrack = currentTrackRef.current;
        if (!curTrack || curTrack.isNonTrack) return;
        setSkipReason(null);
        setViewKind("empty");
        startSyncJob(runIdRef.current, curTrack, {
          trigger: "manual",
          forcePass2: false,
          ignoreInstrumental: true,
        });
      }, [startSyncJob]);

      const handleRefinePass2 = useCallback(() => {
        const curTrack = currentTrackRef.current;
        if (!curTrack || curTrack.isNonTrack) return;
        startSyncJob(runIdRef.current, curTrack, {
          trigger: "manual",
          forcePass2: true,
          userLyrics: docLyricsSource === "user_pasted" && docPlain ? docPlain : null,
          localAudioPath: curTrack.is_local ? lastLocalAudioPathRef.current || localAudioPath.trim() || null : null,
        });
      }, [startSyncJob, docLyricsSource, docPlain, localAudioPath]);

      const handleNudgeOffset = useCallback(async (deltaMs) => {
        const curTrack = currentTrackRef.current;
        if (!curTrack || curTrack.isNonTrack) return;
        const nextOffset = deltaMs === 0 ? 0 : offsetMsRef.current + deltaMs;
        offsetMsRef.current = nextOffset;
        setOffsetMs(nextOffset);
        updateKaraokeFrame();
        await agentPostOffset(curTrack.spotify_uri, nextOffset);
      }, [updateKaraokeFrame]);

      const handleConfirmLyrics = useCallback(async () => {
        const curTrack = currentTrackRef.current;
        if (!confirmation || !curTrack) return;
        const runId = runIdRef.current;
        const jobId = confirmation.jobId;
        setConfirmation(null);
        setErrorMessage(null);

        const res = await agentPostConfirm({
          job_id: jobId,
          confirmed: true,
        });
        if (!mountedRef.current || runIdRef.current !== runId) return;

        if (!res.ok) {
          setErrorMessage(res.error || "Could not confirm lyrics.");
          return;
        }

        const st = (res.data && res.data.status) || { state: "fetching_audio" };
        activeJobRef.current = {
          jobId,
          trackUri: curTrack.spotify_uri,
          trigger: "manual",
          isPass2: false,
        };
        setJobState({
          jobId,
          status: st,
          progressPct: Number(res.data && res.data.progress_pct) || 30,
          trigger: "manual",
          isPass2: false,
        });
        pollJobStatus(runId, jobId, curTrack, "manual", false);
      }, [confirmation, pollJobStatus]);

      const handleRejectConfirmation = useCallback(async () => {
        if (!confirmation) return;
        const jobId = confirmation.jobId;
        setConfirmation(null);
        setNeedsLyricsInput(true);
        // Notify agent so job cleanly transitions to NeedsLyricsInput under same job_id
        await agentPostConfirm({
          job_id: jobId,
          confirmed: false,
        });
      }, [confirmation]);

      const handleSubmitPastedLyrics = useCallback(async () => {
        const curTrack = currentTrackRef.current;
        const text = pastedLyrics.trim();
        if (!curTrack || curTrack.isNonTrack || !text) return;

        const runId = runIdRef.current;
        const existingJobId =
          (activeJobRef.current && activeJobRef.current.jobId) || lastJobIdRef.current;

        setNeedsLyricsInput(false);
        setErrorMessage(null);
        setStaticText(text);
        if (viewKind !== "synced") {
          setViewKind("static");
        }

        // Try resuming existing NeedsLyricsInput job via POST /confirm first; fall back to POST /sync
        if (existingJobId) {
          const confirmRes = await agentPostConfirm({
            job_id: existingJobId,
            confirmed: true,
            user_lyrics: text,
            local_audio_path: curTrack.is_local ? localAudioPath.trim() || null : null,
          });
          if (!mountedRef.current || runIdRef.current !== runId) return;

          if (confirmRes.ok) {
            const st = (confirmRes.data && confirmRes.data.status) || { state: "fetching_audio" };
            activeJobRef.current = {
              jobId: existingJobId,
              trackUri: curTrack.spotify_uri,
              trigger: "manual",
              isPass2: false,
            };
            setJobState({
              jobId: existingJobId,
              status: st,
              progressPct: Number(confirmRes.data && confirmRes.data.progress_pct) || 30,
              trigger: "manual",
              isPass2: false,
            });
            pollJobStatus(runId, existingJobId, curTrack, "manual", false);
            return;
          }
        }

        startSyncJob(runId, curTrack, {
          trigger: "manual",
          userLyrics: text,
          forcePass2: false,
          ignoreInstrumental: true,
          localAudioPath: curTrack.is_local ? localAudioPath.trim() || null : null,
        });
      }, [pastedLyrics, viewKind, localAudioPath, pollJobStatus, startSyncJob]);

      const handleLocalFileChange = useCallback((event) => {
        const file = event.target && event.target.files && event.target.files[0];
        if (!file) return;
        setLocalFileName(file.name || "");
        // Electron/CEF may expose `file.path`; if not, user can type/paste the absolute path inline
        if (typeof file.path === "string" && file.path.trim()) {
          setLocalAudioPath(file.path.trim());
        }
      }, []);

      const handleSyncLocalFile = useCallback(() => {
        const curTrack = currentTrackRef.current;
        const trimmedPath = localAudioPath.trim();
        if (!curTrack || !trimmedPath) return;
        startSyncJob(runIdRef.current, curTrack, {
          trigger: "manual",
          localAudioPath: trimmedPath,
          userLyrics: pastedLyrics.trim() || null,
          forcePass2: false,
        });
      }, [localAudioPath, pastedLyrics, startSyncJob]);

      const handlePublishToLrclib = useCallback(async () => {
        const curTrack = currentTrackRef.current;
        if (!curTrack || curTrack.is_local || isLocalUri(curTrack.spotify_uri)) return;
        if (publishBusy) return;

        setPublishBusy(true);
        setPublishError(null);
        setPublishStatus({ kind: "publishing", reasons: [] });
        const res = await agentPostPublish(curTrack.spotify_uri, lastJobIdRef.current);
        if (!mountedRef.current) return;
        setPublishBusy(false);

        if (!res.ok) {
          setPublishStatus({ kind: "failed", reasons: [] });
          setPublishError(res.error || "Publishing to LRCLIB failed.");
          return;
        }
        setPublishStatus({ kind: "published", reasons: [] });
        setPublishedToLrclib(true);
        setAutoPublishHeld(false);
        setShowPublishReview(false);
      }, [publishBusy]);

      const handleSeekLine = useCallback((line) => {
        if (!line || typeof Spicetify === "undefined" || !Spicetify.Player || typeof Spicetify.Player.seek !== "function") {
          return;
        }
        const targetMs = Math.max(0, Math.round(line.start_ms - offsetMsRef.current));
        Spicetify.Player.seek(targetMs);
        userScrollingRef.current = false;
        setUserScrolling(false);
        setTimeout(updateKaraokeFrame, 30);
      }, [updateKaraokeFrame]);

      const handleStageScroll = useCallback(() => {
        if (Date.now() < programmaticScrollUntilRef.current) {
          return;
        }
        if (viewKind !== "synced") return;
        userScrollingRef.current = true;
        setUserScrolling(true);
        if (scrollResumeTimerRef.current !== null) {
          clearTimeout(scrollResumeTimerRef.current);
        }
        scrollResumeTimerRef.current = setTimeout(() => {
          userScrollingRef.current = false;
          setUserScrolling(false);
        }, USER_SCROLL_HOLD_MS);
      }, [viewKind]);

      const handleResumeAutoScroll = useCallback(() => {
        if (scrollResumeTimerRef.current !== null) {
          clearTimeout(scrollResumeTimerRef.current);
          scrollResumeTimerRef.current = null;
        }
        userScrollingRef.current = false;
        setUserScrolling(false);
        const idx = activeLineIdxRef.current;
        const node = idx >= 0 ? lineNodeRefs.current[idx] : null;
        if (node && typeof node.scrollIntoView === "function") {
          programmaticScrollUntilRef.current = Date.now() + 550;
          node.scrollIntoView({ behavior: "smooth", block: "center" });
        }
      }, []);

      const handleRetryAgent = useCallback(async () => {
        agentSession.activePort = null;
        setAgentStatus("checking");
        await runTrackPipeline(true);
      }, [runTrackPipeline]);

      const handleInstallUpdate = useCallback(async () => {
        if (isActiveUpdateState(updateStatusRef.current && updateStatusRef.current.state)) {
          return;
        }
        clearUpdatePollTimer();
        setUpdateDismissed(false);
        const checkingStatus = { state: "checking" };
        updateStatusRef.current = checkingStatus;
        setUpdateStatus(checkingStatus);

        const res = await agentPostUpdateInstall();
        if (!mountedRef.current) return;

        if (!res.ok) {
          const errStatus = {
            state: "error",
            message: res.error || "Failed to start LyricSync update.",
          };
          updateStatusRef.current = errStatus;
          setUpdateStatus(errStatus);
          return;
        }

        const data = res.data || {};
        applyUpdateSnapshot(
          data.update_available !== undefined ? data.update_available : undefined,
          data.update_status || checkingStatus
        );

        updatePollTimerRef.current = setTimeout(() => {
          pollUpdateProgress();
        }, 300);
      }, [clearUpdatePollTimer, applyUpdateSnapshot, pollUpdateProgress]);

      const handleDismissUpdate = useCallback((event) => {
        if (event && typeof event.stopPropagation === "function") {
          event.stopPropagation();
        }
        const avail = updateAvailableRef.current;
        if (avail && avail.version) {
          updateUiSession.dismissedVersion = avail.version;
        }
        setUpdateDismissed(true);
      }, []);

      // ----------------------------------------------------------------------
      // Derived Render Flags
      // ----------------------------------------------------------------------

      const isLocalSyncedSource =
        (sourceKind === "local_cache" && !attribution) ||
        sourceKind === "local_synced" ||
        sourceKind === "local_pass2";

      const isTrackPlayable = Boolean(track && !track.isNonTrack);
      const isLocalTrack = Boolean(
        isTrackPlayable && (track.is_local || isLocalUri(track.spotify_uri))
      );

      const showManualSyncBtn = Boolean(
        isTrackPlayable &&
          !isLocalTrack &&
          agentStatus === "ready" &&
          viewKind !== "synced" &&
          viewKind !== "loading" &&
          viewKind !== "instrumental" &&
          !jobState &&
          !confirmation &&
          !needsLyricsInput &&
          !longTrackPaused &&
          (!autoSyncEnabled || Boolean(skipReason) || Boolean(errorMessage))
      );

      const showLocalToolbar = Boolean(
        isTrackPlayable &&
          viewKind === "synced" &&
          agentStatus === "ready"
      );

      const showPublishBadge = Boolean(
        isLocalSyncedSource &&
          !isLocalTrack &&
          !publishedToLrclib &&
          (autoPublishHeld ||
            publishStatus.kind === "held_for_review" ||
            publishStatus.kind === "failed")
      );

      let sourceBadgeLabel = "";
      let sourceBadgeAccent = false;
      let sourceBadgeWarn = false;
      if (viewKind === "synced" && lines.length > 0) {
        const baseLabel =
          formatProviderDisplayLabel(sourceKind, attribution, sourceLabel) ||
          (isLocalSyncedSource ? "Local AI" : "Synced");
        const tierLabel = syncMode === "word_synced" ? "Word Synced" : "Line Synced";

        if (isLocalSyncedSource || baseLabel === "Local AI") {
          if (publishStatus.kind === "published" || publishedToLrclib) {
            sourceBadgeLabel = "Local AI \u00B7 Published to LRCLIB";
            sourceBadgeAccent = true;
          } else if (publishStatus.kind === "publishing") {
            sourceBadgeLabel = "Local AI \u00B7 Publishing to LRCLIB\u2026";
            sourceBadgeAccent = true;
          } else if (publishStatus.kind === "failed") {
            sourceBadgeLabel = "Local AI \u00B7 Publish failed";
            sourceBadgeWarn = true;
          } else if (publishStatus.kind === "held_for_review" || isLocalTrack) {
            sourceBadgeLabel = "Local AI \u00B7 Local only";
          } else {
            sourceBadgeLabel = "Local AI \u00B7 " + tierLabel;
            sourceBadgeAccent = syncMode === "word_synced";
          }
        } else {
          sourceBadgeLabel = baseLabel + " \u00B7 " + tierLabel;
          sourceBadgeAccent = syncMode === "word_synced";
        }
      } else if (viewKind === "static" && staticText) {
        const baseLabel = formatProviderDisplayLabel(sourceKind, attribution, sourceLabel);
        sourceBadgeLabel = baseLabel ? baseLabel + " \u00B7 Static" : "Plain Lyrics";
      }

      // ----------------------------------------------------------------------
      // Sub-Renderers
      // ----------------------------------------------------------------------

      function renderUpdatePill() {
        const state = (updateStatus && updateStatus.state) || "idle";
        const busy = isActiveUpdateState(state);
        const isError = state === "error";
        if (!busy && (!updateAvailable || updateDismissed)) {
          return null;
        }
        if (agentStatus !== "ready" && !busy) {
          return null;
        }

        const pillLabel = formatUpdatePillLabel(updateAvailable, updateStatus);
        const pillTitle = buildUpdateTooltip(updateAvailable, updateStatus);

        return h(
          "div",
          {
            className:
              "lyricsync-update-pill" +
              (busy ? " lyricsync-update-pill--busy" : "") +
              (isError ? " lyricsync-update-pill--error" : ""),
            role: busy ? "status" : undefined,
            "aria-live": busy ? "polite" : undefined,
          },
          h(
            "button",
            {
              type: "button",
              className: "lyricsync-update-btn",
              disabled: busy,
              onClick: handleInstallUpdate,
              title: pillTitle,
            },
            busy
              ? h("span", {
                  className: "lyricsync-spinner lyricsync-spinner--sm",
                  "aria-hidden": "true",
                })
              : null,
            pillLabel
          ),
          !busy
            ? h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-update-dismiss",
                  onClick: handleDismissUpdate,
                  "aria-label": "Dismiss update notice for this session",
                  title: "Dismiss for this session",
                },
                "\u00D7"
              )
            : null
        );
      }

      function renderHeader() {
        return h(
          "header",
          { className: "lyricsync-header" },
          h(
            "div",
            { className: "lyricsync-track-info" },
            isTrackPlayable && track.image_url
              ? h("img", {
                  className: "lyricsync-cover",
                  src: track.image_url,
                  alt: track.album_name || track.track_name || "Album art",
                })
              : h(
                  "div",
                  { className: "lyricsync-cover-placeholder" },
                  createMicIcon(h, 20)
                ),
            h(
              "div",
              { className: "lyricsync-meta" },
              h(
                "div",
                { className: "lyricsync-title-row" },
                h(
                  "h1",
                  { className: "lyricsync-title" },
                  isTrackPlayable
                    ? track.track_name || "Unknown Track"
                    : track && track.isNonTrack
                      ? track.track_name || "LyricSync"
                      : "LyricSync"
                ),
                sourceBadgeLabel
                  ? h(
                      "span",
                      {
                        className:
                          "lyricsync-source-pill" +
                          (sourceBadgeAccent ? " lyricsync-source-pill--accent" : "") +
                          (sourceBadgeWarn ? " lyricsync-source-pill--warn" : ""),
                      },
                      sourceBadgeLabel
                    )
                  : null
              ),
              h(
                "p",
                { className: "lyricsync-subtitle" },
                isTrackPlayable
                  ? [track.artist_name, track.album_name].filter(Boolean).join(" \u2022 ") ||
                      (isLocalTrack ? "Local Audio File" : "")
                  : "Unified Karaoke Lyrics"
              )
            )
          ),
          h(
            "div",
            { className: "lyricsync-controls" },
            renderUpdatePill(),
            showManualSyncBtn
              ? h(
                  "button",
                  {
                    type: "button",
                    className: "lyricsync-btn lyricsync-btn--primary",
                    onClick: handleManualSync,
                  },
                  "Sync Karaoke"
                )
              : null,
            agentStatus === "ready"
              ? h(
                  "div",
                  {
                    className:
                      "lyricsync-translate-group" +
                      (translateEnabled ? " lyricsync-translate-group--active" : ""),
                  },
                  h(
                    "button",
                    {
                      type: "button",
                      className: "lyricsync-translate-toggle",
                      disabled: translateSettingsBusy,
                      onClick: handleToggleTranslate,
                      "aria-pressed": translateEnabled ? "true" : "false",
                      title: "Toggle real-time bilingual lyrics translation",
                    },
                    h("span", {
                      className:
                        "lyricsync-toggle-dot" +
                        (translateEnabled ? " lyricsync-toggle-dot--on" : ""),
                    }),
                    "\uD83C\uDF10 " +
                      (translateEnabled ? translateTargetLang.toUpperCase() : "OFF")
                  ),
                  h(
                    "button",
                    {
                      type: "button",
                      className: "lyricsync-translate-caret",
                      disabled: translateSettingsBusy,
                      onClick: () => {
                        setTranslateFeedback(null);
                        setShowStyleDrawer(false);
                        setShowTranslateDrawer((prev) => !prev);
                      },
                      "aria-expanded": showTranslateDrawer ? "true" : "false",
                      title: "Translation language, model, and BYOK API key settings",
                    },
                    showTranslateDrawer ? "\u25B4" : "\u25BE"
                  )
                )
              : null,
            h(
              "button",
              {
                type: "button",
                className:
                  "lyricsync-btn" + (showStyleDrawer ? " lyricsync-btn--active" : ""),
                onClick: () => {
                  setShowTranslateDrawer(false);
                  setShowStyleDrawer((prev) => !prev);
                },
                "aria-expanded": showStyleDrawer ? "true" : "false",
                title: "Customize lyrics and translation font, size, color, and alignment across all views",
              },
              "Aa Style"
            ),
            agentStatus === "ready"
              ? h(
                  "button",
                  {
                    type: "button",
                    className: "lyricsync-btn",
                    disabled: settingsBusy,
                    onClick: handleToggleAutoSync,
                    "aria-pressed": autoSyncEnabled ? "true" : "false",
                    title: "Toggle automatic lyrics synchronization when this lyrics view is open",
                  },
                  h("span", {
                    className:
                      "lyricsync-toggle-dot" +
                      (autoSyncEnabled ? " lyricsync-toggle-dot--on" : ""),
                  }),
                  "Auto-Sync: " + (autoSyncEnabled ? "ON" : "OFF")
                )
              : null
          )
        );
      }

      function renderTranslateDrawer() {
        if (!showTranslateDrawer || agentStatus !== "ready") return null;

        const hasCustomModel =
          groqModel && !GROQ_MODEL_PRESETS.some((p) => p.id === groqModel);

        let statusText = "";
        let statusClass = "lyricsync-translate-status";
        if (translateFeedback) {
          statusText = translateFeedback;
          statusClass += " lyricsync-translate-status--ok";
        } else if (translationStatus === "loading") {
          statusText = "Translating lyrics\u2026";
        } else if (translationStatus === "same_language") {
          statusText =
            "Lyrics are already in " +
            translateTargetLang.toUpperCase() +
            " (skipped API call).";
        } else if (translationStatus === "no_api_key") {
          statusText = "Paste a Groq or OpenAI-compatible API key below to enable translation.";
          statusClass += " lyricsync-translate-status--warn";
        } else if (translationStatus === "rate_limited") {
          statusText = translationError || "Rate-limited — try again shortly.";
          statusClass += " lyricsync-translate-status--warn";
        } else if (translationStatus === "error" && translationError) {
          statusText = translationError;
          statusClass += " lyricsync-translate-status--warn";
        } else if (translationStatus === "ok" && translationModelUsed) {
          statusText = "Translated via " + translationModelUsed;
          statusClass += " lyricsync-translate-status--ok";
        }

        return h(
          "section",
          {
            className: "lyricsync-translate-drawer",
            "aria-label": "Translation settings",
          },
          h(
            "div",
            { className: "lyricsync-translate-row" },
            h("span", { className: "lyricsync-translate-label" }, "Language"),
            h(
              "div",
              { className: "lyricsync-lang-chips" },
              TRANSLATE_LANGUAGES.map((lang) =>
                h(
                  "button",
                  {
                    key: lang.code,
                    type: "button",
                    className:
                      "lyricsync-lang-chip" +
                      (translateTargetLang === lang.code ? " lyricsync-lang-chip--active" : ""),
                    disabled: translateSettingsBusy,
                    title: lang.name,
                    onClick: () => handleSelectTargetLang(lang.code),
                  },
                  lang.label
                )
              )
            ),
            h(
              "div",
              { className: "lyricsync-toolbar-group" },
              h(
                "select",
                {
                  className: "lyricsync-select",
                  value: groqModel,
                  disabled: translateSettingsBusy,
                  "aria-label": "Translation model",
                  onChange: (e) => handleSelectGroqModel(e.target.value),
                },
                GROQ_MODEL_PRESETS.map((preset) =>
                  h("option", { key: preset.id, value: preset.id }, preset.label)
                ),
                hasCustomModel
                  ? h("option", { key: groqModel, value: groqModel }, groqModel)
                  : null
              ),
              translateEnabled && (viewKind === "synced" || viewKind === "static")
                ? h(
                    "button",
                    {
                      type: "button",
                      className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--ghost",
                      disabled: translationStatus === "loading",
                      onClick: handleForceRefreshTranslation,
                      title: "Re-translate current song fresh from API",
                    },
                    "Refresh"
                  )
                : null,
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--ghost",
                  onClick: () => setShowTranslateDrawer(false),
                },
                "Close"
              )
            )
          ),
          h(
            "div",
            { className: "lyricsync-translate-row" },
            h("span", { className: "lyricsync-translate-label" }, "BYOK Key"),
            h(
              "div",
              { className: "lyricsync-input-row", style: { flex: "1 1 320px" } },
              h("input", {
                type: "password",
                className: "lyricsync-text-input",
                value: groqKeyInput,
                autoComplete: "off",
                placeholder: hasGroqKey
                  ? "Key saved (" + (groqKeyPreview || "configured") + ") \u2014 paste new key to replace"
                  : "Paste Groq / OpenAI-compatible API key (stored locally in SQLite)",
                "aria-label": "Groq API key",
                onChange: (e) => setGroqKeyInput(e.target.value),
                onKeyDown: (e) => {
                  if (e.key === "Enter") {
                    e.preventDefault();
                    handleSaveGroqConfig();
                  }
                },
              }),
              h("input", {
                type: "text",
                className: "lyricsync-text-input",
                style: { maxWidth: "280px" },
                value: groqApiBaseInput,
                placeholder: DEFAULT_GROQ_API_BASE,
                "aria-label": "OpenAI-compatible API base URL",
                onChange: (e) => setGroqApiBaseInput(e.target.value),
                onKeyDown: (e) => {
                  if (e.key === "Enter") {
                    e.preventDefault();
                    handleSaveGroqConfig();
                  }
                },
              }),
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--primary",
                  disabled: translateSettingsBusy,
                  onClick: handleSaveGroqConfig,
                },
                "Save"
              ),
              hasGroqKey
                ? h(
                    "button",
                    {
                      type: "button",
                      className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--ghost",
                      disabled: translateSettingsBusy,
                      onClick: handleClearGroqKey,
                    },
                    "Clear Key"
                  )
                : null
            )
          ),
          statusText
            ? h("div", { className: statusClass }, statusText)
            : null
        );
      }

      function renderStyleDrawer() {
        if (!showStyleDrawer) return null;
        const s = lyricsStyle;
        const weightsLyrics = [
          { value: 400, label: "Regular (400)" },
          { value: 500, label: "Medium (500)" },
          { value: 600, label: "SemiBold (600)" },
          { value: 700, label: "Bold (700)" },
          { value: 800, label: "ExtraBold (800)" },
        ];
        const weightsTr = [
          { value: 400, label: "Regular (400)" },
          { value: 500, label: "Medium (500)" },
          { value: 600, label: "SemiBold (600)" },
          { value: 700, label: "Bold (700)" },
        ];

        return h(
          "section",
          {
            className: "lyricsync-style-drawer",
            "aria-label": "Lyrics and translation style settings",
          },
          h(
            "div",
            { className: "lyricsync-style-drawer-head" },
            h("h2", { className: "lyricsync-style-drawer-title" }, "Text & Translation Style (All Views)"),
            h(
              "div",
              { className: "lyricsync-toolbar-group" },
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--ghost",
                  onClick: handleResetStyle,
                },
                "Reset Defaults"
              ),
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--ghost",
                  onClick: () => setShowStyleDrawer(false),
                },
                "Close"
              )
            )
          ),
          h(
            "div",
            { className: "lyricsync-style-preview" },
            h("span", { className: "lyricsync-style-preview-orig" }, "Sample lyrics line \u2014 live preview"),
            h("span", { className: "lyricsync-style-preview-tr" }, "Sample translation line \u2014 \u043F\u0440\u0438\u043C\u0435\u0440 \u043F\u0435\u0440\u0435\u0432\u043E\u0434\u0430")
          ),
          h(
            "div",
            { className: "lyricsync-style-grid" },
            // Section 1: Lyrics Text
            h(
              "div",
              { className: "lyricsync-style-section" },
              h("h3", { className: "lyricsync-style-section-title" }, "Lyrics Text"),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Font"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h(
                    "select",
                    {
                      className: "lyricsync-select",
                      style: { width: "100%" },
                      value: s.lyrics_font_family,
                      "aria-label": "Lyrics font family",
                      onChange: (e) => updateStyleFields({ lyrics_font_family: e.target.value }, true),
                    },
                    FONT_PRESETS.map((f) => h("option", { key: f.id, value: f.id }, f.label))
                  )
                )
              ),
              s.lyrics_font_family === "custom"
                ? h(
                    "div",
                    { className: "lyricsync-style-field" },
                    h("span", { className: "lyricsync-style-field-label" }, "Custom Font"),
                    h(
                      "div",
                      { className: "lyricsync-style-field-control" },
                      h("input", {
                        type: "text",
                        className: "lyricsync-text-input",
                        value: s.lyrics_custom_font,
                        placeholder: "e.g. Rubik, Comfortaa, Arial",
                        "aria-label": "Custom lyrics font name",
                        onChange: (e) => updateStyleFields({ lyrics_custom_font: e.target.value }, false),
                      })
                    )
                  )
                : null,
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Main Size"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h("input", {
                    type: "range",
                    className: "lyricsync-range",
                    min: 70,
                    max: 180,
                    step: 5,
                    value: s.lyrics_font_size,
                    "aria-label": "Main lyrics font size",
                    onChange: (e) => updateStyleFields({ lyrics_font_size: Number(e.target.value) }, false),
                  }),
                  h("span", { className: "lyricsync-style-val" }, s.lyrics_font_size + "%")
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Mini Window Size"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h("input", {
                    type: "range",
                    className: "lyricsync-range",
                    min: 70,
                    max: 160,
                    step: 5,
                    value: s.sidebar_font_size,
                    "aria-label": "Mini window lyrics font size",
                    onChange: (e) => updateStyleFields({ sidebar_font_size: Number(e.target.value) }, false),
                  }),
                  h("span", { className: "lyricsync-style-val" }, s.sidebar_font_size + "%")
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Weight"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h(
                    "select",
                    {
                      className: "lyricsync-select",
                      style: { width: "100%" },
                      value: String(s.lyrics_font_weight),
                      "aria-label": "Lyrics font weight",
                      onChange: (e) => updateStyleFields({ lyrics_font_weight: Number(e.target.value) }, true),
                    },
                    weightsLyrics.map((w) => h("option", { key: w.value, value: String(w.value) }, w.label))
                  )
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Alignment"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h(
                    "div",
                    { className: "lyricsync-seg-group", role: "group", "aria-label": "Lyrics alignment" },
                    ["left", "center", "right"].map((al) =>
                      h(
                        "button",
                        {
                          key: al,
                          type: "button",
                          className:
                            "lyricsync-seg-btn" + (s.lyrics_align === al ? " lyricsync-seg-btn--active" : ""),
                          onClick: () => updateStyleFields({ lyrics_align: al }, true),
                        },
                        al[0].toUpperCase() + al.slice(1)
                      )
                    )
                  )
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Line Height"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h("input", {
                    type: "range",
                    className: "lyricsync-range",
                    min: 115,
                    max: 200,
                    step: 5,
                    value: s.lyrics_line_height,
                    "aria-label": "Lyrics line height",
                    onChange: (e) => updateStyleFields({ lyrics_line_height: Number(e.target.value) }, false),
                  }),
                  h("span", { className: "lyricsync-style-val" }, (s.lyrics_line_height / 100).toFixed(2))
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Letter Spacing"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h("input", {
                    type: "range",
                    className: "lyricsync-range",
                    min: -40,
                    max: 120,
                    step: 5,
                    value: s.lyrics_letter_spacing,
                    "aria-label": "Lyrics letter spacing",
                    onChange: (e) => updateStyleFields({ lyrics_letter_spacing: Number(e.target.value) }, false),
                  }),
                  h("span", { className: "lyricsync-style-val" }, (s.lyrics_letter_spacing / 1000).toFixed(3))
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Active Color"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h("input", {
                    type: "color",
                    className: "lyricsync-color-input",
                    value: s.lyrics_active_color || "#ffffff",
                    "aria-label": "Active lyrics color",
                    onChange: (e) => updateStyleFields({ lyrics_active_color: e.target.value }, false),
                  }),
                  h(
                    "button",
                    {
                      type: "button",
                      className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--ghost",
                      disabled: !s.lyrics_active_color,
                      onClick: () => updateStyleFields({ lyrics_active_color: "" }, true),
                    },
                    s.lyrics_active_color ? "Use Theme" : "Theme"
                  )
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Inactive Opacity"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h("input", {
                    type: "range",
                    className: "lyricsync-range",
                    min: 15,
                    max: 85,
                    step: 5,
                    value: s.lyrics_inactive_opacity,
                    "aria-label": "Inactive lyrics opacity",
                    onChange: (e) => updateStyleFields({ lyrics_inactive_opacity: Number(e.target.value) }, false),
                  }),
                  h("span", { className: "lyricsync-style-val" }, s.lyrics_inactive_opacity + "%")
                )
              )
            ),
            // Section 2: Translation Style
            h(
              "div",
              { className: "lyricsync-style-section" },
              h("h3", { className: "lyricsync-style-section-title" }, "Translation Style"),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Font"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h(
                    "select",
                    {
                      className: "lyricsync-select",
                      style: { width: "100%" },
                      value: s.translation_font_family,
                      "aria-label": "Translation font family",
                      onChange: (e) => updateStyleFields({ translation_font_family: e.target.value }, true),
                    },
                    h("option", { key: "same", value: "same" }, "Same as Lyrics"),
                    FONT_PRESETS.map((f) => h("option", { key: f.id, value: f.id }, f.label))
                  )
                )
              ),
              s.translation_font_family === "custom"
                ? h(
                    "div",
                    { className: "lyricsync-style-field" },
                    h("span", { className: "lyricsync-style-field-label" }, "Custom Font"),
                    h(
                      "div",
                      { className: "lyricsync-style-field-control" },
                      h("input", {
                        type: "text",
                        className: "lyricsync-text-input",
                        value: s.translation_custom_font,
                        placeholder: "e.g. Segoe UI, Georgia",
                        "aria-label": "Custom translation font name",
                        onChange: (e) => updateStyleFields({ translation_custom_font: e.target.value }, false),
                      })
                    )
                  )
                : null,
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Relative Size"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h("input", {
                    type: "range",
                    className: "lyricsync-range",
                    min: 50,
                    max: 120,
                    step: 2,
                    value: s.translation_font_size,
                    "aria-label": "Translation font size relative to lyrics",
                    onChange: (e) => updateStyleFields({ translation_font_size: Number(e.target.value) }, false),
                  }),
                  h("span", { className: "lyricsync-style-val" }, s.translation_font_size + "%")
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Weight"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h(
                    "select",
                    {
                      className: "lyricsync-select",
                      style: { width: "100%" },
                      value: String(s.translation_font_weight),
                      "aria-label": "Translation font weight",
                      onChange: (e) => updateStyleFields({ translation_font_weight: Number(e.target.value) }, true),
                    },
                    weightsTr.map((w) => h("option", { key: w.value, value: String(w.value) }, w.label))
                  )
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Style"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h(
                    "div",
                    { className: "lyricsync-seg-group", role: "group", "aria-label": "Translation font style" },
                    h(
                      "button",
                      {
                        type: "button",
                        className:
                          "lyricsync-seg-btn" + (!s.translation_italic ? " lyricsync-seg-btn--active" : ""),
                        onClick: () => updateStyleFields({ translation_italic: false }, true),
                      },
                      "Normal"
                    ),
                    h(
                      "button",
                      {
                        type: "button",
                        className:
                          "lyricsync-seg-btn" + (s.translation_italic ? " lyricsync-seg-btn--active" : ""),
                        onClick: () => updateStyleFields({ translation_italic: true }, true),
                      },
                      "Italic"
                    )
                  )
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Color"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h("input", {
                    type: "color",
                    className: "lyricsync-color-input",
                    value: s.translation_color || "#b3b3b3",
                    "aria-label": "Translation color",
                    onChange: (e) => updateStyleFields({ translation_color: e.target.value }, false),
                  }),
                  h(
                    "button",
                    {
                      type: "button",
                      className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--ghost",
                      disabled: !s.translation_color,
                      onClick: () => updateStyleFields({ translation_color: "" }, true),
                    },
                    s.translation_color ? "Use Theme" : "Theme"
                  )
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Opacity"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h("input", {
                    type: "range",
                    className: "lyricsync-range",
                    min: 30,
                    max: 100,
                    step: 5,
                    value: s.translation_opacity,
                    "aria-label": "Translation opacity",
                    onChange: (e) => updateStyleFields({ translation_opacity: Number(e.target.value) }, false),
                  }),
                  h("span", { className: "lyricsync-style-val" }, s.translation_opacity + "%")
                )
              ),
              h(
                "div",
                { className: "lyricsync-style-field" },
                h("span", { className: "lyricsync-style-field-label" }, "Gap"),
                h(
                  "div",
                  { className: "lyricsync-style-field-control" },
                  h("input", {
                    type: "range",
                    className: "lyricsync-range",
                    min: 0,
                    max: 16,
                    step: 1,
                    value: s.translation_spacing,
                    "aria-label": "Translation top spacing",
                    onChange: (e) => updateStyleFields({ translation_spacing: Number(e.target.value) }, false),
                  }),
                  h("span", { className: "lyricsync-style-val" }, s.translation_spacing + " px")
                )
              )
            )
          )
        );
      }

      function renderToolbar() {
        if (!showLocalToolbar) return null;
        return h(
          "div",
          { className: "lyricsync-toolbar" },
          h(
            "div",
            { className: "lyricsync-toolbar-group" },
            h(
              "div",
              { className: "lyricsync-offset-group", role: "group", "aria-label": "Timing offset" },
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-offset-btn",
                  onClick: () => handleNudgeOffset(-OFFSET_STEP_MS),
                  title: "Shift lyrics 100 ms earlier",
                },
                "-100 ms"
              ),
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-offset-readout",
                  onClick: () => handleNudgeOffset(0),
                  title: "Saved timing offset (click to reset to 0 ms)",
                },
                formatOffsetMs(offsetMs)
              ),
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-offset-btn",
                  onClick: () => handleNudgeOffset(OFFSET_STEP_MS),
                  title: "Shift lyrics 100 ms later",
                },
                "+100 ms"
              )
            )
          ),
          h(
            "div",
            { className: "lyricsync-toolbar-group" },
            isLocalSyncedSource && sourceKind !== "local_pass2" && !jobState
              ? h(
                  "button",
                  {
                    type: "button",
                    className: "lyricsync-btn lyricsync-btn--sm",
                    onClick: handleRefinePass2,
                    title: "Run Pass 2 vocal separation (htdemucs) and re-align for denser mixes",
                  },
                  "Refine (Vocal Split)"
                )
              : null,
            showPublishBadge
              ? h(
                  "button",
                  {
                    type: "button",
                    className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--soft-badge",
                    onClick: () => {
                      setPublishError(null);
                      setShowPublishReview((prev) => !prev);
                    },
                  },
                  "Review & Publish to LRCLIB"
                )
              : null,
            isLocalSyncedSource && publishedToLrclib && !isLocalTrack
              ? h("span", { className: "lyricsync-published-tag" }, "Published to LRCLIB")
              : null
          )
        );
      }

      function renderPublishReviewStrip() {
        if (!showPublishReview || !showPublishBadge) return null;
        return h(
          "div",
          { className: "lyricsync-review-strip" },
          h(
            "div",
            { className: "lyricsync-review-info" },
            h(
              "span",
              { className: "lyricsync-review-title" },
              "Review timing before sharing with LRCLIB"
            ),
            h(
              "span",
              { className: "lyricsync-review-reasons" },
              publishError || formatHoldReasons(autoPublishReasons)
            )
          ),
          h(
            "div",
            { className: "lyricsync-banner-actions" },
            h(
              "button",
              {
                type: "button",
                className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--primary",
                disabled: publishBusy,
                onClick: handlePublishToLrclib,
              },
              publishBusy ? "Publishing..." : "Publish to LRCLIB"
            ),
            h(
              "button",
              {
                type: "button",
                className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--ghost",
                disabled: publishBusy,
                onClick: () => setShowPublishReview(false),
              },
              "Dismiss"
            )
          )
        );
      }

      function renderTopBanner() {
        // 1. Active sync / refinement banner
        if (jobState) {
          const pct = Math.max(4, Math.min(100, Number(jobState.progressPct) || 8));
          return h(
            "div",
            { className: "lyricsync-banner", role: "status", "aria-live": "polite" },
            h(
              "div",
              { className: "lyricsync-banner-main" },
              h("span", { className: "lyricsync-spinner", "aria-hidden": "true" }),
              h(
                "span",
                { className: "lyricsync-banner-text" },
                formatStatusBannerText(jobState.status, jobState.trigger, jobState.isPass2)
              )
            ),
            h(
              "div",
              { className: "lyricsync-banner-actions" },
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--ghost",
                  onClick: handleCancelClick,
                },
                "Cancel"
              )
            ),
            h(
              "div",
              { className: "lyricsync-progress-track" },
              h("div", {
                className: "lyricsync-progress-fill",
                style: { width: pct + "%" },
              })
            )
          );
        }

        // 2. Track > 12 minutes graceful inline pause
        if (longTrackPaused && isTrackPlayable && !isLocalTrack && viewKind !== "synced") {
          return h(
            "div",
            { className: "lyricsync-banner lyricsync-banner--warn" },
            h(
              "div",
              { className: "lyricsync-banner-main" },
              h(
                "span",
                { className: "lyricsync-banner-text" },
                "Auto-sync paused for long tracks to keep CPU usage low."
              )
            ),
            h(
              "div",
              { className: "lyricsync-banner-actions" },
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--primary",
                  onClick: handleManualSync,
                },
                "Track > 12 min \u2014 Sync anyway (Pass 1)"
              )
            )
          );
        }

        // 3. Error banner (non-intrusive, with retry & manual paste)
        if (errorMessage && isTrackPlayable) {
          return h(
            "div",
            { className: "lyricsync-banner lyricsync-banner--error", role: "alert" },
            h(
              "div",
              { className: "lyricsync-banner-main" },
              h("span", { className: "lyricsync-banner-text" }, errorMessage)
            ),
            h(
              "div",
              { className: "lyricsync-banner-actions" },
              !isLocalTrack
                ? h(
                    "button",
                    {
                      type: "button",
                      className: "lyricsync-btn lyricsync-btn--sm",
                      onClick: handleManualSync,
                    },
                    "Retry"
                  )
                : null,
              !needsLyricsInput
                ? h(
                    "button",
                    {
                      type: "button",
                      className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--ghost",
                      onClick: () => {
                        setErrorMessage(null);
                        setNeedsLyricsInput(true);
                      },
                    },
                    "Paste Lyrics"
                  )
                : null
            )
          );
        }

        // 4. Subtle skip reason banner (if user cancelled or negative-cached)
        if (skipReason && isTrackPlayable && viewKind !== "synced" && !confirmation && !needsLyricsInput) {
          return h(
            "div",
            { className: "lyricsync-banner" },
            h(
              "div",
              { className: "lyricsync-banner-main" },
              h("span", { className: "lyricsync-banner-sub" }, formatSkipReason(skipReason))
            ),
            h(
              "div",
              { className: "lyricsync-banner-actions" },
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn lyricsync-btn--sm lyricsync-btn--ghost",
                  onClick: () => setNeedsLyricsInput(true),
                },
                "Paste Lyrics"
              )
            )
          );
        }

        // 4b. Non-intrusive translation status hint when Translate is ON and needs attention (drawer closed)
        if (
          translateEnabled &&
          !showTranslateDrawer &&
          agentStatus === "ready" &&
          (viewKind === "synced" || viewKind === "static") &&
          (translationStatus === "no_api_key" || translationStatus === "rate_limited")
        ) {
          const tMsg =
            translationStatus === "no_api_key"
              ? "Translation is ON \u2014 add your Groq / OpenAI-compatible API key to translate lyrics."
              : translationError || "Translation rate-limited \u2014 try again shortly.";
          return h(
            "div",
            { className: "lyricsync-banner" },
            h(
              "div",
              { className: "lyricsync-banner-main" },
              h("span", { className: "lyricsync-banner-sub" }, tMsg)
            ),
            h(
              "div",
              { className: "lyricsync-banner-actions" },
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn lyricsync-btn--sm",
                  onClick: () => setShowTranslateDrawer(true),
                },
                translationStatus === "no_api_key" ? "Set API Key" : "Translate Settings"
              )
            )
          );
        }

        // 5. Agent offline / token notice (only if Spotify & LRCLIB did not already serve synced lyrics)
        if (
          isTrackPlayable &&
          viewKind !== "synced" &&
          viewKind !== "loading" &&
          agentStatus !== "ready" &&
          agentStatus !== "checking"
        ) {
          const msg =
            agentStatus === "missing_token"
              ? "Local auth token not configured yet — run lyricsync-setup to enable local karaoke sync."
              : agentStatus === "unauthorized"
                ? "Local agent rejected the auth token — re-run lyricsync-setup to resync credentials."
                : "Local LyricSync agent is not running on 127.0.0.1:47821\u201347825.";
          return h(
            "div",
            { className: "lyricsync-banner" },
            h(
              "div",
              { className: "lyricsync-banner-main" },
              h("span", { className: "lyricsync-banner-sub" }, msg)
            ),
            h(
              "div",
              { className: "lyricsync-banner-actions" },
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn lyricsync-btn--sm",
                  onClick: handleRetryAgent,
                },
                "Retry"
              )
            )
          );
        }

        return null;
      }

      function renderInlineFallbacks() {
        if (!isTrackPlayable) return null;

        // Inline NeedsConfirmation card
        if (confirmation) {
          const previewText =
            confirmation.previewLines.length > 0
              ? confirmation.previewLines.join("\n")
              : "(No preview lines returned)";
          return h(
            "section",
            { className: "lyricsync-inline-card", "aria-label": "Confirm lyrics match" },
            h(
              "div",
              { className: "lyricsync-inline-card-header" },
              h("h2", { className: "lyricsync-inline-card-title" }, "Confirm found lyrics"),
              confirmation.provider
                ? h(
                    "span",
                    { className: "lyricsync-source-pill" },
                    String(confirmation.provider)
                  )
                : null
            ),
            h(
              "p",
              { className: "lyricsync-inline-card-desc" },
              "Check the first 3 lines before aligning audio:"
            ),
            h(
              "pre",
              {
                className: "lyricsync-preview-box",
                dir: detectTextDirection(previewText),
              },
              previewText
            ),
            h(
              "div",
              { className: "lyricsync-card-actions" },
              h(
                "div",
                { className: "lyricsync-toolbar-group" },
                h(
                  "button",
                  {
                    type: "button",
                    className: "lyricsync-btn lyricsync-btn--primary",
                    onClick: handleConfirmLyrics,
                  },
                  "Confirm & Sync"
                ),
                h(
                  "button",
                  {
                    type: "button",
                    className: "lyricsync-btn",
                    onClick: handleRejectConfirmation,
                  },
                  "Paste Different Lyrics"
                )
              )
            )
          );
        }

        // Inline NeedsLyricsInput textarea
        if (needsLyricsInput) {
          return h(
            "section",
            { className: "lyricsync-inline-card", "aria-label": "Paste lyrics to sync" },
            h(
              "div",
              { className: "lyricsync-inline-card-header" },
              h("h2", { className: "lyricsync-inline-card-title" }, "Paste Lyrics")
            ),
            h("textarea", {
              className: "lyricsync-textarea",
              value: pastedLyrics,
              placeholder:
                "No lyrics found automatically \u2014 paste lyrics and press Enter to sync",
              onChange: (e) => setPastedLyrics(e.target.value),
              onKeyDown: (e) => {
                if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
                  e.preventDefault();
                  if (pastedLyrics.trim()) {
                    handleSubmitPastedLyrics();
                  }
                }
              },
            }),
            h(
              "div",
              { className: "lyricsync-card-actions" },
              h(
                "span",
                { className: "lyricsync-hint" },
                "Press Enter to sync \u2022 Shift+Enter for new line"
              ),
              h(
                "div",
                { className: "lyricsync-toolbar-group" },
                h(
                  "button",
                  {
                    type: "button",
                    className: "lyricsync-btn lyricsync-btn--ghost",
                    onClick: () => setNeedsLyricsInput(false),
                  },
                  "Cancel"
                ),
                h(
                  "button",
                  {
                    type: "button",
                    className: "lyricsync-btn lyricsync-btn--primary",
                    disabled: !pastedLyrics.trim(),
                    onClick: handleSubmitPastedLyrics,
                  },
                  "Sync Lyrics"
                )
              )
            )
          );
        }

        // Inline local file picker / path input for `spotify:local:` tracks
        if (isLocalTrack && viewKind !== "synced" && !jobState && agentStatus === "ready") {
          return h(
            "section",
            { className: "lyricsync-inline-card", "aria-label": "Select local audio file" },
            h(
              "div",
              { className: "lyricsync-inline-card-header" },
              h("h2", { className: "lyricsync-inline-card-title" }, "Local File Track"),
              h("span", { className: "lyricsync-source-pill" }, "Never uploaded to LRCLIB")
            ),
            h(
              "p",
              { className: "lyricsync-inline-card-desc" },
              "Select or enter the path to your local MP3/FLAC/WAV file to align karaoke locally (never downloads via yt-dlp)."
            ),
            h(
              "div",
              { className: "lyricsync-input-row" },
              h("input", {
                ref: fileInputRef,
                type: "file",
                className: "lyricsync-file-input",
                accept: ".mp3,.flac,.wav,.ogg,.opus,.m4a,.aac,audio/*",
                onChange: handleLocalFileChange,
              }),
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn",
                  onClick: () => {
                    if (fileInputRef.current) fileInputRef.current.click();
                  },
                },
                localFileName ? "Chosen: " + localFileName : "Choose Audio File..."
              ),
              h("input", {
                type: "text",
                className: "lyricsync-text-input",
                value: localAudioPath,
                placeholder: "C:\\Music\\Artist - Track.flac",
                "aria-label": "Local audio file path",
                onChange: (e) => setLocalAudioPath(e.target.value),
                onKeyDown: (e) => {
                  if (e.key === "Enter" && localAudioPath.trim()) {
                    e.preventDefault();
                    handleSyncLocalFile();
                  }
                },
              }),
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn lyricsync-btn--primary",
                  disabled: !localAudioPath.trim(),
                  onClick: handleSyncLocalFile,
                },
                "Sync Local File"
              )
            ),
            localFileName && !localAudioPath
              ? h(
                  "span",
                  { className: "lyricsync-hint" },
                  "Browser sandbox hid the full folder path for \"" +
                    localFileName +
                    "\" \u2014 paste the full file path above to sync."
                )
              : null
          );
        }

        return null;
      }

      function renderAttributionFooter() {
        if (!attribution || !attribution.provider_name) {
          return null;
        }
        const rawProvider = String(attribution.provider_name).trim();
        if (!rawProvider) return null;

        const providerLabel = /^lyrics\s+from\s+/i.test(rawProvider)
          ? rawProvider
          : "Lyrics from " + rawProvider;

        const providerNode = isSafeHttpUrl(attribution.provider_url)
          ? h(
              "a",
              {
                className: "lyricsync-attribution-link",
                href: attribution.provider_url,
                target: "_blank",
                rel: "noopener noreferrer",
              },
              providerLabel
            )
          : h("span", null, providerLabel);

        let submitterNode = null;
        if (attribution.submitter_name) {
          const name = String(attribution.submitter_name).trim();
          if (name) {
            submitterNode = isSafeHttpUrl(attribution.submitter_url)
              ? h(
                  "a",
                  {
                    className: "lyricsync-attribution-link",
                    href: attribution.submitter_url,
                    target: "_blank",
                    rel: "noopener noreferrer",
                  },
                  name
                )
              : h("span", null, name);
          }
        }

        return h(
          "footer",
          { className: "lyricsync-attribution" },
          providerNode,
          submitterNode ? " \u00B7 submitted by " : null,
          submitterNode
        );
      }

      function getDisplayTranslation(idx, origText) {
        if (!translateEnabled || translationStatus !== "ok") return "";
        const tr = translations[idx];
        if (typeof tr !== "string") return "";
        const trimmedTr = tr.trim();
        if (!trimmedTr) return "";
        if (trimmedTr.toLowerCase() === String(origText || "").trim().toLowerCase()) {
          return "";
        }
        return trimmedTr;
      }

      function renderSyncedLines() {
        const isWordSynced = syncMode === "word_synced";
        lineNodeRefs.current = new Array(lines.length);

        const lineElements = lines.map((line, lineIdx) => {
          const isActive = lineIdx === activeLineIndex;
          const isPast = activeLineIndex >= 0 && lineIdx < activeLineIndex;
          const lineHasWords =
            isWordSynced && Array.isArray(line.words) && line.words.length > 0;
          const dir = detectTextDirection(line.text);
          const translatedText = getDisplayTranslation(lineIdx, line.text);

          let cls = "lyricsync-line";
          if (isActive) cls += " lyricsync-line--active";
          else if (isPast) cls += " lyricsync-line--past";
          if (lineHasWords) cls += " lyricsync-line--word-synced";

          let content;
          if (lineHasWords && isActive) {
            content = line.words.map((word, wIdx) =>
              h(
                "span",
                {
                  key: wIdx,
                  className: "lyricsync-word lyricsync-word--upcoming",
                  ref: (el) => {
                    const mapKey = lineIdx + ":" + wIdx;
                    if (el) wordSpanRefs.current.set(mapKey, el);
                    else wordSpanRefs.current.delete(mapKey);
                  },
                },
                word.text
              )
            );
          } else {
            content = line.text;
          }

          return h(
            "p",
            {
              key: lineIdx + ":" + line.start_ms,
              ref: (el) => {
                lineNodeRefs.current[lineIdx] = el;
              },
              className: cls,
              dir,
              role: "button",
              tabIndex: 0,
              onClick: () => handleSeekLine(line),
              onKeyDown: (e) => {
                if (e.key === "Enter" || e.key === " ") {
                  e.preventDefault();
                  handleSeekLine(line);
                }
              },
            },
            h("span", { className: "lyricsync-line-orig" }, content),
            translatedText
              ? h(
                  "span",
                  {
                    className: "lyricsync-translation",
                    dir: detectTextDirection(translatedText),
                  },
                  translatedText
                )
              : null
          );
        });

        return h(
          "div",
          { className: "lyricsync-lines" },
          lineElements,
          renderAttributionFooter(),
          userScrolling
            ? h(
                "div",
                { className: "lyricsync-resync-pill" },
                h(
                  "button",
                  {
                    type: "button",
                    className: "lyricsync-btn lyricsync-btn--primary",
                    onClick: handleResumeAutoScroll,
                  },
                  "Resume Auto-Scroll"
                )
              )
            : null
        );
      }

      function renderStaticLyrics() {
        const paragraphs = staticText.split(/\r?\n/);
        return h(
          "div",
          { className: "lyricsync-lines" },
          paragraphs.map((line, idx) => {
            if (!line.trim()) {
              return h("div", { key: idx, className: "lyricsync-static-spacer" });
            }
            const translatedText = getDisplayTranslation(idx, line);
            return h(
              "p",
              {
                key: idx,
                className: "lyricsync-static-line",
                dir: detectTextDirection(line),
              },
              h("span", { className: "lyricsync-line-orig" }, line),
              translatedText
                ? h(
                    "span",
                    {
                      className: "lyricsync-static-translation",
                      dir: detectTextDirection(translatedText),
                    },
                    translatedText
                  )
                : null
            );
          }),
          renderAttributionFooter()
        );
      }

      function renderStageBody() {
        if (viewKind === "synced" && lines.length > 0) {
          return renderSyncedLines();
        }

        if (viewKind === "static" && staticText) {
          return renderStaticLyrics();
        }

        if (viewKind === "idle") {
          return h(
            "div",
            { className: "lyricsync-empty" },
            h("div", { className: "lyricsync-empty-icon" }, createMusicIcon(h, 22)),
            h("h2", { className: "lyricsync-empty-title" }, "Nothing playing"),
            h(
              "p",
              { className: "lyricsync-empty-desc" },
              "Start playing any song in Spotify to view or automatically synchronize word-level karaoke lyrics."
            )
          );
        }

        if (viewKind === "non_track") {
          return h(
            "div",
            { className: "lyricsync-empty" },
            h("div", { className: "lyricsync-empty-icon" }, createMicIcon(h, 22)),
            h("h2", { className: "lyricsync-empty-title" }, "Lyrics unavailable for this item"),
            h(
              "p",
              { className: "lyricsync-empty-desc" },
              "LyricSync only activates for music tracks and stays idle for podcasts, audiobooks, and ads."
            )
          );
        }

        if (viewKind === "instrumental") {
          if (jobState || confirmation || needsLyricsInput) {
            return null;
          }
          return h(
            "div",
            { className: "lyricsync-empty" },
            h("div", { className: "lyricsync-empty-icon" }, createMusicIcon(h, 22)),
            h("h2", { className: "lyricsync-empty-title" }, "Instrumental Track"),
            h(
              "p",
              { className: "lyricsync-empty-desc" },
              "No vocals detected for this track. If this song actually has vocals, you can override and sync it now."
            ),
            h(
              "div",
              { className: "lyricsync-toolbar-group" },
              agentStatus === "ready" && !isLocalTrack
                ? h(
                    "button",
                    {
                      type: "button",
                      className: "lyricsync-btn lyricsync-btn--primary",
                      onClick: handleOverrideInstrumentalSync,
                    },
                    "Not Instrumental \u2014 Sync"
                  )
                : null,
              h(
                "button",
                {
                  type: "button",
                  className: "lyricsync-btn",
                  onClick: () => {
                    setSkipReason(null);
                    setNeedsLyricsInput(true);
                  },
                },
                "Paste Lyrics"
              )
            )
          );
        }

        if (viewKind === "loading") {
          return h(
            "div",
            { className: "lyricsync-empty" },
            h("span", { className: "lyricsync-spinner", "aria-hidden": "true" }),
            h("p", { className: "lyricsync-empty-desc" }, "Checking lyrics...")
          );
        }

        // Empty state (no static lyrics yet; if inline fallback or job banner is active, keep calm)
        if (jobState || confirmation || needsLyricsInput || isLocalTrack) {
          return null;
        }

        return h(
          "div",
          { className: "lyricsync-empty" },
          h("div", { className: "lyricsync-empty-icon" }, createMusicIcon(h, 22)),
          h("h2", { className: "lyricsync-empty-title" }, "No synced lyrics yet"),
          h(
            "p",
            { className: "lyricsync-empty-desc" },
            autoSyncEnabled && !skipReason && !longTrackPaused && agentStatus === "ready"
              ? "Auto-sync will begin automatically after 2.5 seconds of playback."
              : "Click Sync Karaoke or paste lyrics to generate local word-level timings."
          ),
          agentStatus === "ready" && !isLocalTrack
            ? h(
                "div",
                { className: "lyricsync-toolbar-group" },
                h(
                  "button",
                  {
                    type: "button",
                    className: "lyricsync-btn lyricsync-btn--primary",
                    onClick: handleManualSync,
                  },
                  "Sync Karaoke"
                ),
                h(
                  "button",
                  {
                    type: "button",
                    className: "lyricsync-btn",
                    onClick: () => setNeedsLyricsInput(true),
                  },
                  "Paste Lyrics"
                )
              )
            : null
        );
      }

      const rootStyleVars = buildMainStyleInlineVars(lyricsStyle);

      return h(
        "div",
        {
          className:
            "lyricsync-root" + (topbarNeedsOffset ? " lyricsync-root--topbar-offset" : ""),
          style: rootStyleVars,
          "data-align": lyricsStyle.lyrics_align,
        },
        renderHeader(),
        renderTranslateDrawer(),
        renderStyleDrawer(),
        renderToolbar(),
        renderPublishReviewStrip(),
        renderTopBanner(),
        renderInlineFallbacks(),
        h(
          "main",
          {
            ref: stageRef,
            className: "lyricsync-stage",
            onScroll: handleStageScroll,
          },
          renderStageBody()
        )
      );
    };
  }

  // Install the unified microphone-button & `/lyrics` redirect hook once on startup.
  // Never runs auto-sync or contacts the local agent until the user opens `/lyricsync`.
  installNavigationHook();

  let CachedAppComponent = null;

  return function renderLyricSyncApp() {
    if (typeof Spicetify === "undefined" || !Spicetify.React) {
      return null;
    }
    if (!CachedAppComponent) {
      CachedAppComponent = createAppComponent();
    }
    return Spicetify.React.createElement(CachedAppComponent, null);
  };
})();
