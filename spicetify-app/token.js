// LyricSync isolated authentication token template.
// Overwritten by `lyricsync-setup` during installation with the per-user
// 256-bit hex secret from `%LOCALAPPDATA%\LyricSync\auth.key`.
//
// Security invariant:
// - Bundled strictly inside the Spicetify Custom App scope via `manifest.json` "subfiles".
// - Never attach or copy this secret onto global `window`, `globalThis`, or DOM storage.

function getLyricSyncToken() {
  return "__LYRICSYNC_TOKEN_PLACEHOLDER__";
}
