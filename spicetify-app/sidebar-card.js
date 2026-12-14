/* global Spicetify, getLyricSyncToken */
/**
 * LyricSync — Right-Sidebar Compact Lyrics Card Extension (`lyricsync-sidebar.js`).
 *
 * Pure ES2020+ JavaScript (no bundler, no JSX, no external CDNs, zero DOM storage writes,
 * zero global token exposure). Mounts a native-looking compact lyrics card inside Spotify's
 * right-hand Now Playing View (`.Root__right-sidebar`) directly beneath the track cover/title
 * section and above the `Credits` / `Next in queue` cards.
 */

(function () {
  "use strict";

  const GUARD_SYMBOL = Symbol.for("lyricsync.sidebarCard.v1");
  if (typeof globalThis === "undefined" || typeof document === "undefined") {
    return;
  }
  if (globalThis[GUARD_SYMBOL]) {
    return;
  }
  globalThis[GUARD_SYMBOL] = true;

  // ============================================================================
  // Isolated Auth Token (Injected by lyricsync-setup; Never Exposed Globally)
  // ============================================================================

  const INLINE_TOKEN = "__LYRICSYNC_TOKEN_PLACEHOLDER__";

  function readAuthToken() {
    if (
      typeof INLINE_TOKEN === "string" &&
      INLINE_TOKEN.length >= 32 &&
      /^[0-9a-fA-F]+$/.test(INLINE_TOKEN)
    ) {
      return INLINE_TOKEN;
    }
    try {
      if (typeof getLyricSyncToken === "function") {
        const raw = getLyricSyncToken();
        if (typeof raw === "string") {
          const trimmed = raw.trim();
          if (trimmed.length >= 32 && /^[0-9a-fA-F]+$/.test(trimmed)) {
            return trimmed;
          }
        }
      }
    } catch (_) {
      // ignore
    }
    return "";
  }

  // ============================================================================
  // Constants & Module-Private State (Zero DOM Storage)
  // ============================================================================

  const APP_ROUTE = "/lyricsync";
  const AGENT_HOST = "127.0.0.1";
  const AGENT_PORTS = [47821, 47822, 47823, 47824, 47825];
  const TOKEN_HEADER = "X-LyricSync-Token";
  const CARD_ID = "lyricsync-sidebar-card";
  const STYLE_ID = "lyricsync-sidebar-styles";

  const AUTO_SYNC_DEBOUNCE_MS = 2500;
  const STATUS_POLL_INTERVAL_MS = 350;
  const MAX_AUTO_SYNC_DURATION_MS = 12 * 60 * 1000;
  const USER_SCROLL_HOLD_MS = 4000;
  const SETTINGS_SYNC_EVENT = "lyricsync:settings-changed";

  const FONT_PRESETS = [
    { id: "default", label: "Spotify Default", stack: "var(--font-family, inherit)" },
    { id: "segoe", label: "Segoe UI / System", stack: '"Segoe UI", system-ui, -apple-system, sans-serif' },
    { id: "geometric", label: "Modern Sans (Trebuchet)", stack: '"Segoe UI Variable", "Trebuchet MS", "Montserrat", sans-serif' },
    { id: "humanist", label: "Clean Sans (Verdana)", stack: '"Verdana", "Tahoma", sans-serif' },
    { id: "serif", label: "Editorial Serif (Georgia)", stack: '"Georgia", "Cambria", "Times New Roman", serif' },
    { id: "mono", label: "Monospace (Consolas)", stack: '"Cascadia Mono", "Consolas", "Courier New", monospace' },
    { id: "custom", label: "Custom Font...", stack: "" },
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
    if (/^[0-9a-fA-F]{6}$/.test(hex)) return "#" + hex.toLowerCase();
    if (/^[0-9a-fA-F]{3}$/.test(hex)) {
      return "#" + hex.toLowerCase().split("").map((c) => c + c).join("");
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
    if (preset === "same" && inheritedStack) return inheritedStack;
    if (preset === "custom") {
      const clean = sanitizeCustomFontName(customFont);
      if (clean) return '"' + clean + '", var(--font-family, system-ui, sans-serif)';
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

  const agentSession = {
    activePort: null,
    discoveringPromise: null,
  };

  const tintCache = new Map(); // imageUrl -> { bg, isDark }

  const state = {
    sidebarEl: null,
    sidebarObserver: null,
    sidebarResizeObserver: null,
    cardEl: null,
    replacedNativeEl: null,
    reconcileScheduled: false,
    visible: false,

    runId: 0,
    trackKey: "",
    track: null,
    agentReady: false,
    autoSyncEnabled: true,
    translateEnabled: false,
    translateTargetLang: "ru",
    translations: [],
    translationStatus: "idle", // idle | loading | ok | same_language | no_api_key | rate_limited | error
    translationReqKey: "",
    translationSeq: 0,

    // viewKind: "hidden" | "loading" | "synced" | "static" | "instrumental" | "empty"
    viewKind: "hidden",
    syncMode: "unsynced",
    lines: [],
    staticText: "",
    offsetMs: 0,
    sourceKind: null,
    sourceLabel: "",
    publishStatus: { kind: "not_applicable", reasons: [] },
    attribution: null,

    spotifySyncedTier: null, // null | "line_synced" | "word_synced"
    spotifyUnsyncedText: null,
    resolvedStatic: null, // { text, source }
    autoSkippedReason: null,
    errorMessage: null,

    jobState: null, // { jobId, state, progressPct, trigger }
    confirmation: null, // { jobId, previewLines }
    pasteMode: false,
    pasteText: "",

    activeJob: null, // { jobId, trackUri }
    lastJobId: null,
    pendingAutoSync: null, // { runId, track, unsyncedText }
    debounceTimer: null,
    pollTimer: null,
    publishPollTimer: null,

    // 60fps karaoke refs
    rafId: 0,
    activeLineIndex: -1,
    lastPaintedPosMs: -1,
    userScrolling: false,
    scrollResumeTimer: null,
    programmaticScrollUntil: 0,
    scrollContainerEl: null,
    lineEls: [],
    staticLineEls: [],
    wordSpanMap: new Map(),

    // Adaptive cover tint, half-height expand, and typography/style state
    tint: null,
    expanded: false,
    showStylePanel: false,
    style: Object.assign({}, DEFAULT_LYRICS_STYLE),
    styleSaveTimer: null,
    expandBtnEl: null,
    styleBtnEl: null,
  };

  // ============================================================================
  // Scoped Stylesheet (Matches Spotify Now Playing View Card Aesthetic)
  // ============================================================================

  function injectStyles() {
    if (document.getElementById(STYLE_ID)) return;
    const style = document.createElement("style");
    style.id = STYLE_ID;
    style.textContent = [
      '[data-lyricsync-replaced="true"] { display: none !important; }',
      "/* Apply global LyricSync typography styles to Spotify native fullscreen/cinema lyrics too */",
      ".lyrics-lyrics-container .lyrics-lyrics-contentWrapper {",
      "  font-family: var(--ls-global-lyrics-font, var(--encore-title-font-stack)) !important;",
      "  font-weight: var(--ls-global-lyrics-weight, 700) !important;",
      "  line-height: var(--ls-global-lyrics-line-height, 1.42) !important;",
      "  letter-spacing: var(--ls-global-lyrics-letter-spacing, -0.015em) !important;",
      "  text-align: var(--ls-global-lyrics-align, left) !important;",
      "}",
      ".lyrics-lyrics-container .lyrics-lyricsContent-lyric {",
      "  font-size: calc(1em * var(--ls-global-lyrics-scale, 1));",
      "  opacity: var(--ls-global-lyrics-inactive-opacity, 0.55);",
      "}",
      ".lyrics-lyrics-container .lyrics-lyricsContent-lyric.lyrics-lyricsContent-active {",
      "  color: var(--ls-global-lyrics-active-color, var(--lyrics-color-active)) !important;",
      "  opacity: 1 !important;",
      "}",
      "#" + CARD_ID + " {",
      "  --ls-sb-bg: var(--spice-card, #242424);",
      "  --ls-sb-fg: var(--spice-text, #ffffff);",
      "  --ls-sb-muted: rgba(255, 255, 255, 0.56);",
      "  --ls-sb-dim: rgba(255, 255, 255, 0.36);",
      "  --ls-sb-pill-bg: rgba(0, 0, 0, 0.24);",
      "  --ls-sb-border: rgba(255, 255, 255, 0.1);",
      "  --ls-sb-accent: var(--spice-accent, var(--spice-button, #1db954));",
      "  --ls-sb-lyrics-font: var(--font-family, inherit);",
      "  --ls-sb-lyrics-scale: 1;",
      "  --ls-sb-lyrics-weight: 700;",
      "  --ls-sb-lyrics-line-height: 1.42;",
      "  --ls-sb-lyrics-letter-spacing: -0.015em;",
      "  --ls-sb-lyrics-align: left;",
      "  --ls-sb-active-color: var(--ls-sb-fg);",
      "  --ls-sb-dim-color: var(--ls-sb-dim);",
      "  --ls-sb-inactive-opacity: 0.45;",
      "  --ls-sb-past-opacity: 0.62;",
      "  --ls-sb-tr-font: var(--ls-sb-lyrics-font);",
      "  --ls-sb-tr-scale: 0.72em;",
      "  --ls-sb-tr-weight: 500;",
      "  --ls-sb-tr-style: normal;",
      "  --ls-sb-tr-color: var(--ls-sb-fg);",
      "  --ls-sb-tr-opacity: 0.78;",
      "  --ls-sb-tr-gap: 3px;",
      "  display: flex;",
      "  flex-direction: column;",
      "  gap: 10px;",
      "  width: 100%;",
      "  box-sizing: border-box;",
      "  padding: 16px;",
      "  border-radius: var(--encore-corner-radius-larger, 12px);",
      "  background: var(--ls-sb-bg);",
      "  color: var(--ls-sb-fg);",
      "  font-family: var(--font-family, inherit);",
      "  position: relative;",
      "  overflow: hidden;",
      "  user-select: none;",
      "  transition: background 280ms ease, height 220ms ease;",
      "}",
      "#" + CARD_ID + ".lyricsync-sb--expanded {",
      "  height: var(--ls-sb-expanded-height, 46vh);",
      "  min-height: 260px;",
      "}",
      "#" + CARD_ID + ".lyricsync-sb--expanded .lyricsync-sb-body {",
      "  flex: 1 1 auto;",
      "  max-height: none;",
      "  min-height: 0;",
      "}",
      "#" + CARD_ID + ".lyricsync-sb--theme-surface {",
      "  --ls-sb-muted: var(--spice-subtext, #b3b3b3);",
      "  --ls-sb-dim: rgba(var(--spice-rgb-text, 255, 255, 255), 0.38);",
      "  --ls-sb-pill-bg: rgba(var(--spice-rgb-text, 255, 255, 255), 0.1);",
      "  --ls-sb-border: rgba(var(--spice-rgb-text, 255, 255, 255), 0.12);",
      "}",
      "#" + CARD_ID + ".lyricsync-sb--hidden { display: none !important; }",
      "#" + CARD_ID + ".lyricsync-sb--spaced { margin: 12px 0; }",
      "#" + CARD_ID + " *, #" + CARD_ID + " *::before, #" + CARD_ID + " *::after { box-sizing: border-box; }",
      ".lyricsync-sb-header {",
      "  display: flex;",
      "  align-items: center;",
      "  justify-content: space-between;",
      "  gap: 8px;",
      "  min-width: 0;",
      "}",
      ".lyricsync-sb-header-left {",
      "  display: flex;",
      "  align-items: center;",
      "  gap: 7px;",
      "  min-width: 0;",
      "  flex: 1 1 auto;",
      "}",
      ".lyricsync-sb-title {",
      "  margin: 0;",
      "  font-size: 0.95rem;",
      "  font-weight: 700;",
      "  line-height: 1.2;",
      "  color: var(--ls-sb-fg);",
      "  flex-shrink: 0;",
      "}",
      ".lyricsync-sb-header-actions {",
      "  display: inline-flex;",
      "  align-items: center;",
      "  gap: 6px;",
      "  flex-shrink: 0;",
      "}",
      ".lyricsync-sb-icon-btn {",
      "  display: inline-flex;",
      "  align-items: center;",
      "  justify-content: center;",
      "  width: 28px;",
      "  height: 28px;",
      "  border: none;",
      "  border-radius: 50%;",
      "  background: var(--ls-sb-pill-bg);",
      "  color: var(--ls-sb-fg);",
      "  font-size: 0.72rem;",
      "  font-weight: 700;",
      "  cursor: pointer;",
      "  flex-shrink: 0;",
      "  transition: transform 120ms ease, background-color 140ms ease, opacity 140ms ease, color 140ms ease;",
      "  opacity: 0.88;",
      "}",
      ".lyricsync-sb-icon-btn--active {",
      "  color: var(--ls-sb-accent);",
      "  opacity: 1;",
      "  box-shadow: inset 0 0 0 1px var(--ls-sb-accent);",
      "}",
      ".lyricsync-sb-icon-btn:hover { opacity: 1; transform: scale(1.06); }",
      ".lyricsync-sb-icon-btn:active { transform: scale(0.96); }",
      ".lyricsync-sb-style-panel {",
      "  display: flex;",
      "  flex-direction: column;",
      "  gap: 7px;",
      "  padding: 10px;",
      "  border-radius: 8px;",
      "  background: rgba(0, 0, 0, 0.28);",
      "  border: 1px solid var(--ls-sb-border);",
      "  max-height: 220px;",
      "  overflow-y: auto;",
      "  flex-shrink: 0;",
      "  scrollbar-width: thin;",
      "  user-select: text;",
      "}",
      ".lyricsync-sb-style-group-title {",
      "  font-size: 0.66rem;",
      "  font-weight: 700;",
      "  text-transform: uppercase;",
      "  letter-spacing: 0.04em;",
      "  color: var(--ls-sb-accent);",
      "  margin-top: 2px;",
      "}",
      ".lyricsync-sb-style-row {",
      "  display: flex;",
      "  align-items: center;",
      "  justify-content: space-between;",
      "  gap: 6px;",
      "}",
      ".lyricsync-sb-style-label {",
      "  font-size: 0.7rem;",
      "  font-weight: 600;",
      "  color: var(--ls-sb-fg);",
      "  opacity: 0.82;",
      "  flex-shrink: 0;",
      "}",
      ".lyricsync-sb-style-ctrl {",
      "  display: flex;",
      "  align-items: center;",
      "  gap: 5px;",
      "  flex: 1 1 auto;",
      "  justify-content: flex-end;",
      "  min-width: 0;",
      "}",
      ".lyricsync-sb-select, .lyricsync-sb-input {",
      "  max-width: 150px;",
      "  width: 100%;",
      "  padding: 3px 6px;",
      "  border-radius: 5px;",
      "  border: 1px solid var(--ls-sb-border);",
      "  background: rgba(0, 0, 0, 0.36);",
      "  color: var(--ls-sb-fg);",
      "  font-family: inherit;",
      "  font-size: 0.7rem;",
      "  outline: none;",
      "}",
      ".lyricsync-sb-select option { background: #181818; color: #ffffff; }",
      ".lyricsync-sb-range {",
      "  flex: 1 1 68px;",
      "  min-width: 56px;",
      "  accent-color: var(--ls-sb-accent);",
      "  cursor: pointer;",
      "}",
      ".lyricsync-sb-val {",
      "  font-size: 0.66rem;",
      "  font-weight: 600;",
      "  font-variant-numeric: tabular-nums;",
      "  min-width: 34px;",
      "  text-align: right;",
      "  opacity: 0.9;",
      "}",
      ".lyricsync-sb-color {",
      "  width: 24px;",
      "  height: 20px;",
      "  padding: 0;",
      "  border: 1px solid var(--ls-sb-border);",
      "  border-radius: 4px;",
      "  background: transparent;",
      "  cursor: pointer;",
      "}",
      ".lyricsync-sb-seg {",
      "  display: inline-flex;",
      "  border-radius: 5px;",
      "  border: 1px solid var(--ls-sb-border);",
      "  overflow: hidden;",
      "}",
      ".lyricsync-sb-seg-btn {",
      "  border: none;",
      "  background: rgba(0, 0, 0, 0.25);",
      "  color: var(--ls-sb-fg);",
      "  opacity: 0.72;",
      "  font-size: 0.68rem;",
      "  font-weight: 600;",
      "  padding: 2px 7px;",
      "  cursor: pointer;",
      "}",
      ".lyricsync-sb-seg-btn + .lyricsync-sb-seg-btn { border-left: 1px solid var(--ls-sb-border); }",
      ".lyricsync-sb-seg-btn--active { opacity: 1; background: rgba(255, 255, 255, 0.2); color: var(--ls-sb-accent); }",
      ".lyricsync-sb-body {",
      "  position: relative;",
      "  max-height: 224px;",
      "  overflow-y: auto;",
      "  overflow-x: hidden;",
      "  padding: 8px 2px 16px;",
      "  scrollbar-width: thin;",
      "  scrollbar-color: rgba(255, 255, 255, 0.2) transparent;",
      "  -webkit-mask-image: linear-gradient(to bottom, transparent 0%, #000 10%, #000 86%, transparent 100%);",
      "  mask-image: linear-gradient(to bottom, transparent 0%, #000 10%, #000 86%, transparent 100%);",
      "}",
      ".lyricsync-sb-body::-webkit-scrollbar { width: 4px; }",
      ".lyricsync-sb-body::-webkit-scrollbar-thumb { background: rgba(255, 255, 255, 0.22); border-radius: 4px; }",
      ".lyricsync-sb-lines {",
      "  display: flex;",
      "  flex-direction: column;",
      "  gap: 8px;",
      "}",
      ".lyricsync-sb-line {",
      "  margin: 0;",
      "  padding: 2px 4px;",
      "  border-radius: 6px;",
      "  font-family: var(--ls-sb-lyrics-font);",
      "  font-size: calc(0.98rem * var(--ls-sb-lyrics-scale, 1));",
      "  font-weight: var(--ls-sb-lyrics-weight, 700);",
      "  line-height: var(--ls-sb-lyrics-line-height, 1.42);",
      "  letter-spacing: var(--ls-sb-lyrics-letter-spacing, -0.015em);",
      "  text-align: var(--ls-sb-lyrics-align, left);",
      "  color: var(--ls-sb-active-color, var(--ls-sb-fg));",
      "  opacity: var(--ls-sb-inactive-opacity, 0.48);",
      "  cursor: pointer;",
      "  white-space: pre-wrap;",
      "  word-break: break-word;",
      "  transition: color 180ms ease, opacity 180ms ease, background-color 140ms ease;",
      "}",
      ".lyricsync-sb-line:hover { color: var(--ls-sb-active-color, var(--ls-sb-fg)); opacity: 0.86; background: rgba(255, 255, 255, 0.07); }",
      ".lyricsync-sb-line--past { opacity: var(--ls-sb-past-opacity, 0.62); }",
      ".lyricsync-sb-line--active { color: var(--ls-sb-active-color, var(--ls-sb-fg)); opacity: 1; }",
      ".lyricsync-sb-line--active.lyricsync-sb-line--word-synced { color: var(--ls-sb-dim-color, var(--ls-sb-dim)); opacity: 1; }",
      ".lyricsync-sb-line[dir=\"rtl\"], .lyricsync-sb-static-line[dir=\"rtl\"] { direction: rtl; }",
      "#" + CARD_ID + ":not([data-align=\"center\"]):not([data-align=\"right\"]) .lyricsync-sb-line[dir=\"rtl\"], #" + CARD_ID + ":not([data-align=\"center\"]):not([data-align=\"right\"]) .lyricsync-sb-static-line[dir=\"rtl\"] { text-align: right; }",
      ".lyricsync-sb-word {",
      "  display: inline;",
      "  white-space: pre-wrap;",
      "  background-image: linear-gradient(90deg, var(--ls-sb-active-color, var(--ls-sb-fg)) 0%, var(--ls-sb-active-color, var(--ls-sb-fg)) var(--ls-sb-fill, 0%), var(--ls-sb-dim-color, var(--ls-sb-dim)) var(--ls-sb-fill, 0%), var(--ls-sb-dim-color, var(--ls-sb-dim)) 100%);",
      "  -webkit-background-clip: text;",
      "  background-clip: text;",
      "  color: transparent;",
      "  -webkit-text-fill-color: transparent;",
      "}",
      ".lyricsync-sb-line[dir=\"rtl\"] .lyricsync-sb-word {",
      "  background-image: linear-gradient(270deg, var(--ls-sb-active-color, var(--ls-sb-fg)) 0%, var(--ls-sb-active-color, var(--ls-sb-fg)) var(--ls-sb-fill, 0%), var(--ls-sb-dim-color, var(--ls-sb-dim)) var(--ls-sb-fill, 0%), var(--ls-sb-dim-color, var(--ls-sb-dim)) 100%);",
      "}",
      ".lyricsync-sb-word--sung { color: var(--ls-sb-active-color, var(--ls-sb-fg)); -webkit-text-fill-color: var(--ls-sb-active-color, var(--ls-sb-fg)); background-image: none; }",
      ".lyricsync-sb-word--upcoming { color: var(--ls-sb-dim-color, var(--ls-sb-dim)); -webkit-text-fill-color: var(--ls-sb-dim-color, var(--ls-sb-dim)); background-image: none; }",
      ".lyricsync-sb-line-orig { display: block; }",
      ".lyricsync-sb-translation {",
      "  display: block;",
      "  margin-top: var(--ls-sb-tr-gap, 3px);",
      "  font-family: var(--ls-sb-tr-font, var(--ls-sb-lyrics-font));",
      "  font-size: var(--ls-sb-tr-scale, 0.72em);",
      "  font-weight: var(--ls-sb-tr-weight, 500);",
      "  font-style: var(--ls-sb-tr-style, normal);",
      "  line-height: 1.32;",
      "  letter-spacing: 0;",
      "  color: var(--ls-sb-tr-color, var(--ls-sb-fg));",
      "  opacity: var(--ls-sb-tr-opacity, 0.78);",
      "  -webkit-text-fill-color: currentColor;",
      "  transition: color 180ms ease, opacity 180ms ease;",
      "}",
      ".lyricsync-sb-line--active .lyricsync-sb-translation { color: var(--ls-sb-tr-color, var(--ls-sb-fg)); opacity: var(--ls-sb-tr-opacity, 0.78); }",
      ".lyricsync-sb-translation[dir=\"ltr\"] { direction: ltr; }",
      ".lyricsync-sb-translation[dir=\"rtl\"] { direction: rtl; }",
      ".lyricsync-sb-static-line {",
      "  margin: 0;",
      "  padding: 1px 2px;",
      "  font-family: var(--ls-sb-lyrics-font);",
      "  font-size: calc(0.88rem * var(--ls-sb-lyrics-scale, 1));",
      "  font-weight: var(--ls-sb-lyrics-weight, 600);",
      "  line-height: calc(var(--ls-sb-lyrics-line-height, 1.42) + 0.08);",
      "  letter-spacing: var(--ls-sb-lyrics-letter-spacing, 0);",
      "  text-align: var(--ls-sb-lyrics-align, left);",
      "  color: var(--ls-sb-active-color, var(--ls-sb-fg));",
      "  opacity: 0.88;",
      "  white-space: pre-wrap;",
      "  word-break: break-word;",
      "  user-select: text;",
      "}",
      ".lyricsync-sb-static-translation {",
      "  display: block;",
      "  margin-top: var(--ls-sb-tr-gap, 3px);",
      "  font-family: var(--ls-sb-tr-font, var(--ls-sb-lyrics-font));",
      "  font-size: var(--ls-sb-tr-scale, 0.72em);",
      "  font-weight: var(--ls-sb-tr-weight, 500);",
      "  font-style: var(--ls-sb-tr-style, normal);",
      "  line-height: 1.35;",
      "  letter-spacing: 0;",
      "  color: var(--ls-sb-tr-color, var(--ls-sb-muted));",
      "  opacity: var(--ls-sb-tr-opacity, 0.84);",
      "}",
      ".lyricsync-sb-compact-row {",
      "  display: flex;",
      "  align-items: center;",
      "  justify-content: space-between;",
      "  gap: 8px;",
      "  flex-wrap: wrap;",
      "}",
      ".lyricsync-sb-msg {",
      "  margin: 0;",
      "  font-size: 0.8rem;",
      "  font-weight: 500;",
      "  line-height: 1.35;",
      "  color: var(--ls-sb-muted);",
      "}",
      ".lyricsync-sb-actions {",
      "  display: flex;",
      "  align-items: center;",
      "  gap: 6px;",
      "  flex-wrap: wrap;",
      "}",
      ".lyricsync-sb-btn {",
      "  display: inline-flex;",
      "  align-items: center;",
      "  justify-content: center;",
      "  padding: 5px 11px;",
      "  border-radius: 9999px;",
      "  border: 1px solid var(--ls-sb-border);",
      "  background: var(--ls-sb-pill-bg);",
      "  color: var(--ls-sb-fg);",
      "  font-size: 0.74rem;",
      "  font-weight: 600;",
      "  line-height: 1.2;",
      "  cursor: pointer;",
      "  transition: opacity 140ms ease, transform 100ms ease, background-color 140ms ease;",
      "}",
      ".lyricsync-sb-btn:hover { opacity: 1; background: rgba(255, 255, 255, 0.16); }",
      ".lyricsync-sb-btn:active { transform: scale(0.97); }",
      ".lyricsync-sb-btn--primary {",
      "  background: var(--ls-sb-fg);",
      "  color: #121212;",
      "  border-color: transparent;",
      "}",
      ".lyricsync-sb-btn--primary:hover { opacity: 0.92; background: var(--ls-sb-fg); }",
      ".lyricsync-sb-progress {",
      "  width: 100%;",
      "  height: 3px;",
      "  border-radius: 9999px;",
      "  background: rgba(255, 255, 255, 0.16);",
      "  overflow: hidden;",
      "}",
      ".lyricsync-sb-progress-fill {",
      "  height: 100%;",
      "  background: var(--ls-sb-accent);",
      "  transition: width 260ms ease;",
      "}",
      ".lyricsync-sb-textarea {",
      "  width: 100%;",
      "  min-height: 88px;",
      "  max-height: 160px;",
      "  resize: vertical;",
      "  padding: 8px 10px;",
      "  border-radius: 8px;",
      "  border: 1px solid var(--ls-sb-border);",
      "  background: rgba(0, 0, 0, 0.28);",
      "  color: var(--ls-sb-fg);",
      "  font-family: inherit;",
      "  font-size: 0.8rem;",
      "  line-height: 1.4;",
      "  outline: none;",
      "  user-select: text;",
      "}",
      ".lyricsync-sb-textarea:focus { border-color: var(--ls-sb-accent); }",
      ".lyricsync-sb-preview {",
      "  margin: 0;",
      "  padding: 8px 10px;",
      "  border-radius: 8px;",
      "  background: rgba(0, 0, 0, 0.24);",
      "  font-size: 0.78rem;",
      "  line-height: 1.45;",
      "  color: var(--ls-sb-fg);",
      "  white-space: pre-wrap;",
      "  user-select: text;",
      "}",
      ".lyricsync-sb-footer {",
      "  font-size: 0.68rem;",
      "  color: var(--ls-sb-muted);",
      "  opacity: 0.82;",
      "  padding-top: 2px;",
      "  white-space: nowrap;",
      "  overflow: hidden;",
      "  text-overflow: ellipsis;",
      "}",
    ].join("\n");
    document.head.appendChild(style);
  }

  // ============================================================================
  // Shared Helpers (Track Metadata, Spotify Color-Lyrics, Loopback Agent)
  // ============================================================================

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

  function isOnFullAppRoute() {
    const loc =
      typeof Spicetify !== "undefined" &&
      Spicetify.Platform &&
      Spicetify.Platform.History &&
      Spicetify.Platform.History.location;
    const p = (loc && typeof loc.pathname === "string" && loc.pathname) || "";
    return p === APP_ROUTE || p.startsWith(APP_ROUTE + "/");
  }

  function detectTextDirection(text) {
    if (typeof text !== "string" || !text) return "auto";
    for (let i = 0; i < text.length; i += 1) {
      const code = text.charCodeAt(i);
      if (
        (code >= 0x0590 && code <= 0x05ff) ||
        (code >= 0x0600 && code <= 0x06ff) ||
        (code >= 0x0700 && code <= 0x07bf) ||
        (code >= 0x08a0 && code <= 0x08ff) ||
        (code >= 0xfb50 && code <= 0xfdff) ||
        (code >= 0xfe70 && code <= 0xfeff)
      ) {
        return "rtl";
      }
      if (
        (code >= 0x0041 && code <= 0x005a) ||
        (code >= 0x0061 && code <= 0x007a) ||
        (code >= 0x00c0 && code <= 0x024f) ||
        (code >= 0x0370 && code <= 0x052f) ||
        (code >= 0x3040 && code <= 0x9fff) ||
        (code >= 0xac00 && code <= 0xd7af)
      ) {
        return "ltr";
      }
    }
    return "auto";
  }

  function getPlayerProgressMs() {
    if (typeof Spicetify === "undefined" || !Spicetify.Player) return 0;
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
    if (typeof Spicetify === "undefined" || !Spicetify.Player) return false;
    if (typeof Spicetify.Player.isPlaying === "function") {
      return Boolean(Spicetify.Player.isPlaying());
    }
    return Boolean(Spicetify.Player.data && !Spicetify.Player.data.isPaused);
  }

  function extractTrackMetadata(playerData) {
    if (!playerData || !playerData.item) return null;
    const item = playerData.item;
    const uri = typeof item.uri === "string" ? item.uri : "";
    const type = typeof item.type === "string" ? item.type : "";
    const meta = item.metadata || {};

    if (type !== "track") {
      return { isNonTrack: true, type: type || "unknown", spotify_uri: uri };
    }

    const localFlag =
      isLocalUri(uri) ||
      item.isLocal === true ||
      meta.is_local === "true" ||
      meta.is_local === true;

    if (!uri.startsWith("spotify:track:") && !localFlag) {
      return { isNonTrack: true, type: type || "unknown", spotify_uri: uri };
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
      track_id: localFlag ? "" : extractSpotifyTrackId(uri),
      isrc,
      track_name: title,
      artist_name: artist,
      album_name: album,
      duration_ms: durationMs,
      is_local: localFlag,
      image_url: imageUrl,
    };
  }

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

  function normalizeSyncedLines(rawLines, durationMs) {
    if (!Array.isArray(rawLines) || rawLines.length === 0) return [];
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
      }
      const effectiveText = text || words.map((w) => w.text).join("");
      if (!effectiveText.trim()) continue;
      cleaned.push({ start_ms: startMs, end_ms: endMs, text: effectiveText, words });
    }
    cleaned.sort((a, b) => a.start_ms - b.start_ms);
    const trackDur = Number.isFinite(durationMs) && durationMs > 0 ? Math.round(durationMs) : 0;
    for (let i = 0; i < cleaned.length; i += 1) {
      const line = cleaned[i];
      const nextStart = i + 1 < cleaned.length ? cleaned[i + 1].start_ms : 0;
      if (line.end_ms <= line.start_ms) {
        line.end_ms =
          nextStart > line.start_ms
            ? nextStart
            : trackDur > line.start_ms
              ? trackDur
              : line.start_ms + 4000;
      }
      if (line.words.length > 0) {
        for (let j = 0; j < line.words.length; j += 1) {
          const w = line.words[j];
          if (w.end_ms <= w.start_ms) {
            const nextWs = j + 1 < line.words.length ? line.words[j + 1].start_ms : line.end_ms;
            w.end_ms = Math.max(w.start_ms + 120, nextWs);
          }
        }
      }
    }
    return cleaned;
  }

  function extractSpotifyEntryText(entry) {
    if (!entry) return "";
    if (typeof entry.words === "string") return entry.words;
    if (Array.isArray(entry.words)) {
      return entry.words
        .map((p) => (typeof p === "string" ? p : String((p && (p.words || p.text)) || "")))
        .join("");
    }
    if (typeof entry.text === "string") return entry.text;
    return "";
  }

  function parseSpotifyColorLyrics(response, durationMs) {
    if (!response || typeof response !== "object") return null;
    let root = response;
    if (root.body !== undefined) {
      const unwrapped = parseCosmosJson(root.body);
      if (unwrapped) root = unwrapped;
    }
    const lyricsObj =
      root.lyrics && typeof root.lyrics === "object" && Array.isArray(root.lyrics.lines)
        ? root.lyrics
        : Array.isArray(root.lines)
          ? root
          : null;
    if (!lyricsObj || !Array.isArray(lyricsObj.lines) || lyricsObj.lines.length === 0) {
      return null;
    }

    const rawSyncType = String(lyricsObj.syncType || "").toUpperCase();
    const rawLines = lyricsObj.lines;
    let effectiveSyncType = rawSyncType;
    if (!effectiveSyncType) {
      let distinct = 0;
      let prevTs = -1;
      for (let i = 0; i < rawLines.length; i += 1) {
        const ts = Number(rawLines[i] && rawLines[i].startTimeMs);
        if (Number.isFinite(ts) && ts > 0 && ts !== prevTs) {
          distinct += 1;
          prevTs = ts;
        }
      }
      effectiveSyncType = distinct >= 2 ? "LINE_SYNCED" : "UNSYNCED";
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
        if (!lineText.trim() && i === rawLines.length - 1) continue;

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

    const plain = rawLines.map(extractSpotifyEntryText).join("\n").trim();
    if (!plain) return null;
    return { kind: "unsynced", sync_type: "UNSYNCED", lines: [], plain };
  }

  async function fetchSpotifyColorLyrics(track) {
    if (!track || track.is_local || isLocalUri(track.spotify_uri)) return null;
    const trackId = track.track_id || extractSpotifyTrackId(track.spotify_uri);
    if (!trackId || typeof Spicetify === "undefined") return null;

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
      try {
        const raw = await Spicetify.CosmosAsync.get(url, null, headers);
        const parsed = parseSpotifyColorLyrics(parseCosmosJson(raw), track.duration_ms);
        if (parsed) return parsed;
      } catch (_) {
        // fall through
      }
      try {
        const raw = await Spicetify.CosmosAsync.get(url);
        const parsed = parseSpotifyColorLyrics(parseCosmosJson(raw), track.duration_ms);
        if (parsed) return parsed;
      } catch (_) {
        // fall through
      }
    }

    if (Spicetify.Platform && Spicetify.Platform.LyricsAPI) {
      const api = Spicetify.Platform.LyricsAPI;
      const fns = ["getLyrics", "getColorLyrics", "fetchLyrics", "getTrackLyrics"];
      for (let i = 0; i < fns.length; i += 1) {
        const fn = fns[i];
        if (typeof api[fn] !== "function") continue;
        for (const arg of [trackId, track.spotify_uri]) {
          try {
            const raw = await api[fn](arg);
            const parsed = parseSpotifyColorLyrics(parseCosmosJson(raw), track.duration_ms);
            if (parsed) return parsed;
          } catch (_) {
            // next
          }
        }
      }
    }
    return null;
  }

  // Local loopback agent HTTP client (direct fetch to 127.0.0.1:47821..47825 with X-LyricSync-Token)
  async function rawAgentCall(port, method, path, body, token) {
    if (typeof fetch !== "function") throw new Error("fetch unavailable");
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
      if (timer !== null) clearTimeout(timer);
    }

    let data = null;
    try {
      const text = await resp.text();
      if (text) data = JSON.parse(text);
    } catch (_) {
      data = null;
    }

    if (!resp.ok) {
      const err = new Error((data && data.error) || "HTTP " + resp.status);
      err.status = resp.status;
      throw err;
    }
    return data;
  }

  async function discoverAgentPort(forceRescan) {
    const token = readAuthToken();
    if (!token) return { ok: false, reason: "missing_token" };
    if (!forceRescan && agentSession.activePort) {
      return { ok: true, port: agentSession.activePort, health: null };
    }
    if (agentSession.discoveringPromise) return agentSession.discoveringPromise;

    agentSession.discoveringPromise = (async () => {
      for (let i = 0; i < AGENT_PORTS.length; i += 1) {
        const port = AGENT_PORTS[i];
        try {
          const health = await rawAgentCall(port, "GET", "/health", null, token);
          if (health && health.ok === true) {
            agentSession.activePort = port;
            return { ok: true, port, health };
          }
        } catch (_) {
          // try next port
        }
      }
      agentSession.activePort = null;
      return { ok: false, reason: "unreachable" };
    })();

    try {
      return await agentSession.discoveringPromise;
    } finally {
      agentSession.discoveringPromise = null;
    }
  }

  async function agentRequest(method, path, body) {
    const token = readAuthToken();
    if (!token) return { ok: false, errorType: "missing_token" };
    let port = agentSession.activePort;
    if (!port) {
      const disc = await discoverAgentPort(false);
      if (!disc.ok) return { ok: false, errorType: disc.reason };
      port = disc.port;
    }
    try {
      const data = await rawAgentCall(port, method, path, body, token);
      return { ok: true, data };
    } catch (err) {
      if (err && err.status >= 400 && err.status < 500) {
        return { ok: false, errorType: "http_" + err.status, error: err.message };
      }
      agentSession.activePort = null;
      const redisc = await discoverAgentPort(true);
      if (!redisc.ok) return { ok: false, errorType: redisc.reason };
      try {
        const retry = await rawAgentCall(redisc.port, method, path, body, token);
        return { ok: true, data: retry };
      } catch (e2) {
        return { ok: false, errorType: "network", error: e2 && e2.message };
      }
    }
  }

  function parsePublishStatus(raw, publishedBool) {
    if (typeof raw === "string") {
      if (raw === "Published") return { kind: "published", reasons: [] };
      if (raw === "Publishing") return { kind: "publishing", reasons: [] };
      if (raw === "Failed") return { kind: "failed", reasons: [] };
      if (raw === "NotApplicable") return { kind: "not_applicable", reasons: [] };
    } else if (raw && typeof raw === "object" && raw.HeldForReview) {
      return {
        kind: "held_for_review",
        reasons: Array.isArray(raw.HeldForReview.reasons) ? raw.HeldForReview.reasons : [],
      };
    }
    return publishedBool
      ? { kind: "published", reasons: [] }
      : { kind: "not_applicable", reasons: [] };
  }

  function hasCustomSidebarStyle() {
    const s = state.style || DEFAULT_LYRICS_STYLE;
    return (
      s.lyrics_font_family !== DEFAULT_LYRICS_STYLE.lyrics_font_family ||
      s.sidebar_font_size !== DEFAULT_LYRICS_STYLE.sidebar_font_size ||
      s.lyrics_font_weight !== DEFAULT_LYRICS_STYLE.lyrics_font_weight ||
      s.lyrics_line_height !== DEFAULT_LYRICS_STYLE.lyrics_line_height ||
      s.lyrics_letter_spacing !== DEFAULT_LYRICS_STYLE.lyrics_letter_spacing ||
      s.lyrics_align !== DEFAULT_LYRICS_STYLE.lyrics_align ||
      Boolean(s.lyrics_active_color) ||
      s.lyrics_inactive_opacity !== DEFAULT_LYRICS_STYLE.lyrics_inactive_opacity
    );
  }

  // ============================================================================
  // Adaptive Album-Art Background Tint (CSP/CORS-Safe Canvas Sampling)
  // ============================================================================

  function sampleCoverTint(imageUrl, runId) {
    if (!imageUrl) {
      state.tint = null;
      applyCardTint();
      return;
    }
    if (tintCache.has(imageUrl)) {
      state.tint = tintCache.get(imageUrl);
      applyCardTint();
      return;
    }

    const img = new Image();
    img.crossOrigin = "anonymous";
    img.onload = function () {
      if (state.runId !== runId) return;
      try {
        const canvas = document.createElement("canvas");
        canvas.width = 16;
        canvas.height = 16;
        const ctx = canvas.getContext("2d");
        if (!ctx) return;
        ctx.drawImage(img, 0, 0, 16, 16);
        const data = ctx.getImageData(0, 0, 16, 16).data;
        let rSum = 0;
        let gSum = 0;
        let bSum = 0;
        let wSum = 0;
        for (let i = 0; i < data.length; i += 4) {
          const r = data[i];
          const g = data[i + 1];
          const b = data[i + 2];
          const max = Math.max(r, g, b);
          const min = Math.min(r, g, b);
          const sat = max === 0 ? 0 : (max - min) / max;
          const weight = 0.35 + sat * 1.65;
          rSum += r * weight;
          gSum += g * weight;
          bSum += b * weight;
          wSum += weight;
        }
        if (wSum <= 0) return;
        let r = rSum / wSum;
        let g = gSum / wSum;
        let b = bSum / wSum;

        // Clamp perceived luminance so white text always meets strong contrast (Spotify Lyrics card feel)
        const lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
        if (lum > 105) {
          const scale = 105 / lum;
          r *= scale;
          g *= scale;
          b *= scale;
        } else if (lum < 34) {
          r = Math.min(255, r + (34 - lum) * 0.7);
          g = Math.min(255, g + (34 - lum) * 0.7);
          b = Math.min(255, b + (34 - lum) * 0.7);
        }

        const r1 = Math.round(r);
        const g1 = Math.round(g);
        const b1 = Math.round(b);
        const r2 = Math.max(14, Math.round(r * 0.68));
        const g2 = Math.max(14, Math.round(g * 0.68));
        const b2 = Math.max(14, Math.round(b * 0.68));

        const tint = {
          bg:
            "linear-gradient(180deg, rgb(" +
            r1 +
            "," +
            g1 +
            "," +
            b1 +
            ") 0%, rgb(" +
            r2 +
            "," +
            g2 +
            "," +
            b2 +
            ") 100%)",
          isDark: true,
        };
        if (tintCache.size > 64) {
          const firstKey = tintCache.keys().next().value;
          tintCache.delete(firstKey);
        }
        tintCache.set(imageUrl, tint);
        state.tint = tint;
        applyCardTint();
      } catch (_) {
        // CORS taint or canvas unavailable -> fall back gracefully to Spotify theme surface
        state.tint = null;
        applyCardTint();
      }
    };
    img.onerror = function () {
      if (state.runId !== runId) return;
      state.tint = null;
      applyCardTint();
    };
    img.src = imageUrl;
  }

  function applyCardTint() {
    const card = state.cardEl;
    if (!card) return;
    if (state.tint && state.tint.bg) {
      card.classList.remove("lyricsync-sb--theme-surface");
      card.style.setProperty("--ls-sb-bg", state.tint.bg);
      card.style.setProperty("--ls-sb-fg", "#ffffff");
    } else {
      card.classList.add("lyricsync-sb--theme-surface");
      card.style.removeProperty("--ls-sb-bg");
      card.style.removeProperty("--ls-sb-fg");
    }
    applyCardStyleVars();
  }

  function applyGlobalStyleVars(styleObj) {
    if (typeof document === "undefined" || !document.documentElement) return;
    const s = normalizeLyricsStyle(styleObj);
    const lyricsFont = resolveFontStack(s.lyrics_font_family, s.lyrics_custom_font, null);
    const rootEl = document.documentElement;
    rootEl.style.setProperty("--ls-global-lyrics-font", lyricsFont);
    rootEl.style.setProperty("--ls-global-lyrics-scale", (s.lyrics_font_size / 100).toFixed(2));
    rootEl.style.setProperty("--ls-global-lyrics-weight", String(s.lyrics_font_weight));
    rootEl.style.setProperty("--ls-global-lyrics-line-height", (s.lyrics_line_height / 100).toFixed(2));
    rootEl.style.setProperty("--ls-global-lyrics-letter-spacing", (s.lyrics_letter_spacing / 1000).toFixed(3) + "em");
    rootEl.style.setProperty("--ls-global-lyrics-align", s.lyrics_align);
    if (s.lyrics_active_color) {
      rootEl.style.setProperty("--ls-global-lyrics-active-color", s.lyrics_active_color);
    } else {
      rootEl.style.removeProperty("--ls-global-lyrics-active-color");
    }
    rootEl.style.setProperty("--ls-global-lyrics-inactive-opacity", (s.lyrics_inactive_opacity / 100).toFixed(2));
  }

  function applyCardStyleVars() {
    const s = normalizeLyricsStyle(state.style);
    applyGlobalStyleVars(s);
    const card = state.cardEl;
    if (!card) return;

    const lyricsFont = resolveFontStack(s.lyrics_font_family, s.lyrics_custom_font, null);
    const trFont = resolveFontStack(s.translation_font_family, s.translation_custom_font, lyricsFont);
    const inactiveOp = s.lyrics_inactive_opacity / 100;
    const pastOp = Math.min(0.88, inactiveOp + 0.18);
    const isTinted = Boolean(state.tint && state.tint.bg);
    const activeColor = s.lyrics_active_color || "var(--ls-sb-fg)";
    const dimColor = s.lyrics_active_color
      ? hexToRgba(s.lyrics_active_color, inactiveOp)
      : isTinted
        ? "rgba(255, 255, 255, " + inactiveOp.toFixed(2) + ")"
        : "rgba(var(--spice-rgb-text, 255, 255, 255), " + inactiveOp.toFixed(2) + ")";

    card.setAttribute("data-align", s.lyrics_align);
    card.style.setProperty("--ls-sb-lyrics-font", lyricsFont);
    card.style.setProperty("--ls-sb-lyrics-scale", (s.sidebar_font_size / 100).toFixed(2));
    card.style.setProperty("--ls-sb-lyrics-weight", String(s.lyrics_font_weight));
    card.style.setProperty("--ls-sb-lyrics-line-height", (s.lyrics_line_height / 100).toFixed(2));
    card.style.setProperty("--ls-sb-lyrics-letter-spacing", (s.lyrics_letter_spacing / 1000).toFixed(3) + "em");
    card.style.setProperty("--ls-sb-lyrics-align", s.lyrics_align);
    card.style.setProperty("--ls-sb-active-color", activeColor);
    card.style.setProperty("--ls-sb-dim-color", dimColor);
    card.style.setProperty("--ls-sb-inactive-opacity", inactiveOp.toFixed(2));
    card.style.setProperty("--ls-sb-past-opacity", pastOp.toFixed(2));
    card.style.setProperty("--ls-sb-tr-font", trFont);
    card.style.setProperty("--ls-sb-tr-scale", (s.translation_font_size / 100).toFixed(2) + "em");
    card.style.setProperty("--ls-sb-tr-weight", String(s.translation_font_weight));
    card.style.setProperty("--ls-sb-tr-style", s.translation_italic ? "italic" : "normal");
    card.style.setProperty("--ls-sb-tr-color", s.translation_color || activeColor);
    card.style.setProperty("--ls-sb-tr-opacity", (s.translation_opacity / 100).toFixed(2));
    card.style.setProperty("--ls-sb-tr-gap", s.translation_spacing + "px");
  }

  function updateSidebarExpandedHeight() {
    const card = state.cardEl;
    if (!card) return;
    card.classList.toggle("lyricsync-sb--expanded", Boolean(state.expanded));
    const sidebar = state.sidebarEl;
    const sbHeight = sidebar ? sidebar.clientHeight : 0;
    if (sbHeight > 160) {
      const halfPx = Math.max(260, Math.round(sbHeight * 0.5));
      card.style.setProperty("--ls-sb-expanded-height", halfPx + "px");
    } else {
      card.style.removeProperty("--ls-sb-expanded-height");
    }
  }

  function updateSidebarStyleFields(partial, immediateSave) {
    state.style = normalizeLyricsStyle(Object.assign({}, state.style, partial));
    applyCardStyleVars();

    if (typeof window !== "undefined" && typeof CustomEvent === "function") {
      try {
        window.dispatchEvent(
          new CustomEvent(SETTINGS_SYNC_EVENT, {
            detail: { style: state.style, _source: "sidebar" },
          })
        );
      } catch (_) {
        // ignore
      }
    }

    if (state.styleSaveTimer !== null) {
      clearTimeout(state.styleSaveTimer);
      state.styleSaveTimer = null;
    }

    const persist = () => {
      state.styleSaveTimer = null;
      agentRequest("POST", "/settings", { style: state.style }).then((res) => {
        if (!res || !res.ok || !res.data || !res.data.style) return;
        state.style = normalizeLyricsStyle(res.data.style);
        applyCardStyleVars();
      });
    };

    if (immediateSave) {
      persist();
    } else {
      state.styleSaveTimer = setTimeout(persist, 220);
    }
  }

  // ============================================================================
  // Native Sidebar Lyrics Detection & Anti-Duplication
  // ============================================================================

  const NATIVE_LYRICS_HEADINGS = new Set([
    "lyrics",
    "tekst",
    "текст",
    "текст песни",
    "letra",
    "letras",
    "paroles",
    "songtext",
    "testo",
    "歌詞",
    "가사",
    "歌词",
    "歌詞を見る",
  ]);

  function findNativeSidebarLyricsCard(sidebar) {
    if (!sidebar) return null;

    const directSelectors = [
      '[data-testid="lyrics-card"]',
      '[data-testid="npv-lyrics-card"]',
      '[data-testid="now-playing-view-lyrics"]',
    ];
    for (let i = 0; i < directSelectors.length; i += 1) {
      const el = sidebar.querySelector(directSelectors[i]);
      if (el && el.id !== CARD_ID && (!state.cardEl || !state.cardEl.contains(el))) {
        return el;
      }
    }

    // Heuristic: look for a Spotify card section whose heading matches "Lyrics" / "Tekst" / etc.
    const headings = sidebar.querySelectorAll("h2, h3, [data-encore-id='type']");
    for (let i = 0; i < headings.length; i += 1) {
      const node = headings[i];
      if (state.cardEl && state.cardEl.contains(node)) continue;
      const text = (node.textContent || "").trim().toLowerCase();
      if (!NATIVE_LYRICS_HEADINGS.has(text)) continue;

      let container = node.parentElement;
      for (let depth = 0; depth < 6 && container && container !== sidebar; depth += 1) {
        if (
          container.tagName === "SECTION" ||
          container.tagName === "ARTICLE" ||
          container.getAttribute("data-testid") ||
          container.querySelector('[data-testid="fullscreen-lyric"]') ||
          container.querySelector('button[aria-label*="lyrics" i]') ||
          container.querySelector('button[aria-label*="tekst" i]')
        ) {
          if (container !== sidebar && (!state.cardEl || !state.cardEl.contains(container))) {
            return container;
          }
        }
        container = container.parentElement;
      }
    }
    return null;
  }

  function restoreReplacedNativeCard() {
    if (state.replacedNativeEl) {
      try {
        state.replacedNativeEl.removeAttribute("data-lyricsync-replaced");
      } catch (_) {
        // ignore
      }
      state.replacedNativeEl = null;
    }
  }

  function evaluateDuplicationPolicy(sidebar) {
    const nativeCard = findNativeSidebarLyricsCard(sidebar);
    const nativeVisible = Boolean(
      nativeCard &&
        (nativeCard.getAttribute("data-lyricsync-replaced") === "true" ||
          nativeCard.getBoundingClientRect().height > 20)
    );

    if (!nativeVisible) {
      restoreReplacedNativeCard();
      return { showOurCard: true };
    }

    // Native sidebar lyrics card exists.
    const spotifyIsSynced =
      state.spotifySyncedTier === "line_synced" || state.spotifySyncedTier === "word_synced";
    const weHaveWordUpgrade =
      state.viewKind === "synced" &&
      state.lines.length > 0 &&
      state.syncMode === "word_synced" &&
      state.spotifySyncedTier !== "word_synced";
    const weHaveTranslationUpgrade = Boolean(
      state.translateEnabled &&
        state.translationStatus === "ok" &&
        Array.isArray(state.translations) &&
        state.translations.some((t) => typeof t === "string" && t.trim().length > 0) &&
        (state.viewKind === "synced" || state.viewKind === "static")
    );

    if (
      weHaveWordUpgrade ||
      weHaveTranslationUpgrade ||
      hasCustomSidebarStyle() ||
      state.expanded ||
      state.showStylePanel
    ) {
      if (state.replacedNativeEl && state.replacedNativeEl !== nativeCard) {
        restoreReplacedNativeCard();
      }
      nativeCard.setAttribute("data-lyricsync-replaced", "true");
      state.replacedNativeEl = nativeCard;
      return { showOurCard: true };
    }

    restoreReplacedNativeCard();
    if (spotifyIsSynced || nativeVisible) {
      return { showOurCard: false };
    }
    return { showOurCard: true };
  }

  // ============================================================================
  // Resilient Mounting Inside `.Root__right-sidebar` (Under Track Header, Above Credits)
  // ============================================================================

  function findNowPlayingMountPoint(sidebar) {
    if (!sidebar) return null;
    const rect = sidebar.getBoundingClientRect();
    if (rect.width < 80 || rect.height < 120) return null;

    // Confirm Now Playing View (not Queue / Devices / Friend Activity) is active.
    const npvPanel =
      sidebar.querySelector('[data-testid="NPV_Panel_OpenDiv"]') ||
      sidebar.querySelector('[data-testid="now-playing-view"]') ||
      sidebar;

    const titleAnchor =
      npvPanel.querySelector('[data-testid="context-item-info-title"]') ||
      npvPanel.querySelector(".main-nowPlayingView-nowPlayingWidget");
    if (!titleAnchor) return null;

    // Look for known lower-section cards inside the Now Playing View stack.
    const lowerSelectors = [
      '[data-testid="credits-card"]',
      '[data-testid="next-in-queue-card"]',
      '[data-testid="about-artist-card"]',
      '[data-testid="artist-about-card"]',
      '[data-testid="related-music-videos-card"]',
      '[data-testid="merch-card"]',
      ".main-nowPlayingView-credits",
      ".main-nowPlayingView-aboutArtist",
      ".main-nowPlayingView-section",
    ];
    let lowerCard = null;
    for (let i = 0; i < lowerSelectors.length; i += 1) {
      const candidate = npvPanel.querySelector(lowerSelectors[i]);
      if (
        candidate &&
        candidate.id !== CARD_ID &&
        (!state.cardEl || !state.cardEl.contains(candidate)) &&
        !candidate.contains(titleAnchor)
      ) {
        lowerCard = candidate;
        break;
      }
    }

    if (lowerCard) {
      // Find lowest common ancestor (the vertical card stack) of titleAnchor and lowerCard.
      const titleAncestors = new Set();
      let cur = titleAnchor;
      while (cur && cur !== sidebar.parentElement) {
        titleAncestors.add(cur);
        cur = cur.parentElement;
      }

      let stackChildLower = lowerCard;
      let stackParent = lowerCard.parentElement;
      while (stackParent && !titleAncestors.has(stackParent)) {
        stackChildLower = stackParent;
        stackParent = stackParent.parentElement;
      }

      if (stackParent && stackParent !== document.body) {
        // Walk up from titleAnchor to its direct child inside stackParent so we mount directly
        // beneath the cover art / track title / artist block and above Credits / lower cards!
        let headerChild = titleAnchor;
        while (headerChild.parentElement && headerChild.parentElement !== stackParent) {
          headerChild = headerChild.parentElement;
        }
        if (headerChild.parentElement === stackParent) {
          let beforeNode = headerChild.nextSibling;
          if (beforeNode === state.cardEl) {
            beforeNode = beforeNode.nextSibling;
          }
          return {
            parent: stackParent,
            beforeNode,
          };
        }
        return {
          parent: stackParent,
          beforeNode: stackChildLower,
        };
      }
    }

    // Fallback: mount immediately after the Now Playing track widget block.
    let widget =
      npvPanel.querySelector(".main-nowPlayingView-nowPlayingWidget") ||
      titleAnchor.closest("section, [data-testid]") ||
      titleAnchor.parentElement;
    while (
      widget &&
      widget.parentElement &&
      widget.parentElement !== npvPanel &&
      widget.parentElement !== sidebar &&
      widget.parentElement.children.length <= 1
    ) {
      widget = widget.parentElement;
    }
    if (widget && widget.parentElement) {
      let beforeNode = widget.nextSibling;
      if (beforeNode === state.cardEl) {
        beforeNode = beforeNode.nextSibling;
      }
      return {
        parent: widget.parentElement,
        beforeNode,
      };
    }
    return null;
  }

  function ensureCardElement() {
    if (!state.cardEl) {
      const card = document.createElement("section");
      card.id = CARD_ID;
      card.className = "lyricsync-sb--theme-surface lyricsync-sb--hidden";
      card.setAttribute("aria-label", "LyricSync compact lyrics");
      state.cardEl = card;
    }
    return state.cardEl;
  }

  function parentHasVerticalGap(parent) {
    try {
      const cs = getComputedStyle(parent);
      const rg = parseFloat(cs.rowGap || cs.gap || "0");
      return Number.isFinite(rg) && rg >= 6;
    } catch (_) {
      return false;
    }
  }

  function reconcileMount() {
    state.reconcileScheduled = false;
    const sidebar = state.sidebarEl;
    if (!sidebar || !document.contains(sidebar)) {
      setSidebarVisible(false);
      return;
    }

    const mountPoint = findNowPlayingMountPoint(sidebar);
    if (!mountPoint) {
      if (state.cardEl && state.cardEl.parentElement) {
        state.cardEl.remove();
      }
      restoreReplacedNativeCard();
      setSidebarVisible(false);
      return;
    }

    const card = ensureCardElement();
    const { parent, beforeNode } = mountPoint;

    if (card.parentElement !== parent || card.nextSibling !== beforeNode) {
      if (beforeNode && beforeNode.parentElement === parent) {
        parent.insertBefore(card, beforeNode);
      } else {
        parent.appendChild(card);
      }
    }

    if (parentHasVerticalGap(parent)) {
      card.classList.remove("lyricsync-sb--spaced");
    } else {
      card.classList.add("lyricsync-sb--spaced");
    }

    setSidebarVisible(true);
    updateSidebarExpandedHeight();
    applyCardStyleVars();

    // Avoid wiping DOM (and interrupting sliders/typing) on benign sidebar mutations
    // when our card is already visible and rendered.
    const alreadyRendered =
      !card.classList.contains("lyricsync-sb--hidden") && card.childNodes.length > 0;
    if (alreadyRendered) {
      const dup = evaluateDuplicationPolicy(state.sidebarEl);
      if (!dup.showOurCard) {
        card.classList.add("lyricsync-sb--hidden");
        stopKaraokeLoop();
      }
    } else {
      updateCardVisibilityAndRender();
    }
  }

  function scheduleReconcile() {
    if (state.reconcileScheduled) return;
    state.reconcileScheduled = true;
    requestAnimationFrame(reconcileMount);
  }

  function setSidebarVisible(isNowVisible) {
    if (state.visible === isNowVisible) return;
    state.visible = isNowVisible;
    if (!isNowVisible) {
      stopKaraokeLoop();
      clearDebounceTimer();
    } else {
      syncTrackIfNeeded(false);
      if (state.viewKind === "synced" && state.lines.length > 0) {
        startKaraokeLoop();
      }
    }
  }

  // ============================================================================
  // Timers & 60fps Live Karaoke Scroll (Zero Layout Thrash)
  // ============================================================================

  function clearDebounceTimer() {
    if (state.debounceTimer !== null) {
      clearTimeout(state.debounceTimer);
      state.debounceTimer = null;
    }
    state.pendingAutoSync = null;
  }

  function clearPollTimer() {
    if (state.pollTimer !== null) {
      clearTimeout(state.pollTimer);
      state.pollTimer = null;
    }
  }

  function clearPublishPollTimer() {
    if (state.publishPollTimer !== null) {
      clearTimeout(state.publishPollTimer);
      state.publishPollTimer = null;
    }
  }

  function cancelActiveJob(userInitiated) {
    clearDebounceTimer();
    clearPollTimer();
    clearPublishPollTimer();
    const active = state.activeJob;
    state.activeJob = null;
    if (active && (active.jobId || active.trackUri)) {
      agentRequest("POST", "/cancel", {
        job_id: active.jobId || null,
        track_uri: active.trackUri || null,
        user_initiated: Boolean(userInitiated),
      }).catch(() => {});
    }
  }

  function findActiveLineIndex(lines, posMs) {
    if (!Array.isArray(lines) || lines.length === 0) return -1;
    if (posMs < lines[0].start_ms) return -1;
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

  function paintActiveLineWords(lineIdx, effectivePosMs) {
    if (state.syncMode !== "word_synced" || lineIdx < 0) return;
    const line = state.lines[lineIdx];
    if (!line || !Array.isArray(line.words) || line.words.length === 0) return;
    for (let wIdx = 0; wIdx < line.words.length; wIdx += 1) {
      const span = state.wordSpanMap.get(lineIdx + ":" + wIdx);
      if (!span) continue;
      const word = line.words[wIdx];
      if (effectivePosMs >= word.end_ms) {
        if (!span.classList.contains("lyricsync-sb-word--sung")) {
          span.classList.add("lyricsync-sb-word--sung");
          span.classList.remove("lyricsync-sb-word--upcoming");
          span.style.removeProperty("--ls-sb-fill");
        }
      } else if (effectivePosMs <= word.start_ms) {
        if (!span.classList.contains("lyricsync-sb-word--upcoming")) {
          span.classList.add("lyricsync-sb-word--upcoming");
          span.classList.remove("lyricsync-sb-word--sung");
          span.style.removeProperty("--ls-sb-fill");
        }
      } else {
        span.classList.remove("lyricsync-sb-word--sung");
        span.classList.remove("lyricsync-sb-word--upcoming");
        const dur = Math.max(1, word.end_ms - word.start_ms);
        const pct = Math.max(0, Math.min(100, ((effectivePosMs - word.start_ms) / dur) * 100));
        span.style.setProperty("--ls-sb-fill", pct.toFixed(1) + "%");
      }
    }
  }

  function scrollActiveLineWithinCard(lineIdx) {
    if (state.userScrolling || lineIdx < 0) return;
    const box = state.scrollContainerEl;
    const node = state.lineEls[lineIdx];
    if (!box || !node) return;
    const targetTop = Math.max(
      0,
      node.offsetTop - box.clientHeight / 2 + node.offsetHeight / 2
    );
    state.programmaticScrollUntil = Date.now() + 450;
    if (typeof box.scrollTo === "function") {
      box.scrollTo({ top: targetTop, behavior: "smooth" });
    } else {
      box.scrollTop = targetTop;
    }
  }

  function applyLineActiveClasses(nextIdx) {
    const prevIdx = state.activeLineIndex;
    state.activeLineIndex = nextIdx;

    for (let i = 0; i < state.lineEls.length; i += 1) {
      const el = state.lineEls[i];
      if (!el) continue;
      const isActive = i === nextIdx;
      const isPast = nextIdx >= 0 && i < nextIdx;
      el.classList.toggle("lyricsync-sb-line--active", isActive);
      el.classList.toggle("lyricsync-sb-line--past", isPast);

      // Reset word spans on leaving previously active word-synced line
      if (i === prevIdx && !isActive && state.syncMode === "word_synced") {
        const line = state.lines[i];
        if (line && Array.isArray(line.words) && line.words.length > 0) {
          for (let w = 0; w < line.words.length; w += 1) {
            const span = state.wordSpanMap.get(i + ":" + w);
            if (!span) continue;
            span.classList.remove("lyricsync-sb-word--sung", "lyricsync-sb-word--upcoming");
            span.style.removeProperty("--ls-sb-fill");
          }
        }
      }
    }

    if (nextIdx >= 0) {
      scrollActiveLineWithinCard(nextIdx);
    }
  }

  function updateKaraokeFrame() {
    if (!state.visible || state.viewKind !== "synced" || state.lines.length === 0) return;
    if (state.cardEl && state.cardEl.classList.contains("lyricsync-sb--hidden")) return;

    const effectivePosMs = Math.max(0, getPlayerProgressMs() + state.offsetMs);
    const idx = findActiveLineIndex(state.lines, effectivePosMs);
    if (idx === state.activeLineIndex && effectivePosMs === state.lastPaintedPosMs) {
      return;
    }
    state.lastPaintedPosMs = effectivePosMs;

    if (idx !== state.activeLineIndex) {
      applyLineActiveClasses(idx);
    }
    if (idx >= 0) {
      paintActiveLineWords(idx, effectivePosMs);
    }
  }

  function startKaraokeLoop() {
    if (state.rafId) return;
    function tick() {
      if (!state.visible || state.viewKind !== "synced" || state.lines.length === 0) {
        state.rafId = 0;
        return;
      }
      updateKaraokeFrame();
      state.rafId = requestAnimationFrame(tick);
    }
    updateKaraokeFrame();
    state.rafId = requestAnimationFrame(tick);
  }

  function stopKaraokeLoop() {
    if (state.rafId) {
      cancelAnimationFrame(state.rafId);
      state.rafId = 0;
    }
  }

  // ============================================================================
  // Render Compact Sidebar Card DOM (Zero JSX / Zero React Dependency)
  // ============================================================================

  function createExpandSvg(isExpanded) {
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("width", "14");
    svg.setAttribute("height", "14");
    svg.setAttribute("viewBox", "0 0 16 16");
    svg.setAttribute("fill", "currentColor");
    svg.setAttribute("aria-hidden", "true");
    const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
    path.setAttribute(
      "d",
      isExpanded
        ? "M14.78 1.22a.75.75 0 0 1 0 1.06L11.56 5.5H14.5a.75.75 0 0 1 0 1.5H9.75A.75.75 0 0 1 9 6.25V1.5a.75.75 0 0 1 1.5 0v2.94l3.22-3.22a.75.75 0 0 1 1.06 0zM1.22 14.78a.75.75 0 0 1 0-1.06l3.22-3.22H1.5a.75.75 0 0 1 0-1.5h4.75a.75.75 0 0 1 .75.75v4.75a.75.75 0 0 1-1.5 0v-2.94l-3.22 3.22a.75.75 0 0 1-1.06 0z"
        : "M9.5 1a.75.75 0 0 0 0 1.5h2.94L8.22 6.72a.75.75 0 1 0 1.06 1.06l4.22-4.22V6.5a.75.75 0 0 0 1.5 0V1.75a.75.75 0 0 0-.75-.75H9.5zM6.5 15a.75.75 0 0 0 0-1.5H3.56l4.22-4.22a.75.75 0 1 0-1.06-1.06L2.5 12.44V9.5a.75.75 0 0 0-1.5 0v4.75c0 .414.336.75.75.75H6.5z"
    );
    svg.appendChild(path);
    return svg;
  }

  function formatSingleProviderFooter() {
    if (state.attribution && state.attribution.provider_name) {
      const rawProv = String(state.attribution.provider_name).trim();
      if (rawProv) {
        return /^lyrics\s+from\s+/i.test(rawProv) ? rawProv : "Lyrics from " + rawProv;
      }
    }
    const base = (state.sourceLabel || "").trim();
    if (!base) return "";
    if (base === "Local AI") {
      if (state.publishStatus.kind === "published") return "Local AI \u00B7 Published to LRCLIB";
      if (state.publishStatus.kind === "publishing") return "Local AI \u00B7 Publishing\u2026";
      return "Local AI";
    }
    if (/^lyrics\s+from\s+/i.test(base)) return base;
    return "Lyrics from " + base;
  }

  function updateExpandButtonUi() {
    const btn = state.expandBtnEl;
    if (!btn) return;
    btn.textContent = "";
    btn.appendChild(createExpandSvg(state.expanded));
    const label = state.expanded ? "Collapse lyrics" : "Expand lyrics to half height";
    btn.title = label;
    btn.setAttribute("aria-label", label);
    btn.setAttribute("aria-expanded", state.expanded ? "true" : "false");
    btn.classList.toggle("lyricsync-sb-icon-btn--active", Boolean(state.expanded));
  }

  function buildSidebarStylePanel() {
    const panel = document.createElement("div");
    panel.className = "lyricsync-sb-style-panel";
    panel.setAttribute("aria-label", "Text and translation style settings");

    const s = state.style;

    function addGroupTitle(text) {
      const el = document.createElement("div");
      el.className = "lyricsync-sb-style-group-title";
      el.textContent = text;
      panel.appendChild(el);
    }

    function addRow(labelText, buildCtrl) {
      const row = document.createElement("div");
      row.className = "lyricsync-sb-style-row";
      const lbl = document.createElement("span");
      lbl.className = "lyricsync-sb-style-label";
      lbl.textContent = labelText;
      const ctrl = document.createElement("div");
      ctrl.className = "lyricsync-sb-style-ctrl";
      buildCtrl(ctrl);
      row.appendChild(lbl);
      row.appendChild(ctrl);
      panel.appendChild(row);
      return row;
    }

    function addRangeRow(labelText, min, max, step, value, formatVal, onVal) {
      addRow(labelText, (ctrl) => {
        const input = document.createElement("input");
        input.type = "range";
        input.className = "lyricsync-sb-range";
        input.min = String(min);
        input.max = String(max);
        input.step = String(step);
        input.value = String(value);
        const readout = document.createElement("span");
        readout.className = "lyricsync-sb-val";
        readout.textContent = formatVal(value);
        input.addEventListener("input", () => {
          const v = Number(input.value);
          readout.textContent = formatVal(v);
          onVal(v);
        });
        ctrl.appendChild(input);
        ctrl.appendChild(readout);
      });
    }

    // Lyrics Text group
    addGroupTitle("Lyrics Text");

    let customLyricsRow = null;
    addRow("Font", (ctrl) => {
      const sel = document.createElement("select");
      sel.className = "lyricsync-sb-select";
      for (let i = 0; i < FONT_PRESETS.length; i += 1) {
        const opt = document.createElement("option");
        opt.value = FONT_PRESETS[i].id;
        opt.textContent = FONT_PRESETS[i].label;
        if (FONT_PRESETS[i].id === s.lyrics_font_family) opt.selected = true;
        sel.appendChild(opt);
      }
      sel.addEventListener("change", () => {
        updateSidebarStyleFields({ lyrics_font_family: sel.value }, true);
        if (customLyricsRow) {
          customLyricsRow.style.display = sel.value === "custom" ? "flex" : "none";
        }
      });
      ctrl.appendChild(sel);
    });

    customLyricsRow = addRow("Custom", (ctrl) => {
      const inp = document.createElement("input");
      inp.type = "text";
      inp.className = "lyricsync-sb-input";
      inp.placeholder = "e.g. Rubik, Arial";
      inp.value = s.lyrics_custom_font || "";
      inp.addEventListener("input", () => {
        updateSidebarStyleFields({ lyrics_custom_font: inp.value }, false);
      });
      ctrl.appendChild(inp);
    });
    customLyricsRow.style.display = s.lyrics_font_family === "custom" ? "flex" : "none";

    addRangeRow("Mini Size", 70, 160, 5, s.sidebar_font_size, (v) => v + "%", (v) => {
      updateSidebarStyleFields({ sidebar_font_size: v }, false);
    });
    addRangeRow("Main Size", 70, 180, 5, s.lyrics_font_size, (v) => v + "%", (v) => {
      updateSidebarStyleFields({ lyrics_font_size: v }, false);
    });

    addRow("Weight", (ctrl) => {
      const sel = document.createElement("select");
      sel.className = "lyricsync-sb-select";
      const opts = [
        [400, "Regular (400)"],
        [500, "Medium (500)"],
        [600, "SemiBold (600)"],
        [700, "Bold (700)"],
        [800, "ExtraBold (800)"],
      ];
      for (let i = 0; i < opts.length; i += 1) {
        const opt = document.createElement("option");
        opt.value = String(opts[i][0]);
        opt.textContent = opts[i][1];
        if (opts[i][0] === s.lyrics_font_weight) opt.selected = true;
        sel.appendChild(opt);
      }
      sel.addEventListener("change", () => {
        updateSidebarStyleFields({ lyrics_font_weight: Number(sel.value) }, true);
      });
      ctrl.appendChild(sel);
    });

    addRow("Align", (ctrl) => {
      const seg = document.createElement("div");
      seg.className = "lyricsync-sb-seg";
      const aligns = [
        ["left", "Left"],
        ["center", "Center"],
        ["right", "Right"],
      ];
      const btns = [];
      for (let i = 0; i < aligns.length; i += 1) {
        const code = aligns[i][0];
        const b = document.createElement("button");
        b.type = "button";
        b.className =
          "lyricsync-sb-seg-btn" + (s.lyrics_align === code ? " lyricsync-sb-seg-btn--active" : "");
        b.textContent = aligns[i][1];
        b.addEventListener("click", () => {
          updateSidebarStyleFields({ lyrics_align: code }, true);
          for (let j = 0; j < btns.length; j += 1) {
            btns[j].classList.toggle("lyricsync-sb-seg-btn--active", aligns[j][0] === code);
          }
        });
        btns.push(b);
        seg.appendChild(b);
      }
      ctrl.appendChild(seg);
    });

    addRangeRow("Line Height", 115, 200, 5, s.lyrics_line_height, (v) => (v / 100).toFixed(2), (v) => {
      updateSidebarStyleFields({ lyrics_line_height: v }, false);
    });

    addRow("Color", (ctrl) => {
      const col = document.createElement("input");
      col.type = "color";
      col.className = "lyricsync-sb-color";
      col.value = s.lyrics_active_color || "#ffffff";
      const rst = document.createElement("button");
      rst.type = "button";
      rst.className = "lyricsync-sb-btn";
      rst.style.padding = "2px 8px";
      rst.style.fontSize = "0.66rem";
      rst.textContent = s.lyrics_active_color ? "Reset" : "Theme";
      col.addEventListener("input", () => {
        rst.textContent = "Reset";
        updateSidebarStyleFields({ lyrics_active_color: col.value }, false);
      });
      rst.addEventListener("click", () => {
        col.value = "#ffffff";
        rst.textContent = "Theme";
        updateSidebarStyleFields({ lyrics_active_color: "" }, true);
      });
      ctrl.appendChild(col);
      ctrl.appendChild(rst);
    });

    addRangeRow("Inactive", 15, 85, 5, s.lyrics_inactive_opacity, (v) => v + "%", (v) => {
      updateSidebarStyleFields({ lyrics_inactive_opacity: v }, false);
    });

    // Translation group
    addGroupTitle("Translation");

    let customTrRow = null;
    addRow("Font", (ctrl) => {
      const sel = document.createElement("select");
      sel.className = "lyricsync-sb-select";
      const sameOpt = document.createElement("option");
      sameOpt.value = "same";
      sameOpt.textContent = "Same as Lyrics";
      if (s.translation_font_family === "same") sameOpt.selected = true;
      sel.appendChild(sameOpt);
      for (let i = 0; i < FONT_PRESETS.length; i += 1) {
        const opt = document.createElement("option");
        opt.value = FONT_PRESETS[i].id;
        opt.textContent = FONT_PRESETS[i].label;
        if (FONT_PRESETS[i].id === s.translation_font_family) opt.selected = true;
        sel.appendChild(opt);
      }
      sel.addEventListener("change", () => {
        updateSidebarStyleFields({ translation_font_family: sel.value }, true);
        if (customTrRow) {
          customTrRow.style.display = sel.value === "custom" ? "flex" : "none";
        }
      });
      ctrl.appendChild(sel);
    });

    customTrRow = addRow("Custom", (ctrl) => {
      const inp = document.createElement("input");
      inp.type = "text";
      inp.className = "lyricsync-sb-input";
      inp.placeholder = "e.g. Georgia, Segoe UI";
      inp.value = s.translation_custom_font || "";
      inp.addEventListener("input", () => {
        updateSidebarStyleFields({ translation_custom_font: inp.value }, false);
      });
      ctrl.appendChild(inp);
    });
    customTrRow.style.display = s.translation_font_family === "custom" ? "flex" : "none";

    addRangeRow("Size", 50, 120, 2, s.translation_font_size, (v) => v + "%", (v) => {
      updateSidebarStyleFields({ translation_font_size: v }, false);
    });

    addRow("Weight", (ctrl) => {
      const sel = document.createElement("select");
      sel.className = "lyricsync-sb-select";
      const opts = [
        [400, "Regular (400)"],
        [500, "Medium (500)"],
        [600, "SemiBold (600)"],
        [700, "Bold (700)"],
      ];
      for (let i = 0; i < opts.length; i += 1) {
        const opt = document.createElement("option");
        opt.value = String(opts[i][0]);
        opt.textContent = opts[i][1];
        if (opts[i][0] === s.translation_font_weight) opt.selected = true;
        sel.appendChild(opt);
      }
      sel.addEventListener("change", () => {
        updateSidebarStyleFields({ translation_font_weight: Number(sel.value) }, true);
      });
      ctrl.appendChild(sel);
    });

    addRow("Italic", (ctrl) => {
      const seg = document.createElement("div");
      seg.className = "lyricsync-sb-seg";
      const normBtn = document.createElement("button");
      normBtn.type = "button";
      normBtn.className =
        "lyricsync-sb-seg-btn" + (!s.translation_italic ? " lyricsync-sb-seg-btn--active" : "");
      normBtn.textContent = "Normal";
      const itBtn = document.createElement("button");
      itBtn.type = "button";
      itBtn.className =
        "lyricsync-sb-seg-btn" + (s.translation_italic ? " lyricsync-sb-seg-btn--active" : "");
      itBtn.textContent = "Italic";
      normBtn.addEventListener("click", () => {
        updateSidebarStyleFields({ translation_italic: false }, true);
        normBtn.classList.add("lyricsync-sb-seg-btn--active");
        itBtn.classList.remove("lyricsync-sb-seg-btn--active");
      });
      itBtn.addEventListener("click", () => {
        updateSidebarStyleFields({ translation_italic: true }, true);
        itBtn.classList.add("lyricsync-sb-seg-btn--active");
        normBtn.classList.remove("lyricsync-sb-seg-btn--active");
      });
      seg.appendChild(normBtn);
      seg.appendChild(itBtn);
      ctrl.appendChild(seg);
    });

    addRow("Color", (ctrl) => {
      const col = document.createElement("input");
      col.type = "color";
      col.className = "lyricsync-sb-color";
      col.value = s.translation_color || "#b3b3b3";
      const rst = document.createElement("button");
      rst.type = "button";
      rst.className = "lyricsync-sb-btn";
      rst.style.padding = "2px 8px";
      rst.style.fontSize = "0.66rem";
      rst.textContent = s.translation_color ? "Reset" : "Theme";
      col.addEventListener("input", () => {
        rst.textContent = "Reset";
        updateSidebarStyleFields({ translation_color: col.value }, false);
      });
      rst.addEventListener("click", () => {
        col.value = "#b3b3b3";
        rst.textContent = "Theme";
        updateSidebarStyleFields({ translation_color: "" }, true);
      });
      ctrl.appendChild(col);
      ctrl.appendChild(rst);
    });

    addRangeRow("Opacity", 30, 100, 5, s.translation_opacity, (v) => v + "%", (v) => {
      updateSidebarStyleFields({ translation_opacity: v }, false);
    });
    addRangeRow("Gap", 0, 16, 1, s.translation_spacing, (v) => v + "px", (v) => {
      updateSidebarStyleFields({ translation_spacing: v }, false);
    });

    const footerActions = document.createElement("div");
    footerActions.className = "lyricsync-sb-actions";
    footerActions.style.justifyContent = "space-between";
    footerActions.style.marginTop = "4px";

    const resetBtn = document.createElement("button");
    resetBtn.type = "button";
    resetBtn.className = "lyricsync-sb-btn";
    resetBtn.textContent = "Reset";
    resetBtn.addEventListener("click", () => {
      updateSidebarStyleFields(DEFAULT_LYRICS_STYLE, true);
      updateCardVisibilityAndRender();
    });

    const doneBtn = document.createElement("button");
    doneBtn.type = "button";
    doneBtn.className = "lyricsync-sb-btn lyricsync-sb-btn--primary";
    doneBtn.textContent = "Done";
    doneBtn.addEventListener("click", () => {
      state.showStylePanel = false;
      updateCardVisibilityAndRender();
    });

    footerActions.appendChild(resetBtn);
    footerActions.appendChild(doneBtn);
    panel.appendChild(footerActions);

    return panel;
  }

  function formatCompactJobLabel(job) {
    if (!job) return "Syncing\u2026";
    switch (job.state) {
      case "downloading_model": {
        const pct = Math.max(0, Math.min(100, Math.round(job.progressPct || 0)));
        return "Downloading model" + (pct > 0 ? " " + pct + "%\u2026" : "\u2026");
      }
      case "fetching_lyrics":
        return "Finding lyrics\u2026";
      case "fetching_audio":
        return "Fetching audio\u2026";
      case "aligning_pass1":
        return "Syncing words\u2026";
      case "separating_vocals":
        return "Separating vocals\u2026";
      case "aligning_pass2":
        return "Refining timings\u2026";
      default:
        return "Syncing\u2026";
    }
  }

  function updateCardVisibilityAndRender() {
    const card = state.cardEl;
    if (!card || !state.visible) return;

    if (!state.track || state.track.isNonTrack || state.viewKind === "hidden") {
      restoreReplacedNativeCard();
      card.classList.add("lyricsync-sb--hidden");
      stopKaraokeLoop();
      return;
    }

    // If agent is offline and Spotify didn't give us lyrics either, stay out of the way.
    if (
      !state.agentReady &&
      state.viewKind !== "synced" &&
      state.viewKind !== "static" &&
      state.viewKind !== "loading"
    ) {
      restoreReplacedNativeCard();
      card.classList.add("lyricsync-sb--hidden");
      stopKaraokeLoop();
      return;
    }

    const dup = evaluateDuplicationPolicy(state.sidebarEl);
    if (!dup.showOurCard) {
      card.classList.add("lyricsync-sb--hidden");
      stopKaraokeLoop();
      return;
    }

    card.classList.remove("lyricsync-sb--hidden");
    updateSidebarExpandedHeight();
    applyCardTint();
    renderCardContents(card);

    if (state.viewKind === "synced" && state.lines.length > 0) {
      startKaraokeLoop();
    } else {
      stopKaraokeLoop();
    }
  }

  function getDisplayTranslation(idx, origText) {
    if (!state.translateEnabled || state.translationStatus !== "ok") return "";
    const tr = state.translations[idx];
    if (typeof tr !== "string") return "";
    const trimmed = tr.trim();
    if (!trimmed) return "";
    if (trimmed.toLowerCase() === String(origText || "").trim().toLowerCase()) return "";
    return trimmed;
  }

  function applySidebarTranslationsInPlace() {
    if (state.viewKind === "synced" && state.lineEls.length > 0) {
      for (let i = 0; i < state.lineEls.length; i += 1) {
        const p = state.lineEls[i];
        if (!p) continue;
        const origText = (state.lines[i] && state.lines[i].text) || "";
        const tr = getDisplayTranslation(i, origText);
        let trEl = p.querySelector(".lyricsync-sb-translation");
        if (tr) {
          if (!trEl) {
            trEl = document.createElement("span");
            trEl.className = "lyricsync-sb-translation";
            p.appendChild(trEl);
          }
          trEl.dir = detectTextDirection(tr);
          trEl.textContent = tr;
        } else if (trEl) {
          trEl.remove();
        }
      }
      return;
    }

    if (state.viewKind === "static" && state.staticLineEls.length > 0) {
      const rows = state.staticText.split(/\r?\n/);
      for (let i = 0; i < state.staticLineEls.length; i += 1) {
        const entry = state.staticLineEls[i];
        if (!entry || !entry.el) continue;
        const origText = rows[entry.rowIdx] || "";
        const tr = getDisplayTranslation(entry.rowIdx, origText);
        let trEl = entry.el.querySelector(".lyricsync-sb-static-translation");
        if (tr) {
          if (!trEl) {
            trEl = document.createElement("span");
            trEl.className = "lyricsync-sb-static-translation";
            entry.el.appendChild(trEl);
          }
          trEl.dir = detectTextDirection(tr);
          trEl.textContent = tr;
        } else if (trEl) {
          trEl.remove();
        }
      }
    }
  }

  function maybeFetchSidebarTranslations(runId) {
    if (
      !state.visible ||
      !state.agentReady ||
      !state.translateEnabled ||
      !state.track ||
      state.track.isNonTrack ||
      state.runId !== runId
    ) {
      return;
    }

    let inputLines = null;
    if (state.viewKind === "synced" && state.lines.length > 0) {
      inputLines = state.lines.map((l) => (l && typeof l.text === "string" ? l.text : ""));
    } else if (state.viewKind === "static" && state.staticText.trim()) {
      inputLines = state.staticText.split(/\r?\n/);
    }
    if (!inputLines || inputLines.length === 0) return;

    const reqKey = [
      state.track.spotify_uri,
      state.translateTargetLang,
      state.viewKind,
      inputLines.length,
      inputLines[0] || "",
      inputLines[inputLines.length - 1] || "",
    ].join("\u001f");

    if (state.translationReqKey === reqKey) {
      return;
    }
    state.translationReqKey = reqKey;
    const seq = state.translationSeq + 1;
    state.translationSeq = seq;
    state.translationStatus = "loading";

    agentRequest("POST", "/translate", {
      spotify_uri: state.track.spotify_uri,
      lines: inputLines,
      target_lang: state.translateTargetLang,
    }).then((res) => {
      if (state.runId !== runId || state.translationSeq !== seq) return;
      if (!res.ok || !res.data) {
        state.translations = [];
        state.translationStatus = "error";
        return;
      }
      const payload = res.data;
      if (payload.status === "ok" && Array.isArray(payload.translations)) {
        state.translations = payload.translations;
        state.translationStatus = "ok";
        const cardHidden = Boolean(
          state.cardEl && state.cardEl.classList.contains("lyricsync-sb--hidden")
        );
        if (cardHidden) {
          updateCardVisibilityAndRender();
        } else {
          applySidebarTranslationsInPlace();
        }
      } else {
        state.translations = [];
        state.translationStatus = payload.status || "error";
      }
    });
  }

  function renderCardContents(card) {
    card.textContent = "";
    state.scrollContainerEl = null;
    state.lineEls = [];
    state.staticLineEls = [];
    state.wordSpanMap.clear();
    state.activeLineIndex = -1;
    state.lastPaintedPosMs = -1;

    // Clean header (`Lyrics` + `Aa` style toggle + half-height expand/collapse button;
    // no duplicate provider badge — provider attribution renders once in `.lyricsync-sb-footer`).
    const header = document.createElement("div");
    header.className = "lyricsync-sb-header";

    const headerLeft = document.createElement("div");
    headerLeft.className = "lyricsync-sb-header-left";

    const title = document.createElement("h3");
    title.className = "lyricsync-sb-title";
    title.textContent = "Lyrics";
    headerLeft.appendChild(title);

    const headerActions = document.createElement("div");
    headerActions.className = "lyricsync-sb-header-actions";

    const styleBtn = document.createElement("button");
    styleBtn.type = "button";
    styleBtn.className =
      "lyricsync-sb-icon-btn" + (state.showStylePanel ? " lyricsync-sb-icon-btn--active" : "");
    styleBtn.textContent = "Aa";
    styleBtn.title = "Text and translation style settings";
    styleBtn.setAttribute("aria-label", "Text and translation style settings");
    styleBtn.setAttribute("aria-expanded", state.showStylePanel ? "true" : "false");
    styleBtn.addEventListener("click", () => {
      state.showStylePanel = !state.showStylePanel;
      updateCardVisibilityAndRender();
    });
    state.styleBtnEl = styleBtn;

    const expandBtn = document.createElement("button");
    expandBtn.type = "button";
    expandBtn.className = "lyricsync-sb-icon-btn";
    state.expandBtnEl = expandBtn;
    updateExpandButtonUi();
    expandBtn.addEventListener("click", () => {
      state.expanded = !state.expanded;
      updateSidebarExpandedHeight();
      updateExpandButtonUi();
      if (state.expanded && state.cardEl && typeof state.cardEl.scrollIntoView === "function") {
        setTimeout(() => {
          try {
            state.cardEl.scrollIntoView({ behavior: "smooth", block: "end" });
          } catch (_) {
            // ignore
          }
          if (state.activeLineIndex >= 0) {
            scrollActiveLineWithinCard(state.activeLineIndex);
          }
        }, 60);
      } else if (state.activeLineIndex >= 0) {
        setTimeout(() => scrollActiveLineWithinCard(state.activeLineIndex), 60);
      }
    });

    headerActions.appendChild(styleBtn);
    headerActions.appendChild(expandBtn);
    header.appendChild(headerLeft);
    header.appendChild(headerActions);
    card.appendChild(header);

    if (state.showStylePanel) {
      card.appendChild(buildSidebarStylePanel());
    }

    // Inline active sync progress strip (keeps card super compact)
    if (state.jobState) {
      const row = document.createElement("div");
      row.className = "lyricsync-sb-compact-row";

      const msg = document.createElement("p");
      msg.className = "lyricsync-sb-msg";
      msg.textContent = formatCompactJobLabel(state.jobState);

      const cancelBtn = document.createElement("button");
      cancelBtn.type = "button";
      cancelBtn.className = "lyricsync-sb-btn";
      cancelBtn.textContent = "Cancel";
      cancelBtn.addEventListener("click", () => {
        cancelActiveJob(true);
        state.jobState = null;
        state.autoSkippedReason = "user_cancelled";
        updateCardVisibilityAndRender();
      });

      row.appendChild(msg);
      row.appendChild(cancelBtn);
      card.appendChild(row);

      const bar = document.createElement("div");
      bar.className = "lyricsync-sb-progress";
      const fill = document.createElement("div");
      fill.className = "lyricsync-sb-progress-fill";
      const pct = Math.max(6, Math.min(100, Number(state.jobState.progressPct) || 10));
      fill.style.width = pct + "%";
      bar.appendChild(fill);
      card.appendChild(bar);
    }

    // Inline confirmation prompt (compact 2-line preview)
    if (state.confirmation) {
      const pre = document.createElement("pre");
      pre.className = "lyricsync-sb-preview";
      pre.textContent =
        state.confirmation.previewLines.slice(0, 2).join("\n") || "(Preview unavailable)";
      pre.dir = detectTextDirection(pre.textContent);
      card.appendChild(pre);

      const actions = document.createElement("div");
      actions.className = "lyricsync-sb-actions";

      const okBtn = document.createElement("button");
      okBtn.type = "button";
      okBtn.className = "lyricsync-sb-btn lyricsync-sb-btn--primary";
      okBtn.textContent = "Confirm & Sync";
      okBtn.addEventListener("click", handleConfirmJob);

      const pasteBtn = document.createElement("button");
      pasteBtn.type = "button";
      pasteBtn.className = "lyricsync-sb-btn";
      pasteBtn.textContent = "Paste";
      pasteBtn.addEventListener("click", () => {
        const jid = state.confirmation && state.confirmation.jobId;
        state.confirmation = null;
        state.pasteMode = true;
        if (jid) {
          agentRequest("POST", "/confirm", { job_id: jid, confirmed: false }).catch(() => {});
        }
        updateCardVisibilityAndRender();
      });

      actions.appendChild(okBtn);
      actions.appendChild(pasteBtn);
      card.appendChild(actions);
      return;
    }

    // Inline compact Paste Lyrics box
    if (state.pasteMode) {
      const ta = document.createElement("textarea");
      ta.className = "lyricsync-sb-textarea";
      ta.placeholder = "Paste lyrics and press Enter to sync\u2026";
      ta.value = state.pasteText;
      ta.addEventListener("input", () => {
        state.pasteText = ta.value;
      });
      ta.addEventListener("keydown", (e) => {
        if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
          e.preventDefault();
          if (state.pasteText.trim()) handleSubmitPastedLyrics();
        }
      });
      card.appendChild(ta);

      const actions = document.createElement("div");
      actions.className = "lyricsync-sb-actions";

      const syncBtn = document.createElement("button");
      syncBtn.type = "button";
      syncBtn.className = "lyricsync-sb-btn lyricsync-sb-btn--primary";
      syncBtn.textContent = "Sync";
      syncBtn.addEventListener("click", handleSubmitPastedLyrics);

      const cancelBtn = document.createElement("button");
      cancelBtn.type = "button";
      cancelBtn.className = "lyricsync-sb-btn";
      cancelBtn.textContent = "Cancel";
      cancelBtn.addEventListener("click", () => {
        state.pasteMode = false;
        updateCardVisibilityAndRender();
      });

      actions.appendChild(syncBtn);
      actions.appendChild(cancelBtn);
      card.appendChild(actions);
      return;
    }

    // Synced karaoke / line-synced scrollable body
    if (state.viewKind === "synced" && state.lines.length > 0) {
      const body = document.createElement("div");
      body.className = "lyricsync-sb-body";
      body.addEventListener("scroll", () => {
        if (Date.now() < state.programmaticScrollUntil) return;
        state.userScrolling = true;
        if (state.scrollResumeTimer !== null) clearTimeout(state.scrollResumeTimer);
        state.scrollResumeTimer = setTimeout(() => {
          state.userScrolling = false;
        }, USER_SCROLL_HOLD_MS);
      });

      const list = document.createElement("div");
      list.className = "lyricsync-sb-lines";
      const isWordMode = state.syncMode === "word_synced";

      for (let i = 0; i < state.lines.length; i += 1) {
        const line = state.lines[i];
        const p = document.createElement("p");
        const hasWords = isWordMode && Array.isArray(line.words) && line.words.length > 0;
        p.className =
          "lyricsync-sb-line" + (hasWords ? " lyricsync-sb-line--word-synced" : "");
        p.dir = detectTextDirection(line.text);

        const origSpan = document.createElement("span");
        origSpan.className = "lyricsync-sb-line-orig";
        if (hasWords) {
          for (let w = 0; w < line.words.length; w += 1) {
            const span = document.createElement("span");
            span.className = "lyricsync-sb-word";
            span.textContent = line.words[w].text;
            state.wordSpanMap.set(i + ":" + w, span);
            origSpan.appendChild(span);
          }
        } else {
          origSpan.textContent = line.text;
        }
        p.appendChild(origSpan);

        const translatedText = getDisplayTranslation(i, line.text);
        if (translatedText) {
          const trSpan = document.createElement("span");
          trSpan.className = "lyricsync-sb-translation";
          trSpan.dir = detectTextDirection(translatedText);
          trSpan.textContent = translatedText;
          p.appendChild(trSpan);
        }

        p.addEventListener("click", () => {
          if (
            typeof Spicetify !== "undefined" &&
            Spicetify.Player &&
            typeof Spicetify.Player.seek === "function"
          ) {
            const target = Math.max(0, Math.round(line.start_ms - state.offsetMs));
            Spicetify.Player.seek(target);
            state.userScrolling = false;
            setTimeout(updateKaraokeFrame, 30);
          }
        });

        state.lineEls.push(p);
        list.appendChild(p);
      }

      body.appendChild(list);
      state.scrollContainerEl = body;
      card.appendChild(body);

      const providerFooterText = formatSingleProviderFooter();
      if (providerFooterText) {
        const footer = document.createElement("div");
        footer.className = "lyricsync-sb-footer";
        footer.textContent = providerFooterText;
        card.appendChild(footer);
      }

      updateKaraokeFrame();
      return;
    }

    // Static lyrics (plain text) with compact Sync trigger
    if (state.viewKind === "static" && state.staticText) {
      const body = document.createElement("div");
      body.className = "lyricsync-sb-body";
      const list = document.createElement("div");
      list.className = "lyricsync-sb-lines";
      const rows = state.staticText.split(/\r?\n/);
      for (let i = 0; i < rows.length; i += 1) {
        const txt = rows[i];
        if (!txt.trim()) continue;
        const p = document.createElement("p");
        p.className = "lyricsync-sb-static-line";
        p.dir = detectTextDirection(txt);

        const origSpan = document.createElement("span");
        origSpan.className = "lyricsync-sb-line-orig";
        origSpan.textContent = txt;
        p.appendChild(origSpan);

        const translatedText = getDisplayTranslation(i, txt);
        if (translatedText) {
          const trSpan = document.createElement("span");
          trSpan.className = "lyricsync-sb-static-translation";
          trSpan.dir = detectTextDirection(translatedText);
          trSpan.textContent = translatedText;
          p.appendChild(trSpan);
        }

        state.staticLineEls.push({ rowIdx: i, el: p });
        list.appendChild(p);
      }
      body.appendChild(list);
      card.appendChild(body);

      if (!state.jobState && state.agentReady && state.track && !state.track.is_local) {
        const actions = document.createElement("div");
        actions.className = "lyricsync-sb-actions";
        const syncBtn = document.createElement("button");
        syncBtn.type = "button";
        syncBtn.className = "lyricsync-sb-btn lyricsync-sb-btn--primary";
        syncBtn.textContent = "Sync";
        syncBtn.addEventListener("click", () => handleManualSync(false));
        actions.appendChild(syncBtn);
        card.appendChild(actions);
      }

      const staticProviderFooter = formatSingleProviderFooter();
      if (staticProviderFooter) {
        const footer = document.createElement("div");
        footer.className = "lyricsync-sb-footer";
        footer.textContent = staticProviderFooter;
        card.appendChild(footer);
      }
      return;
    }

    // Loading
    if (state.viewKind === "loading") {
      const msg = document.createElement("p");
      msg.className = "lyricsync-sb-msg";
      msg.textContent = "Checking lyrics\u2026";
      card.appendChild(msg);
      return;
    }

    // Soft instrumental state with 1-click override (never dead-end!)
    if (state.viewKind === "instrumental") {
      const row = document.createElement("div");
      row.className = "lyricsync-sb-compact-row";
      const msg = document.createElement("p");
      msg.className = "lyricsync-sb-msg";
      msg.textContent = "Instrumental track";
      row.appendChild(msg);

      const actions = document.createElement("div");
      actions.className = "lyricsync-sb-actions";
      if (state.agentReady && state.track && !state.track.is_local) {
        const overrideBtn = document.createElement("button");
        overrideBtn.type = "button";
        overrideBtn.className = "lyricsync-sb-btn lyricsync-sb-btn--primary";
        overrideBtn.textContent = "Not Instrumental";
        overrideBtn.addEventListener("click", () => handleManualSync(true));
        actions.appendChild(overrideBtn);
      }
      const pasteBtn = document.createElement("button");
      pasteBtn.type = "button";
      pasteBtn.className = "lyricsync-sb-btn";
      pasteBtn.textContent = "Paste";
      pasteBtn.addEventListener("click", () => {
        state.pasteMode = true;
        updateCardVisibilityAndRender();
      });
      actions.appendChild(pasteBtn);
      row.appendChild(actions);
      card.appendChild(row);
      return;
    }

    // Not found / empty — super compact inline prompt (`Syncing...` or `[Sync]` / `[Paste]`)
    if (!state.jobState) {
      const row = document.createElement("div");
      row.className = "lyricsync-sb-compact-row";
      const msg = document.createElement("p");
      msg.className = "lyricsync-sb-msg";
      if (state.errorMessage) {
        msg.textContent = state.errorMessage;
      } else if (state.track && state.track.is_local) {
        msg.textContent = "Open full view to sync local file.";
      } else if (
        state.autoSyncEnabled &&
        !state.autoSkippedReason &&
        state.track &&
        state.track.duration_ms <= MAX_AUTO_SYNC_DURATION_MS &&
        !isOnFullAppRoute()
      ) {
        msg.textContent = "Syncing\u2026";
      } else {
        msg.textContent = "No lyrics yet.";
      }
      row.appendChild(msg);

      const actions = document.createElement("div");
      actions.className = "lyricsync-sb-actions";
      if (state.agentReady && state.track && !state.track.is_local) {
        const syncBtn = document.createElement("button");
        syncBtn.type = "button";
        syncBtn.className = "lyricsync-sb-btn lyricsync-sb-btn--primary";
        syncBtn.textContent = "Sync";
        syncBtn.addEventListener("click", () => handleManualSync(false));
        actions.appendChild(syncBtn);

        const pasteBtn = document.createElement("button");
        pasteBtn.type = "button";
        pasteBtn.className = "lyricsync-sb-btn";
        pasteBtn.textContent = "Paste";
        pasteBtn.addEventListener("click", () => {
          state.pasteMode = true;
          updateCardVisibilityAndRender();
        });
        actions.appendChild(pasteBtn);
      }
      row.appendChild(actions);
      card.appendChild(row);
    }
  }

  // ============================================================================
  // Track Resolve, 2.5s Auto-Sync Debounce & Job Polling
  // ============================================================================

  async function pollPublishStatus(runId, trackUri, attempt) {
    clearPublishPollTimer();
    if (state.runId !== runId || attempt >= 30) return;
    const res = await agentRequest("GET", "/lyrics?uri=" + encodeURIComponent(trackUri), null);
    if (state.runId !== runId || !res.ok || !res.data || !res.data.found) return;
    const nextPub = parsePublishStatus(
      res.data.lrclib_publish_status ||
        (res.data.document && res.data.document.lrclib_publish_status),
      Boolean(res.data.published_to_lrclib)
    );
    state.publishStatus = nextPub;
    updateCardVisibilityAndRender();
    if (nextPub.kind === "publishing") {
      state.publishPollTimer = setTimeout(() => {
        pollPublishStatus(runId, trackUri, attempt + 1);
      }, 1500);
    }
  }

  async function pollJobStatus(runId, jobId, trackObj, trigger) {
    clearPollTimer();
    if (state.runId !== runId) return;

    const res = await agentRequest("GET", "/status?job_id=" + encodeURIComponent(jobId), null);
    if (state.runId !== runId) return;
    if (!res.ok || !res.data || !res.data.status) {
      state.activeJob = null;
      state.jobState = null;
      state.errorMessage = (res && res.error) || "Sync connection lost.";
      updateCardVisibilityAndRender();
      return;
    }

    const payload = res.data;
    const st = payload.status;
    const stName = st.state || "idle";

    if (
      stName === "downloading_model" ||
      stName === "fetching_lyrics" ||
      stName === "fetching_audio" ||
      stName === "aligning_pass1" ||
      stName === "separating_vocals" ||
      stName === "aligning_pass2"
    ) {
      state.jobState = {
        jobId,
        state: stName,
        progressPct: Number(payload.progress_pct) || 10,
        trigger,
      };
      updateCardVisibilityAndRender();
      state.pollTimer = setTimeout(() => pollJobStatus(runId, jobId, trackObj, trigger), STATUS_POLL_INTERVAL_MS);
      return;
    }

    if (stName === "needs_confirmation") {
      state.jobState = null;
      const preview = payload.confirmation_preview;
      state.confirmation = {
        jobId,
        previewLines:
          preview && Array.isArray(preview.preview_lines) ? preview.preview_lines.slice(0, 2) : [],
      };
      updateCardVisibilityAndRender();
      return;
    }

    if (stName === "needs_lyrics_input") {
      state.jobState = null;
      state.confirmation = null;
      state.viewKind = state.staticText ? "static" : "empty";
      state.autoSkippedReason = "lyrics_not_found";
      updateCardVisibilityAndRender();
      return;
    }

    if (stName === "ready") {
      state.activeJob = null;
      state.lastJobId = jobId;
      state.jobState = null;
      state.confirmation = null;
      state.pasteMode = false;
      state.errorMessage = null;

      const doc = payload.document;
      const lines = doc && Array.isArray(doc.lines) ? normalizeSyncedLines(doc.lines, trackObj.duration_ms) : [];
      if (lines.length === 0 && doc && doc.instrumental) {
        state.lines = [];
        state.syncMode = "unsynced";
        state.viewKind = "instrumental";
        updateCardVisibilityAndRender();
        return;
      }

      if (lines.length > 0) {
        const hasWords =
          doc.sync_mode === "word_synced" && lines.some((l) => l.words && l.words.length > 0);
        state.lines = lines;
        state.syncMode = hasWords ? "word_synced" : "line_synced";
        state.offsetMs = Number.isFinite(Number(doc.offset_ms)) ? Math.round(Number(doc.offset_ms)) : 0;
        state.sourceLabel = payload.source_label || doc.source_label || "Local AI";
        state.publishStatus = parsePublishStatus(
          payload.lrclib_publish_status || doc.lrclib_publish_status,
          Boolean(payload.published_to_lrclib)
        );
        state.attribution = doc.attribution || null;
        state.viewKind = "synced";
        state.translations = [];
        state.translationStatus = "idle";
        state.translationReqKey = "";
        updateCardVisibilityAndRender();
        maybeFetchSidebarTranslations(runId);

        if (state.publishStatus.kind === "publishing") {
          state.publishPollTimer = setTimeout(() => {
            pollPublishStatus(runId, trackObj.spotify_uri, 0);
          }, 1500);
        }
        return;
      }

      state.errorMessage = "Sync produced no lines.";
      updateCardVisibilityAndRender();
      return;
    }

    if (stName === "skipped") {
      state.activeJob = null;
      state.jobState = null;
      state.autoSkippedReason = st.reason || "skipped";
      updateCardVisibilityAndRender();
      return;
    }

    if (stName === "error") {
      state.activeJob = null;
      state.jobState = null;
      state.errorMessage = st.message || "Sync failed.";
      updateCardVisibilityAndRender();
      return;
    }

    state.activeJob = null;
    state.jobState = null;
    updateCardVisibilityAndRender();
  }

  async function startSyncJob(runId, trackObj, options) {
    if (state.runId !== runId || !trackObj || trackObj.isNonTrack) return;
    clearDebounceTimer();
    clearPollTimer();

    const trigger = (options && options.trigger) || "manual";
    const ignoreInstrumental = Boolean(options && options.ignoreInstrumental);
    const userLyrics = (options && options.userLyrics) || null;

    state.errorMessage = null;
    state.confirmation = null;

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
      spotify_unsynced_lyrics: state.spotifyUnsyncedText || null,
      resolved_static_lyrics:
        !userLyrics && state.resolvedStatic ? state.resolvedStatic.text : null,
      resolved_static_source:
        !userLyrics && state.resolvedStatic ? state.resolvedStatic.source : null,
      user_lyrics: userLyrics,
      force_pass2: false,
      ignore_instrumental: ignoreInstrumental,
      local_audio_path: null,
      lang_hint: null,
    };

    const res = await agentRequest("POST", "/sync", reqPayload);
    if (state.runId !== runId) return;
    if (!res.ok) {
      state.errorMessage = (res && res.error) || "Could not start sync.";
      updateCardVisibilityAndRender();
      return;
    }
    const data = res.data || {};
    if (data.skipped) {
      state.autoSkippedReason = data.skip_reason || "skipped";
      updateCardVisibilityAndRender();
      return;
    }
    if (data.accepted && data.job_id) {
      state.autoSkippedReason = null;
      state.activeJob = { jobId: data.job_id, trackUri: trackObj.spotify_uri };
      state.lastJobId = data.job_id;
      state.jobState = {
        jobId: data.job_id,
        state: (data.status && data.status.state) || "fetching_lyrics",
        progressPct: 10,
        trigger,
      };
      updateCardVisibilityAndRender();
      pollJobStatus(runId, data.job_id, trackObj, trigger);
    }
  }

  function handleManualSync(ignoreInstrumental) {
    if (!state.track || state.track.isNonTrack) return;
    if (ignoreInstrumental) {
      state.viewKind = "empty";
      state.autoSkippedReason = null;
    }
    startSyncJob(state.runId, state.track, {
      trigger: "manual",
      ignoreInstrumental: Boolean(ignoreInstrumental),
    });
  }

  async function handleConfirmJob() {
    if (!state.confirmation || !state.track) return;
    const runId = state.runId;
    const jobId = state.confirmation.jobId;
    const trackObj = state.track;
    state.confirmation = null;

    const res = await agentRequest("POST", "/confirm", { job_id: jobId, confirmed: true });
    if (state.runId !== runId) return;
    if (!res.ok) {
      state.errorMessage = "Could not confirm lyrics.";
      updateCardVisibilityAndRender();
      return;
    }
    state.activeJob = { jobId, trackUri: trackObj.spotify_uri };
    state.jobState = {
      jobId,
      state: (res.data && res.data.status && res.data.status.state) || "fetching_audio",
      progressPct: Number(res.data && res.data.progress_pct) || 30,
      trigger: "manual",
    };
    updateCardVisibilityAndRender();
    pollJobStatus(runId, jobId, trackObj, "manual");
  }

  async function handleSubmitPastedLyrics() {
    const text = (state.pasteText || "").trim();
    if (!text || !state.track || state.track.isNonTrack) return;
    const runId = state.runId;
    const trackObj = state.track;
    state.pasteMode = false;
    state.staticText = text;
    if (state.viewKind !== "synced") state.viewKind = "static";
    updateCardVisibilityAndRender();

    const existingJobId = (state.activeJob && state.activeJob.jobId) || state.lastJobId;
    if (existingJobId) {
      const confirmRes = await agentRequest("POST", "/confirm", {
        job_id: existingJobId,
        confirmed: true,
        user_lyrics: text,
      });
      if (state.runId !== runId) return;
      if (confirmRes.ok) {
        state.activeJob = { jobId: existingJobId, trackUri: trackObj.spotify_uri };
        state.jobState = {
          jobId: existingJobId,
          state: (confirmRes.data && confirmRes.data.status && confirmRes.data.status.state) || "fetching_audio",
          progressPct: Number(confirmRes.data && confirmRes.data.progress_pct) || 30,
          trigger: "manual",
        };
        updateCardVisibilityAndRender();
        pollJobStatus(runId, existingJobId, trackObj, "manual");
        return;
      }
    }

    startSyncJob(runId, trackObj, {
      trigger: "manual",
      userLyrics: text,
      ignoreInstrumental: true,
    });
  }

  function scheduleAutoSyncDebounce(runId, trackObj, unsyncedText) {
    clearDebounceTimer();
    if (!state.visible || state.runId !== runId) return;
    if (!state.autoSyncEnabled || isOnFullAppRoute()) return;
    if (!trackObj || trackObj.isNonTrack || trackObj.is_local || isLocalUri(trackObj.spotify_uri)) {
      return;
    }
    if (trackObj.duration_ms > MAX_AUTO_SYNC_DURATION_MS) return;

    state.pendingAutoSync = { runId, track: trackObj, unsyncedText };
    if (!isPlayerPlaying()) return;

    state.debounceTimer = setTimeout(() => {
      state.debounceTimer = null;
      if (!state.visible || state.runId !== runId || !state.autoSyncEnabled || isOnFullAppRoute()) {
        return;
      }
      if (!isPlayerPlaying()) {
        state.pendingAutoSync = { runId, track: trackObj, unsyncedText };
        return;
      }
      state.pendingAutoSync = null;
      startSyncJob(runId, trackObj, { trigger: "auto", ignoreInstrumental: false });
    }, AUTO_SYNC_DEBOUNCE_MS);
  }

  async function syncTrackIfNeeded(forceReload) {
    if (!state.visible) return;
    const playerData =
      typeof Spicetify !== "undefined" && Spicetify.Player ? Spicetify.Player.data : null;
    const nextTrack = extractTrackMetadata(playerData);

    if (!nextTrack || nextTrack.isNonTrack) {
      if (state.trackKey !== "") {
        cancelActiveJob(false);
        state.runId += 1;
        state.trackKey = "";
        state.track = null;
        state.viewKind = "hidden";
        state.lines = [];
        restoreReplacedNativeCard();
        updateCardVisibilityAndRender();
      }
      return;
    }

    if (!forceReload && nextTrack.spotify_uri === state.trackKey) {
      updateCardVisibilityAndRender();
      return;
    }

    cancelActiveJob(false);
    restoreReplacedNativeCard();

    const runId = state.runId + 1;
    state.runId = runId;
    state.trackKey = nextTrack.spotify_uri;
    state.track = nextTrack;
    state.viewKind = "loading";
    state.syncMode = "unsynced";
    state.lines = [];
    state.staticText = "";
    state.offsetMs = 0;
    state.sourceKind = null;
    state.sourceLabel = "";
    state.publishStatus = { kind: "not_applicable", reasons: [] };
    state.attribution = null;
    state.spotifySyncedTier = null;
    state.spotifyUnsyncedText = null;
    state.resolvedStatic = null;
    state.autoSkippedReason = null;
    state.errorMessage = null;
    state.jobState = null;
    state.confirmation = null;
    state.pasteMode = false;
    state.pasteText = "";
    state.lastJobId = null;
    state.userScrolling = false;
    state.translations = [];
    state.translationStatus = "idle";
    state.translationReqKey = "";
    state.translationSeq += 1;

    sampleCoverTint(nextTrack.image_url, runId);
    updateCardVisibilityAndRender();

    // 1. Native Spotify color-lyrics via CosmosAsync
    let spotifyRenderedSynced = false;
    let spotifyLyricsPayload = null;
    if (!nextTrack.is_local) {
      const spRes = await fetchSpotifyColorLyrics(nextTrack);
      if (state.runId !== runId) return;

      if (spRes && spRes.kind === "synced" && spRes.lines.length > 0) {
        spotifyRenderedSynced = true;
        state.spotifySyncedTier = spRes.sync_mode;
        state.lines = spRes.lines;
        state.syncMode = spRes.sync_mode;
        state.sourceKind = "spotify";
        state.sourceLabel = "Spotify";
        state.attribution = { provider_name: "Spotify" };
        state.viewKind = "synced";
        spotifyLyricsPayload = {
          sync_type: spRes.sync_type,
          lines: spRes.lines,
          plain_text: spRes.plain || null,
        };
        updateCardVisibilityAndRender();
      } else if (spRes && spRes.kind === "unsynced" && spRes.plain) {
        state.spotifyUnsyncedText = spRes.plain;
        state.resolvedStatic = { text: spRes.plain, source: "spotify_unsynced" };
        state.staticText = spRes.plain;
        state.sourceKind = "spotify_unsynced";
        state.sourceLabel = "Spotify";
        state.viewKind = "static";
        spotifyLyricsPayload = {
          sync_type: "UNSYNCED",
          lines: [],
          plain_text: spRes.plain,
        };
        updateCardVisibilityAndRender();
      }
    }

    // 2. Discover local agent & call POST /resolve
    const disc = await discoverAgentPort(false);
    if (state.runId !== runId) return;

    if (!disc.ok) {
      state.agentReady = false;
      if (!spotifyRenderedSynced && !state.staticText) {
        state.viewKind = "empty";
      }
      updateCardVisibilityAndRender();
      return;
    }

    state.agentReady = true;
    if (disc.health && typeof disc.health.auto_sync_enabled === "boolean") {
      state.autoSyncEnabled = disc.health.auto_sync_enabled;
    }
    const sRes = await agentRequest("GET", "/settings", null);
    if (state.runId !== runId) return;
    if (sRes.ok && sRes.data) {
      if (typeof sRes.data.auto_sync_enabled === "boolean") {
        state.autoSyncEnabled = sRes.data.auto_sync_enabled;
      }
      if (typeof sRes.data.translate_enabled === "boolean") {
        state.translateEnabled = sRes.data.translate_enabled;
      }
      if (
        typeof sRes.data.translate_target_lang === "string" &&
        sRes.data.translate_target_lang.trim()
      ) {
        state.translateTargetLang = sRes.data.translate_target_lang.trim().toLowerCase();
      }
      if (sRes.data.style && typeof sRes.data.style === "object") {
        state.style = normalizeLyricsStyle(sRes.data.style);
        applyCardStyleVars();
      }
    }

    const resolveRes = await agentRequest("POST", "/resolve", {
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
    if (state.runId !== runId) return;

    if (resolveRes.ok && resolveRes.data) {
      const resolved = resolveRes.data;
      const savedOffset = Number.isFinite(Number(resolved.offset_ms))
        ? Math.round(Number(resolved.offset_ms))
        : 0;
      state.offsetMs = savedOffset;
      state.autoSkippedReason = resolved.auto_skipped_reason || null;

      if (resolved.status === "synced" && resolved.document && Array.isArray(resolved.document.lines)) {
        const normLines = normalizeSyncedLines(resolved.document.lines, nextTrack.duration_ms);
        if (normLines.length > 0) {
          const hasWords =
            resolved.document.sync_mode === "word_synced" &&
            normLines.some((l) => l.words && l.words.length > 0);
          const nextMode = hasWords ? "word_synced" : "line_synced";
          const shouldUpgrade =
            !spotifyRenderedSynced ||
            Boolean(resolved.from_local_cache) ||
            (nextMode === "word_synced" && state.spotifySyncedTier !== "word_synced") ||
            (resolved.provider && resolved.provider !== "spotify");

          if (shouldUpgrade) {
            state.lines = normLines;
            state.syncMode = nextMode;
            state.sourceKind = resolved.from_local_cache
              ? "local_cache"
              : resolved.provider || "external";
            state.sourceLabel =
              resolved.source_label ||
              resolved.document.source_label ||
              (resolved.from_local_cache ? "Local AI" : "Synced");
            state.publishStatus = parsePublishStatus(
              resolved.lrclib_publish_status || resolved.document.lrclib_publish_status,
              Boolean(resolved.published_to_lrclib)
            );
            state.attribution = resolved.document.attribution || null;
            state.viewKind = "synced";
            if (state.publishStatus.kind === "publishing") {
              state.publishPollTimer = setTimeout(() => {
                pollPublishStatus(runId, nextTrack.spotify_uri, 0);
              }, 1500);
            }
          }
          updateCardVisibilityAndRender();
          maybeFetchSidebarTranslations(runId);
          return;
        }
      }

      if (spotifyRenderedSynced) {
        updateCardVisibilityAndRender();
        maybeFetchSidebarTranslations(runId);
        return;
      }

      if (resolved.status === "static" && resolved.document && resolved.document.plain) {
        const plain = String(resolved.document.plain).trim();
        if (plain) {
          state.resolvedStatic = { text: plain, source: resolved.document.source || null };
          state.staticText = plain;
          state.sourceLabel = resolved.source_label || resolved.document.source_label || "Plain";
          state.viewKind = "static";
        }
      } else if (resolved.status === "instrumental" || resolved.instrumental === true) {
        state.viewKind = "instrumental";
        updateCardVisibilityAndRender();
        return;
      } else if (!state.staticText) {
        state.viewKind = "empty";
      }
    }

    updateCardVisibilityAndRender();
    if (state.viewKind === "static" && state.staticText) {
      maybeFetchSidebarTranslations(runId);
    }

    // 3. Schedule 2.5s auto-sync if visible, Auto-Sync ON, not skipped, and not on full /lyricsync
    if (
      !spotifyRenderedSynced &&
      !nextTrack.is_local &&
      !state.autoSkippedReason &&
      state.autoSyncEnabled &&
      !isOnFullAppRoute()
    ) {
      scheduleAutoSyncDebounce(runId, nextTrack, state.spotifyUnsyncedText);
    }
  }

  // ============================================================================
  // Bootstrap: Scoped MutationObserver strictly on `.Root__right-sidebar`
  // ============================================================================

  function attachRightSidebarObserver(sidebar) {
    if (state.sidebarObserver) {
      state.sidebarObserver.disconnect();
      state.sidebarObserver = null;
    }
    if (state.sidebarResizeObserver) {
      state.sidebarResizeObserver.disconnect();
      state.sidebarResizeObserver = null;
    }
    state.sidebarEl = sidebar;

    const observer = new MutationObserver((mutations) => {
      for (let i = 0; i < mutations.length; i += 1) {
        const target = mutations[i].target;
        if (state.cardEl && (target === state.cardEl || state.cardEl.contains(target))) {
          continue;
        }
        scheduleReconcile();
        break;
      }
    });

    observer.observe(sidebar, { childList: true, subtree: true });
    state.sidebarObserver = observer;

    if (typeof ResizeObserver === "function") {
      const ro = new ResizeObserver(() => {
        updateSidebarExpandedHeight();
        scheduleReconcile();
      });
      ro.observe(sidebar);
      state.sidebarResizeObserver = ro;
    }

    scheduleReconcile();
  }

  function ensureSidebarAttached() {
    if (state.sidebarEl && document.contains(state.sidebarEl)) {
      return true;
    }
    const sidebar = document.querySelector(".Root__right-sidebar");
    if (sidebar) {
      attachRightSidebarObserver(sidebar);
      return true;
    }
    return false;
  }

  function bootstrap() {
    if (
      typeof Spicetify === "undefined" ||
      !Spicetify.Player ||
      !Spicetify.Platform ||
      !Spicetify.Platform.History
    ) {
      setTimeout(bootstrap, 250);
      return;
    }

    injectStyles();

    // Load persisted style & translation settings early so native fullscreen/cinema lyrics
    // also inherit the user's typography even before the right sidebar is opened.
    discoverAgentPort(false).then((disc) => {
      if (!disc || !disc.ok) return;
      state.agentReady = true;
      agentRequest("GET", "/settings", null).then((sRes) => {
        if (!sRes || !sRes.ok || !sRes.data) return;
        if (typeof sRes.data.auto_sync_enabled === "boolean") {
          state.autoSyncEnabled = sRes.data.auto_sync_enabled;
        }
        if (typeof sRes.data.translate_enabled === "boolean") {
          state.translateEnabled = sRes.data.translate_enabled;
        }
        if (
          typeof sRes.data.translate_target_lang === "string" &&
          sRes.data.translate_target_lang.trim()
        ) {
          state.translateTargetLang = sRes.data.translate_target_lang.trim().toLowerCase();
        }
        if (sRes.data.style && typeof sRes.data.style === "object") {
          state.style = normalizeLyricsStyle(sRes.data.style);
          applyCardStyleVars();
        }
      });
    });

    if (!ensureSidebarAttached()) {
      let tries = 0;
      const timer = setInterval(() => {
        tries += 1;
        if (ensureSidebarAttached() || tries >= 120) {
          clearInterval(timer);
        }
      }, 500);
    }

    if (typeof Spicetify.Player.addEventListener === "function") {
      Spicetify.Player.addEventListener("songchange", () => {
        ensureSidebarAttached();
        syncTrackIfNeeded(false);
      });
      Spicetify.Player.addEventListener("onplaypause", () => {
        updateKaraokeFrame();
        const pending = state.pendingAutoSync;
        if (!pending || pending.runId !== state.runId) return;
        if (!isPlayerPlaying()) {
          if (state.debounceTimer !== null) {
            clearTimeout(state.debounceTimer);
            state.debounceTimer = null;
          }
        } else if (state.debounceTimer === null && state.autoSyncEnabled && state.visible) {
          scheduleAutoSyncDebounce(pending.runId, pending.track, pending.unsyncedText);
        }
      });
    }

    if (typeof Spicetify.Platform.History.listen === "function") {
      Spicetify.Platform.History.listen(() => {
        ensureSidebarAttached();
        // Re-check cached lyrics / offsets cleanly when navigating back from `/lyricsync`
        if (state.visible && !isOnFullAppRoute()) {
          syncTrackIfNeeded(true);
        }
      });
    }

    if (typeof window !== "undefined" && typeof window.addEventListener === "function") {
      window.addEventListener(SETTINGS_SYNC_EVENT, (ev) => {
        const data = ev && ev.detail;
        if (!data || typeof data !== "object" || data._source === "sidebar") return;
        const prevEnabled = state.translateEnabled;
        const prevLang = state.translateTargetLang;
        if (typeof data.auto_sync_enabled === "boolean") {
          state.autoSyncEnabled = data.auto_sync_enabled;
        }
        if (typeof data.translate_enabled === "boolean") {
          state.translateEnabled = data.translate_enabled;
        }
        if (
          typeof data.translate_target_lang === "string" &&
          data.translate_target_lang.trim()
        ) {
          state.translateTargetLang = data.translate_target_lang.trim().toLowerCase();
        }
        if (data.style && typeof data.style === "object") {
          state.style = normalizeLyricsStyle(data.style);
          applyCardStyleVars();
        }
        const keyNowReady =
          state.translateEnabled &&
          data.has_groq_key === true &&
          state.translationStatus !== "ok" &&
          state.translationStatus !== "same_language";
        if (
          state.translateEnabled !== prevEnabled ||
          state.translateTargetLang !== prevLang ||
          keyNowReady
        ) {
          state.translations = [];
          state.translationStatus = "idle";
          state.translationReqKey = "";
          state.translationSeq += 1;
          if (state.translateEnabled) {
            maybeFetchSidebarTranslations(state.runId);
          } else {
            updateCardVisibilityAndRender();
          }
        }
      });
    }
  }

  bootstrap();
})();
