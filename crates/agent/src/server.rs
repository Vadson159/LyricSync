//! Secure loopback-only HTTP server (`127.0.0.1:47821..=47825`) for the Spotify Custom App.
//!
//! Security boundary enforced on EVERY request before dispatch:
//! 1. Strict `Host` validation (`127.0.0.1` or `127.0.0.1:<port>`, DNS-rebinding defense).
//! 2. Strict `Origin` validation: if `Origin` header is present, REJECT with `403 Forbidden`
//!    unless it equals `https://xpui.app.spotify.com` (absent `Origin` is allowed for non-browser
//!    clients while `X-LyricSync-Token` is mandatory).
//! 3. Strict CORS / Private Network Access `OPTIONS` preflight: allowed ONLY for the exact
//!    `https://xpui.app.spotify.com` origin (returns `204 No Content` with zero side effects).
//! 4. Constant-time `X-LyricSync-Token` authentication against the persistent 256-bit secret in
//!    `%LOCALAPPDATA%\LyricSync\auth.key` (`401 Unauthorized` on missing/mismatched token).

use std::collections::HashMap;
use std::convert::Infallible;
use std::fs;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_METHOD, CACHE_CONTROL, CONTENT_TYPE, HOST,
    HeaderName, HeaderValue, ORIGIN, VARY,
};
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use lyricsync_core::{
    LOOPBACK_HOST, LrclibError, LrclibPublishStatus, LyricsDocument, LyricsSource,
    NewTranslationCacheEntry, PORT_RANGE, SyncMode, TOKEN_HEADER, TrackMetadata,
    UpdateAvailableInfo, UpdateStatus, compute_lines_hash,
};
use lyricsync_text::{
    GroqTranslator, SpotifyLyricsInput, TranslateConfig, TranslateOutcome,
    is_already_target_language, normalize_target_lang,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::sync::watch;

use crate::diag::DiagnosticBuffer;
use crate::orchestrator::{
    CancelRequest, ConfirmRequest, OrchestratorError, ResolveRequest, SyncOrchestrator,
    SyncRequest, SyncTrigger, derive_source_label, reconstruct_document_from_cache,
};
use crate::settings::{AgentSettings, AgentStorage, SettingsPatch, SettingsResponse};
use crate::updater::UpdateManager;
use crate::win_util::random_hex;

/// Only `Origin` header value permitted when `Origin` is present on a request.
pub const ALLOWED_SPOTIFY_ORIGIN: &str = "https://xpui.app.spotify.com";

/// Hard maximum JSON request body size accepted by the local loopback server (1 MiB).
pub const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;

/// Errors returned while binding the local loopback server or loading `auth.key`.
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("no free loopback port available in {start}..={end}")]
    NoFreePort { start: u16, end: u16 },

    #[error("failed to bind loopback listener on {addr}: {source}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: io::Error,
    },

    #[error("failed to load or create auth key at {path}: {source}")]
    AuthKeyIo {
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("auth key at {0} is empty or invalid")]
    InvalidAuthKey(PathBuf),
}

/// Callback invoked whenever `POST /settings` persists a settings change (e.g. refreshes tray menu).
pub type SettingsChangedCallback = Arc<dyn Fn(&AgentSettings) + Send + Sync>;

/// Deduplication key `(spotify_uri, target_lang, lines_hash)` for in-flight `POST /translate` calls.
type TranslationDedupKey = (String, String, String);

/// Shared map deduplicating concurrent translation requests for identical tracks & languages.
pub type InflightTranslations =
    Arc<tokio::sync::Mutex<HashMap<TranslationDedupKey, watch::Receiver<Option<TranslateHttpResponse>>>>>;

/// Shared state passed to every HTTP request handler.
pub struct ServerState {
    pub auth_token: String,
    pub port: u16,
    pub storage: Arc<Mutex<AgentStorage>>,
    pub orchestrator: Arc<SyncOrchestrator>,
    pub updater: Arc<UpdateManager>,
    pub diag: Arc<DiagnosticBuffer>,
    pub on_settings_changed: Mutex<Option<SettingsChangedCallback>>,
    pub inflight_translations: InflightTranslations,
}

impl ServerState {
    /// Registers a listener notified whenever `POST /settings` updates SQLite settings.
    pub fn set_settings_changed_callback(&self, cb: SettingsChangedCallback) {
        let mut guard = self
            .on_settings_changed
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some(cb);
    }
}

/// Bound local loopback HTTP listener ready to serve requests.
pub struct BoundLoopbackServer {
    listener: TcpListener,
    addr: SocketAddr,
}

impl BoundLoopbackServer {
    /// Binds strictly to `127.0.0.1` on the first free port in `47821..=47825`.
    pub async fn bind_default_range() -> Result<Self, ServerError> {
        Self::bind_port_range(*PORT_RANGE.start(), *PORT_RANGE.end()).await
    }

    /// Binds strictly to `127.0.0.1` on the first free port in `start..=end`.
    pub async fn bind_port_range(start: u16, end: u16) -> Result<Self, ServerError> {
        for port in start..=end {
            let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port);
            match TcpListener::bind(addr).await {
                Ok(listener) => {
                    let local_addr = listener.local_addr().map_err(|source| ServerError::Bind {
                        addr,
                        source,
                    })?;
                    return Ok(Self {
                        listener,
                        addr: local_addr,
                    });
                }
                Err(_) => continue,
            }
        }
        Err(ServerError::NoFreePort { start, end })
    }

    /// Binds strictly to `127.0.0.1:0` (OS-assigned ephemeral port, ideal for isolated tests).
    pub async fn bind_ephemeral() -> Result<Self, ServerError> {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|source| ServerError::Bind { addr, source })?;
        let local_addr = listener
            .local_addr()
            .map_err(|source| ServerError::Bind { addr, source })?;
        Ok(Self {
            listener,
            addr: local_addr,
        })
    }

    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    #[must_use]
    pub const fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Runs the HTTP/1.1 accept loop until `shutdown_rx` signals `true`.
    pub async fn serve(
        self,
        state: Arc<ServerState>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        state.diag.info(
            "http",
            format!("Listening strictly on http://{LOOPBACK_HOST}:{}", self.addr.port()),
        );

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                accepted = self.listener.accept() => {
                    let Ok((stream, _peer)) = accepted else {
                        continue;
                    };
                    let io = TokioIo::new(stream);
                    let st = Arc::clone(&state);
                    tokio::spawn(async move {
                        let svc = service_fn(move |req| {
                            let st = Arc::clone(&st);
                            async move { Ok::<_, Infallible>(handle_request(req, st).await) }
                        });
                        let _ = http1::Builder::new()
                            .keep_alive(true)
                            .serve_connection(io, svc)
                            .await;
                    });
                }
            }
        }

        state.diag.info("http", "Loopback HTTP server stopped");
    }
}

/// Loads the persistent 256-bit authentication token from `%LOCALAPPDATA%\LyricSync\auth.key`,
/// generating a fresh CSPRNG 256-bit hex key if the file does not yet exist.
pub fn load_or_create_auth_token(path: &Path) -> Result<String, ServerError> {
    if path.is_file() {
        let raw = fs::read_to_string(path).map_err(|source| ServerError::AuthKeyIo {
            path: path.to_path_buf(),
            source,
        })?;
        let token = raw.trim().to_owned();
        if token.len() < 32 {
            return Err(ServerError::InvalidAuthKey(path.to_path_buf()));
        }
        return Ok(token);
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source| ServerError::AuthKeyIo {
            path: parent.to_path_buf(),
            source,
        })?;
    }

    let token = random_hex(32).map_err(|e| ServerError::AuthKeyIo {
        path: path.to_path_buf(),
        source: io::Error::other(e.to_string()),
    })?;
    fs::write(path, format!("{token}\n")).map_err(|source| ServerError::AuthKeyIo {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(token)
}

/// Constant-time byte-slice comparison preventing timing side-channels on `X-LyricSync-Token`.
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ============================================================================
// HTTP Response DTOs & Flexible Deserializers
// ============================================================================

#[derive(Debug, Serialize, Deserialize)]
pub struct HealthResponse {
    pub ok: bool,
    pub version: String,
    pub port: u16,
    pub cache_size_bytes: u64,
    pub auto_sync_enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_available: Option<UpdateAvailableInfo>,
    #[serde(default)]
    pub update_status: UpdateStatus,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LyricsLookupResponse {
    pub found: bool,
    pub spotify_uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sync_mode: Option<SyncMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lyricsfile_yaml: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lrc_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document: Option<LyricsDocument>,
    pub offset_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_label: Option<String>,
    pub published_to_lrclib: bool,
    #[serde(default)]
    pub lrclib_publish_status: LrclibPublishStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_skipped_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct OffsetRequest {
    #[serde(alias = "uri")]
    spotify_uri: String,
    offset_ms: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OffsetResponse {
    pub ok: bool,
    pub spotify_uri: String,
    pub offset_ms: i64,
}

#[derive(Debug, Deserialize)]
struct PublishRequest {
    #[serde(alias = "uri")]
    spotify_uri: String,
    #[serde(default)]
    job_id: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PublishResponse {
    pub ok: bool,
    pub published: bool,
    pub publish_token: String,
    pub pow_elapsed_ms: u64,
}

/// Request payload accepted by `POST /translate`.
#[derive(Debug, Deserialize)]
struct TranslateHttpRequest {
    #[serde(alias = "uri")]
    spotify_uri: String,
    lines: Vec<String>,
    #[serde(default)]
    target_lang: Option<String>,
    #[serde(default)]
    force_refresh: Option<bool>,
}

/// Response payload returned by `POST /translate`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TranslateHttpResponse {
    pub status: String,
    pub translations: Vec<String>,
    pub cached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_lang: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_used: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Accepts either nested `{ trigger, track: { ... }, ... }` OR flat `{ trigger, spotify_uri, ... }`.
#[derive(Debug, Deserialize)]
struct FlexibleSyncRequest {
    #[serde(default)]
    trigger: SyncTrigger,
    #[serde(default)]
    track: Option<TrackMetadata>,
    #[serde(default)]
    spotify_uri: Option<String>,
    #[serde(default)]
    track_name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    album_name: Option<String>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    is_local: Option<bool>,
    #[serde(default, alias = "unsynced_lyrics")]
    spotify_unsynced_lyrics: Option<String>,
    #[serde(default)]
    resolved_static_lyrics: Option<String>,
    #[serde(default)]
    resolved_static_source: Option<LyricsSource>,
    #[serde(default)]
    user_lyrics: Option<String>,
    #[serde(default)]
    force_pass2: bool,
    #[serde(default)]
    ignore_instrumental: bool,
    #[serde(default)]
    local_audio_path: Option<PathBuf>,
    #[serde(default)]
    lang_hint: Option<String>,
}

impl FlexibleSyncRequest {
    fn into_sync_request(self) -> Result<SyncRequest, String> {
        let track = match self.track {
            Some(t) => t,
            None => {
                let spotify_uri = self
                    .spotify_uri
                    .ok_or_else(|| "missing `track` or `spotify_uri` field".to_owned())?;
                TrackMetadata {
                    spotify_uri,
                    track_name: self.track_name.unwrap_or_default(),
                    artist_name: self.artist_name.unwrap_or_default(),
                    album_name: self.album_name.unwrap_or_default(),
                    duration_ms: self.duration_ms.unwrap_or(0),
                    is_local: self.is_local.unwrap_or(false),
                }
            }
        };

        Ok(SyncRequest {
            trigger: self.trigger,
            track,
            spotify_unsynced_lyrics: self.spotify_unsynced_lyrics,
            resolved_static_lyrics: self.resolved_static_lyrics,
            resolved_static_source: self.resolved_static_source,
            user_lyrics: self.user_lyrics,
            force_pass2: self.force_pass2,
            ignore_instrumental: self.ignore_instrumental,
            local_audio_path: self.local_audio_path,
            lang_hint: self.lang_hint,
        })
    }
}

/// Accepts either nested `{ track: { ... }, isrc, spotify_lyrics }` OR flat track fields for `POST /resolve`.
#[derive(Debug, Deserialize)]
struct FlexibleResolveRequest {
    #[serde(default)]
    track: Option<TrackMetadata>,
    #[serde(default)]
    spotify_uri: Option<String>,
    #[serde(default)]
    track_name: Option<String>,
    #[serde(default)]
    artist_name: Option<String>,
    #[serde(default)]
    album_name: Option<String>,
    #[serde(default)]
    duration_ms: Option<u64>,
    #[serde(default)]
    is_local: Option<bool>,
    #[serde(default)]
    isrc: Option<String>,
    #[serde(default)]
    spotify_lyrics: Option<SpotifyLyricsInput>,
}

impl FlexibleResolveRequest {
    fn into_resolve_request(self) -> Result<ResolveRequest, String> {
        let track = match self.track {
            Some(t) => t,
            None => {
                let spotify_uri = self
                    .spotify_uri
                    .ok_or_else(|| "missing `track` or `spotify_uri` field".to_owned())?;
                TrackMetadata {
                    spotify_uri,
                    track_name: self.track_name.unwrap_or_default(),
                    artist_name: self.artist_name.unwrap_or_default(),
                    album_name: self.album_name.unwrap_or_default(),
                    duration_ms: self.duration_ms.unwrap_or(0),
                    is_local: self.is_local.unwrap_or(false),
                }
            }
        };

        Ok(ResolveRequest {
            track,
            isrc: self.isrc,
            spotify_lyrics: self.spotify_lyrics,
        })
    }
}

// ============================================================================
// Security Middleware & Request Dispatcher
// ============================================================================

async fn handle_request(req: Request<Incoming>, state: Arc<ServerState>) -> Response<Full<Bytes>> {
    // 1. Strict `Host` check (DNS-rebinding defense).
    if let Some(host_val) = req.headers().get(HOST) {
        let Ok(host_str) = host_val.to_str() else {
            return error_response(StatusCode::FORBIDDEN, "invalid Host header");
        };
        if !is_allowed_loopback_host(host_str, state.port) {
            state
                .diag
                .warn("security", format!("Rejected foreign Host header: {host_str:?}"));
            return error_response(StatusCode::FORBIDDEN, "forbidden Host header");
        }
    }

    // 2. Strict `Origin` check: if present, MUST equal `https://xpui.app.spotify.com`.
    // Absent `Origin` is permitted for non-browser clients while `X-LyricSync-Token` is mandatory.
    let mut verified_origin = false;
    if let Some(origin_val) = req.headers().get(ORIGIN) {
        let Ok(origin_str) = origin_val.to_str() else {
            return error_response(StatusCode::FORBIDDEN, "invalid Origin header");
        };
        if origin_str != ALLOWED_SPOTIFY_ORIGIN {
            state.diag.warn(
                "security",
                format!("Rejected untrusted Origin header: {origin_str:?}"),
            );
            return error_response(StatusCode::FORBIDDEN, "forbidden Origin header");
        }
        verified_origin = true;
    }

    // 3. Strict CORS / Private Network Access preflight (`OPTIONS`) exclusively for Spotify's
    // `https://xpui.app.spotify.com` origin. Browsers omit custom headers (`X-LyricSync-Token`)
    // on preflight requests; no data is returned and no state is mutated here.
    if req.method() == Method::OPTIONS {
        return handle_cors_preflight(&req, verified_origin, &state);
    }

    // 4. Mandatory constant-time `X-LyricSync-Token` header verification on EVERY route.
    let token_valid = req
        .headers()
        .get(TOKEN_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), state.auth_token.as_bytes()));

    if !token_valid {
        let mut resp = error_response(
            StatusCode::UNAUTHORIZED,
            "missing or invalid X-LyricSync-Token",
        );
        if verified_origin {
            attach_spotify_cors_headers(&mut resp);
        }
        return resp;
    }

    let method = req.method().clone();
    let path = req.uri().path().to_owned();
    let query = req.uri().query().map(ToOwned::to_owned);

    let mut resp = match (method, path.as_str()) {
        (Method::GET, "/health") => handle_health(&state),
        (Method::GET, "/settings") => handle_get_settings(&state),
        (Method::POST, "/settings") => handle_post_settings(req, &state).await,
        (Method::GET, "/lyrics") => handle_get_lyrics(query.as_deref(), &state),
        (Method::POST, "/resolve") => handle_post_resolve(req, &state).await,
        (Method::POST, "/sync") => handle_post_sync(req, &state).await,
        (Method::GET, "/status") => handle_get_status(query.as_deref(), &state),
        (Method::POST, "/confirm") => handle_post_confirm(req, &state).await,
        (Method::POST, "/offset") => handle_post_offset(req, &state).await,
        (Method::POST, "/publish") => handle_post_publish(req, &state).await,
        (Method::POST, "/cancel") => handle_post_cancel(req, &state).await,
        (Method::POST, "/translate") => handle_post_translate(req, &state).await,
        (Method::GET, "/update") => handle_get_update(&state),
        (Method::POST, "/update/check") => handle_post_update_check(&state).await,
        (Method::POST, "/update/install") => handle_post_update_install(&state),
        _ => error_response(StatusCode::NOT_FOUND, "unknown endpoint"),
    };

    if verified_origin {
        attach_spotify_cors_headers(&mut resp);
    }

    resp
}

fn handle_cors_preflight(
    req: &Request<Incoming>,
    verified_origin: bool,
    state: &ServerState,
) -> Response<Full<Bytes>> {
    if !verified_origin {
        state
            .diag
            .warn("security", "Rejected CORS preflight without trusted Spotify Origin");
        return error_response(StatusCode::FORBIDDEN, "forbidden CORS preflight origin");
    }

    if let Some(req_method_val) = req.headers().get(ACCESS_CONTROL_REQUEST_METHOD) {
        let Ok(req_method) = req_method_val.to_str() else {
            return error_response(StatusCode::FORBIDDEN, "invalid Access-Control-Request-Method");
        };
        let normalized = req_method.trim();
        if !normalized.eq_ignore_ascii_case("GET")
            && !normalized.eq_ignore_ascii_case("POST")
            && !normalized.eq_ignore_ascii_case("OPTIONS")
        {
            return error_response(StatusCode::FORBIDDEN, "forbidden CORS preflight method");
        }
    }

    Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(ACCESS_CONTROL_ALLOW_ORIGIN, ALLOWED_SPOTIFY_ORIGIN)
        .header(ACCESS_CONTROL_ALLOW_METHODS, "GET, POST, OPTIONS")
        .header(
            ACCESS_CONTROL_ALLOW_HEADERS,
            "Content-Type, X-LyricSync-Token, Accept",
        )
        .header(
            HeaderName::from_static("access-control-allow-private-network"),
            HeaderValue::from_static("true"),
        )
        .header(ACCESS_CONTROL_MAX_AGE, "600")
        .header(
            VARY,
            "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network",
        )
        .header(CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .body(Full::new(Bytes::new()))
        .expect("valid CORS preflight response")
}

fn attach_spotify_cors_headers(resp: &mut Response<Full<Bytes>>) {
    let headers = resp.headers_mut();
    headers.insert(
        ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static(ALLOWED_SPOTIFY_ORIGIN),
    );
    headers.insert(
        HeaderName::from_static("access-control-allow-private-network"),
        HeaderValue::from_static("true"),
    );
    headers.insert(VARY, HeaderValue::from_static("Origin"));
}

fn is_allowed_loopback_host(host: &str, bound_port: u16) -> bool {
    let trimmed = host.trim();
    if trimmed == LOOPBACK_HOST {
        return true;
    }
    if let Some((ip, port_str)) = trimmed.split_once(':') {
        return ip == LOOPBACK_HOST && port_str.parse::<u16>().ok() == Some(bound_port);
    }
    false
}

fn handle_health(state: &ServerState) -> Response<Full<Bytes>> {
    let (cache_size_bytes, auto_sync_enabled) = {
        let storage = state.storage.lock().unwrap_or_else(|e| e.into_inner());
        let size = storage.total_lyrics_cache_bytes().unwrap_or(0);
        let enabled = storage
            .load_settings()
            .map(|s| s.auto_sync_enabled)
            .unwrap_or(true);
        (size, enabled)
    };
    let (update_available, update_status) = state.updater.health_snapshot();

    json_response(
        StatusCode::OK,
        &HealthResponse {
            ok: true,
            version: env!("CARGO_PKG_VERSION").to_owned(),
            port: state.port,
            cache_size_bytes,
            auto_sync_enabled,
            update_available,
            update_status,
        },
    )
}

fn handle_get_update(state: &ServerState) -> Response<Full<Bytes>> {
    json_response(StatusCode::OK, &state.updater.state_response())
}

async fn handle_post_update_check(state: &ServerState) -> Response<Full<Bytes>> {
    let _ = state.updater.check_for_update(true).await;
    json_response(StatusCode::OK, &state.updater.state_response())
}

fn handle_post_update_install(state: &ServerState) -> Response<Full<Bytes>> {
    let resp = state.updater.trigger_update_async();
    json_response(StatusCode::OK, &resp)
}

fn handle_get_settings(state: &ServerState) -> Response<Full<Bytes>> {
    let storage = state.storage.lock().unwrap_or_else(|e| e.into_inner());
    match storage.load_settings() {
        Ok(settings) => json_response(StatusCode::OK, &SettingsResponse::from(&settings)),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn handle_post_settings(
    req: Request<Incoming>,
    state: &ServerState,
) -> Response<Full<Bytes>> {
    let patch: SettingsPatch = match read_json_body(req).await {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let updated = {
        let storage = state.storage.lock().unwrap_or_else(|e| e.into_inner());
        match storage.apply_settings_patch(&patch) {
            Ok(s) => s,
            Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        }
    };

    let cb = state
        .on_settings_changed
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(cb) = cb {
        cb(&updated);
    }

    let public_view = SettingsResponse::from(&updated);
    state.diag.info(
        "settings",
        format!(
            "Updated settings: auto_sync={}, model={:?}, auto_publish={}, translate={}, lang={}, has_groq_key={}",
            updated.auto_sync_enabled,
            updated.model_variant,
            updated.auto_publish_enabled,
            updated.translate_enabled,
            updated.translate_target_lang,
            public_view.has_groq_key
        ),
    );

    json_response(StatusCode::OK, &public_view)
}

fn handle_get_lyrics(query: Option<&str>, state: &ServerState) -> Response<Full<Bytes>> {
    let Some(uri) = get_query_param(query, "uri").filter(|s| !s.trim().is_empty()) else {
        return error_response(StatusCode::BAD_REQUEST, "missing required query parameter `uri`");
    };

    let auto_skipped_reason = state
        .orchestrator
        .negative_cache_reason(&uri)
        .map(|r| r.as_str().to_owned());

    let (cached, offset_ms) = {
        let storage = state.storage.lock().unwrap_or_else(|e| e.into_inner());
        let cached = match storage.get_lyrics(&uri) {
            Ok(c) => c,
            Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        };
        let offset = storage.get_track_offset(&uri).ok().flatten().unwrap_or(0);
        (cached, offset)
    };

    match cached {
        Some(row) => {
            let reconstructed = reconstruct_document_from_cache(
                &uri,
                &row.lyricsfile_yaml,
                row.sync_mode,
                offset_ms,
            )
            .ok()
            .filter(|doc| !doc.lines.is_empty());

            if let Some(mut document) = reconstructed {
                let source_label = document
                    .source_label
                    .clone()
                    .unwrap_or_else(|| derive_source_label(document.attribution.as_ref()));
                let publish_status = state
                    .orchestrator
                    .effective_publish_status(&uri, &document, row.published_to_lrclib);
                document.source_label = Some(source_label.clone());
                document.lrclib_publish_status = publish_status.clone();
                let sync_mode = document.effective_sync_mode();
                json_response(
                    StatusCode::OK,
                    &LyricsLookupResponse {
                        found: true,
                        spotify_uri: uri,
                        sync_mode: Some(sync_mode),
                        lyricsfile_yaml: Some(row.lyricsfile_yaml),
                        lrc_text: Some(row.lrc_text),
                        document: Some(document),
                        offset_ms,
                        source_label: Some(source_label),
                        published_to_lrclib: publish_status.is_published(),
                        lrclib_publish_status: publish_status,
                        auto_skipped_reason,
                    },
                )
            } else {
                // Self-heal empty/poisoned cached entry instead of returning empty lines as synced.
                {
                    let storage = state.storage.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = storage.delete_lyrics(&uri);
                }
                json_response(
                    StatusCode::OK,
                    &LyricsLookupResponse {
                        found: false,
                        spotify_uri: uri,
                        sync_mode: None,
                        lyricsfile_yaml: None,
                        lrc_text: None,
                        document: None,
                        offset_ms,
                        source_label: None,
                        published_to_lrclib: false,
                        lrclib_publish_status: LrclibPublishStatus::NotApplicable,
                        auto_skipped_reason,
                    },
                )
            }
        }
        None => json_response(
            StatusCode::OK,
            &LyricsLookupResponse {
                found: false,
                spotify_uri: uri,
                sync_mode: None,
                lyricsfile_yaml: None,
                lrc_text: None,
                document: None,
                offset_ms,
                source_label: None,
                published_to_lrclib: false,
                lrclib_publish_status: LrclibPublishStatus::NotApplicable,
                auto_skipped_reason,
            },
        ),
    }
}

async fn handle_post_resolve(
    req: Request<Incoming>,
    state: &ServerState,
) -> Response<Full<Bytes>> {
    let flex: FlexibleResolveRequest = match read_json_body(req).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let resolve_req = match flex.into_resolve_request() {
        Ok(r) => r,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, &msg),
    };

    match state.orchestrator.resolve_lyrics(resolve_req).await {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(OrchestratorError::InvalidTrackUri(uri)) => {
            error_response(StatusCode::BAD_REQUEST, &format!("invalid Spotify URI: {uri}"))
        }
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn handle_post_sync(req: Request<Incoming>, state: &ServerState) -> Response<Full<Bytes>> {
    let flex: FlexibleSyncRequest = match read_json_body(req).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let sync_req = match flex.into_sync_request() {
        Ok(r) => r,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, &msg),
    };

    match state.orchestrator.start_sync(sync_req) {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(OrchestratorError::InvalidTrackUri(uri)) => {
            error_response(StatusCode::BAD_REQUEST, &format!("invalid Spotify URI: {uri}"))
        }
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

fn handle_get_status(query: Option<&str>, state: &ServerState) -> Response<Full<Bytes>> {
    let job_id = get_query_param(query, "job_id").filter(|s| !s.trim().is_empty());
    let resp = state.orchestrator.get_status(job_id.as_deref());
    json_response(StatusCode::OK, &resp)
}

async fn handle_post_confirm(req: Request<Incoming>, state: &ServerState) -> Response<Full<Bytes>> {
    let confirm_req: ConfirmRequest = match read_json_body(req).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    match state.orchestrator.confirm_job(confirm_req) {
        Ok(resp) => json_response(StatusCode::OK, &resp),
        Err(OrchestratorError::JobNotFound(id)) => {
            error_response(StatusCode::NOT_FOUND, &format!("job not found: {id}"))
        }
        Err(OrchestratorError::JobNotAwaitingInput(id)) => error_response(
            StatusCode::CONFLICT,
            &format!("job {id} is not awaiting confirmation or lyrics input"),
        ),
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn handle_post_offset(req: Request<Incoming>, state: &ServerState) -> Response<Full<Bytes>> {
    let body: OffsetRequest = match read_json_body(req).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if body.spotify_uri.trim().is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "spotify_uri must not be empty");
    }

    {
        let storage = state.storage.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(err) = storage.set_track_offset(&body.spotify_uri, body.offset_ms) {
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
    }
    state
        .orchestrator
        .update_in_memory_offset(&body.spotify_uri, body.offset_ms);
    state.diag.info(
        "offset",
        format!("Saved offset {}ms for {}", body.offset_ms, body.spotify_uri),
    );

    json_response(
        StatusCode::OK,
        &OffsetResponse {
            ok: true,
            spotify_uri: body.spotify_uri,
            offset_ms: body.offset_ms,
        },
    )
}

async fn handle_post_publish(req: Request<Incoming>, state: &ServerState) -> Response<Full<Bytes>> {
    let body: PublishRequest = match read_json_body(req).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    if body.spotify_uri.trim().is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "spotify_uri must not be empty");
    }

    match state
        .orchestrator
        .publish_manual(&body.spotify_uri, body.job_id.as_deref())
        .await
    {
        Ok(receipt) => json_response(
            StatusCode::OK,
            &PublishResponse {
                ok: true,
                published: true,
                publish_token: receipt.publish_token,
                pow_elapsed_ms: receipt.pow_elapsed.as_millis() as u64,
            },
        ),
        Err(OrchestratorError::LyricsNotFoundForPublish(uri)) => error_response(
            StatusCode::NOT_FOUND,
            &format!("no synchronized lyrics cached for {uri}"),
        ),
        Err(OrchestratorError::PublishFailed(LrclibError::PublishBlocked(reason))) => {
            error_response(StatusCode::CONFLICT, &reason.to_string())
        }
        Err(OrchestratorError::PublishFailed(err)) => {
            error_response(StatusCode::BAD_GATEWAY, &err.to_string())
        }
        Err(err) => error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

async fn handle_post_cancel(req: Request<Incoming>, state: &ServerState) -> Response<Full<Bytes>> {
    let bytes = match read_bounded_body_bytes(req).await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let cancel_req: CancelRequest = if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        CancelRequest::default()
    } else {
        match serde_json::from_slice(&bytes) {
            Ok(r) => r,
            Err(err) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    &format!("invalid JSON body: {err}"),
                );
            }
        }
    };

    let resp = state.orchestrator.cancel_sync(cancel_req);
    json_response(StatusCode::OK, &resp)
}

const MAX_TRANSLATE_LINES: usize = 2000;

async fn handle_post_translate(
    req: Request<Incoming>,
    state: &ServerState,
) -> Response<Full<Bytes>> {
    let body: TranslateHttpRequest = match read_json_body(req).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let spotify_uri = body.spotify_uri.trim().to_owned();
    if spotify_uri.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, "spotify_uri must not be empty");
    }
    if body.lines.len() > MAX_TRANSLATE_LINES {
        return error_response(
            StatusCode::BAD_REQUEST,
            "lines exceeds maximum allowed length",
        );
    }

    let settings = {
        let storage = state.storage.lock().unwrap_or_else(|e| e.into_inner());
        match storage.load_settings() {
            Ok(s) => s,
            Err(err) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
        }
    };

    let target_lang = normalize_target_lang(
        body.target_lang
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&settings.translate_target_lang),
    );
    let force_refresh = body.force_refresh.unwrap_or(false);
    let lines_hash = compute_lines_hash(&body.lines);

    // 1. Check `translations_cache` first unless caller explicitly requested `force_refresh`.
    if !force_refresh {
        let cached = {
            let storage = state.storage.lock().unwrap_or_else(|e| e.into_inner());
            storage
                .get_translation(&spotify_uri, &target_lang, &lines_hash)
                .ok()
                .flatten()
        };
        if let Some(row) = cached
            && let Ok(parsed_lines) = serde_json::from_str::<Vec<String>>(&row.translated_lines_json)
            && parsed_lines.len() == body.lines.len()
        {
            return json_response(
                StatusCode::OK,
                &TranslateHttpResponse {
                    status: "ok".to_owned(),
                    translations: parsed_lines,
                    cached: true,
                    target_lang: Some(target_lang),
                    model_used: Some(row.model_used),
                    error: None,
                },
            );
        }
    }

    // 2. Fast local pre-checks before deduplication or outbound network traffic.
    if body.lines.is_empty() || is_already_target_language(&body.lines, &target_lang) {
        return json_response(
            StatusCode::OK,
            &TranslateHttpResponse {
                status: "same_language".to_owned(),
                translations: Vec::new(),
                cached: false,
                target_lang: Some(target_lang),
                model_used: None,
                error: None,
            },
        );
    }

    if settings.groq_api_key.trim().is_empty() {
        return json_response(
            StatusCode::OK,
            &TranslateHttpResponse {
                status: "no_api_key".to_owned(),
                translations: Vec::new(),
                cached: false,
                target_lang: Some(target_lang),
                model_used: None,
                error: None,
            },
        );
    }

    // 3. Deduplicate concurrent in-flight requests for the same `(spotify_uri, target_lang, lines_hash)`.
    let dedup_key = (spotify_uri.clone(), target_lang.clone(), lines_hash.clone());
    let waiter_or_leader = {
        let mut inflight = state.inflight_translations.lock().await;
        if let Some(existing_rx) = inflight.get(&dedup_key) {
            Err(existing_rx.clone())
        } else {
            let (tx, rx) = watch::channel(None);
            inflight.insert(dedup_key.clone(), rx);
            Ok(tx)
        }
    };

    let tx = match waiter_or_leader {
        Ok(tx) => tx,
        Err(mut rx) => {
            loop {
                if let Some(resp) = rx.borrow().clone() {
                    return json_response(StatusCode::OK, &resp);
                }
                if rx.changed().await.is_err() {
                    return json_response(
                        StatusCode::OK,
                        &TranslateHttpResponse {
                            status: "error".to_owned(),
                            translations: Vec::new(),
                            cached: false,
                            target_lang: Some(target_lang),
                            model_used: None,
                            error: Some("in-flight translation cancelled".to_owned()),
                        },
                    );
                }
            }
        }
    };

    // 4. Leader performs the Groq / OpenAI-compatible request, persists on success, and wakes waiters.
    let response = execute_translation_and_cache(
        state,
        &settings,
        &spotify_uri,
        &target_lang,
        &lines_hash,
        &body.lines,
    )
    .await;

    {
        let mut inflight = state.inflight_translations.lock().await;
        inflight.remove(&dedup_key);
    }
    let _ = tx.send(Some(response.clone()));

    json_response(StatusCode::OK, &response)
}

async fn execute_translation_and_cache(
    state: &ServerState,
    settings: &AgentSettings,
    spotify_uri: &str,
    target_lang: &str,
    lines_hash: &str,
    lines: &[String],
) -> TranslateHttpResponse {
    let config = TranslateConfig {
        api_base: settings.groq_api_base.clone(),
        api_key: settings.groq_api_key.clone(),
        primary_model: settings.groq_model.clone(),
        ..TranslateConfig::default()
    };

    let translator = match GroqTranslator::new(config) {
        Ok(t) => t,
        Err(err) => {
            return TranslateHttpResponse {
                status: "error".to_owned(),
                translations: Vec::new(),
                cached: false,
                target_lang: Some(target_lang.to_owned()),
                model_used: None,
                error: Some(format!("failed to build translation HTTP client: {err}")),
            };
        }
    };

    match translator.translate_lines(lines, target_lang).await {
        TranslateOutcome::Ok {
            translations,
            model_used,
        } => {
            if let Ok(json_str) = serde_json::to_string(&translations) {
                let entry = NewTranslationCacheEntry {
                    spotify_uri: spotify_uri.to_owned(),
                    target_lang: target_lang.to_owned(),
                    lines_hash: lines_hash.to_owned(),
                    translated_lines_json: json_str,
                    model_used: model_used.clone(),
                };
                let storage = state.storage.lock().unwrap_or_else(|e| e.into_inner());
                if let Err(err) = storage.put_translation(&entry) {
                    state.diag.warn(
                        "translate",
                        format!("Failed caching translation for {spotify_uri}: {err}"),
                    );
                }
            }
            state.diag.info(
                "translate",
                format!(
                    "Translated {} lines for {spotify_uri} -> {target_lang} via {model_used}",
                    translations.len()
                ),
            );
            TranslateHttpResponse {
                status: "ok".to_owned(),
                translations,
                cached: false,
                target_lang: Some(target_lang.to_owned()),
                model_used: Some(model_used),
                error: None,
            }
        }
        TranslateOutcome::SameLanguage => TranslateHttpResponse {
            status: "same_language".to_owned(),
            translations: Vec::new(),
            cached: false,
            target_lang: Some(target_lang.to_owned()),
            model_used: None,
            error: None,
        },
        TranslateOutcome::NoApiKey => TranslateHttpResponse {
            status: "no_api_key".to_owned(),
            translations: Vec::new(),
            cached: false,
            target_lang: Some(target_lang.to_owned()),
            model_used: None,
            error: None,
        },
        TranslateOutcome::RateLimited { message } => {
            state
                .diag
                .warn("translate", format!("Rate limited for {spotify_uri}: {message}"));
            TranslateHttpResponse {
                status: "rate_limited".to_owned(),
                translations: Vec::new(),
                cached: false,
                target_lang: Some(target_lang.to_owned()),
                model_used: None,
                error: Some(message),
            }
        }
        TranslateOutcome::Error { message } => {
            state
                .diag
                .warn("translate", format!("Translation error for {spotify_uri}: {message}"));
            TranslateHttpResponse {
                status: "error".to_owned(),
                translations: Vec::new(),
                cached: false,
                target_lang: Some(target_lang.to_owned()),
                model_used: None,
                error: Some(message),
            }
        }
    }
}

async fn read_bounded_body_bytes(req: Request<Incoming>) -> Result<Bytes, Response<Full<Bytes>>> {
    let limited = Limited::new(req.into_body(), MAX_HTTP_BODY_BYTES);
    match limited.collect().await {
        Ok(collected) => Ok(collected.to_bytes()),
        Err(_) => Err(error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds 1 MiB limit",
        )),
    }
}

async fn read_json_body<T: serde::de::DeserializeOwned>(
    req: Request<Incoming>,
) -> Result<T, Response<Full<Bytes>>> {
    let bytes = read_bounded_body_bytes(req).await?;
    serde_json::from_slice(&bytes).map_err(|err| {
        error_response(
            StatusCode::BAD_REQUEST,
            &format!("invalid JSON body: {err}"),
        )
    })
}

fn get_query_param(query: Option<&str>, key: &str) -> Option<String> {
    let q = query?;
    url::form_urlencoded::parse(q.as_bytes())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn json_response<T: Serialize>(status: StatusCode, payload: &T) -> Response<Full<Bytes>> {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, "application/json; charset=utf-8")
        .header(CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .body(Full::new(Bytes::from(body)))
        .expect("valid HTTP response")
}

fn error_response(status: StatusCode, message: &str) -> Response<Full<Bytes>> {
    #[derive(Serialize)]
    struct ErrorPayload<'a> {
        ok: bool,
        error: &'a str,
    }
    json_response(
        status,
        &ErrorPayload {
            ok: false,
            error: message,
        },
    )
}

#[cfg(test)]
mod tests {
    use lyricsync_audio::{AudioDownloader, AudioDownloaderConfig};
    use lyricsync_core::{
        LrclibClient, LyricsSource, NewLyricsCacheEntry, RuntimePaths, SyncedLine, SyncedWord,
        to_lrc, to_lyricsfile_yaml,
    };
    use lyricsync_text::{LyricsFetcher, LyricsFetcherConfig};
    use reqwest::Client;

    use super::*;
    use crate::assets::{AssetCatalog, AssetManager};
    use crate::orchestrator::{
        CancelResponse, JobStatusResponse, NegativeCacheReason, OrchestratorConfig, PollJobStatus,
        StartSyncResponse,
    };

    struct TestServerHarness {
        base_url: String,
        token: String,
        storage: Arc<Mutex<AgentStorage>>,
        orchestrator: Arc<SyncOrchestrator>,
        shutdown_tx: watch::Sender<bool>,
        _tmp: tempfile::TempDir,
    }

    impl Drop for TestServerHarness {
        fn drop(&mut self) {
            let _ = self.shutdown_tx.send(true);
        }
    }

    async fn spawn_test_server() -> TestServerHarness {
        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        paths.ensure_dirs().unwrap();

        let token = load_or_create_auth_token(&paths.auth_key_path()).unwrap();
        assert_eq!(token.len(), 64);

        let storage = Arc::new(Mutex::new(AgentStorage::open_from_paths(&paths).unwrap()));
        let diag = Arc::new(DiagnosticBuffer::new());
        let assets = Arc::new(
            AssetManager::new(paths.clone(), AssetCatalog::default(), Arc::clone(&diag)).unwrap(),
        );
        let fetcher = Arc::new(
            LyricsFetcher::with_clients(
                None,
                LyricsFetcherConfig {
                    netease_base_url: None,
                    qq_base_url: None,
                    ..LyricsFetcherConfig::default()
                },
            )
            .unwrap(),
        );
        let lrclib = Arc::new(LrclibClient::new().unwrap());
        let audio = Arc::new(
            AudioDownloader::new(AudioDownloaderConfig::from_runtime_paths(&paths)).unwrap(),
        );
        let orchestrator = SyncOrchestrator::with_dependencies(
            paths.clone(),
            Arc::clone(&storage),
            assets,
            fetcher,
            lrclib,
            audio,
            Arc::clone(&diag),
            OrchestratorConfig::default(),
        );
        let updater = UpdateManager::new(paths, Arc::clone(&diag)).unwrap();

        let bound = BoundLoopbackServer::bind_ephemeral().await.unwrap();
        let port = bound.port();
        let state = Arc::new(ServerState {
            auth_token: token.clone(),
            port,
            storage: Arc::clone(&storage),
            orchestrator: Arc::clone(&orchestrator),
            updater,
            diag,
            on_settings_changed: Mutex::new(None),
            inflight_translations: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::spawn(async move {
            bound.serve(state, shutdown_rx).await;
        });

        TestServerHarness {
            base_url: format!("http://127.0.0.1:{port}"),
            token,
            storage,
            orchestrator,
            shutdown_tx,
            _tmp: tmp,
        }
    }

    #[tokio::test]
    async fn security_middleware_enforces_token_origin_and_host_on_every_route() {
        let h = spawn_test_server().await;
        let client = Client::new();

        // 1. Missing X-LyricSync-Token -> 401
        let r = client.get(format!("{}/health", h.base_url)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // 2. Wrong X-LyricSync-Token -> 401
        let r = client
            .get(format!("{}/health", h.base_url))
            .header(TOKEN_HEADER, "deadbeef")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // 3. Untrusted Origin (even with valid token!) -> 403
        let r = client
            .get(format!("{}/health", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .header(ORIGIN, "https://evil.example.com")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);

        // 4. Allowed Spotify Origin + valid token -> 200 with CORS/PNA headers
        let r = client
            .get(format!("{}/health", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .header(ORIGIN, ALLOWED_SPOTIFY_ORIGIN)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            r.headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some(ALLOWED_SPOTIFY_ORIGIN)
        );
        assert_eq!(
            r.headers()
                .get("access-control-allow-private-network")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );

        // 4b. Allowed Spotify Origin + missing token -> 401 WITH CORS header so Spotify can detect auth mismatch
        let r = client
            .get(format!("{}/health", h.base_url))
            .header(ORIGIN, ALLOWED_SPOTIFY_ORIGIN)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            r.headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some(ALLOWED_SPOTIFY_ORIGIN)
        );

        // 5. Absent Origin (non-browser client) + valid token -> 200 without CORS allow-origin
        let r = client
            .get(format!("{}/health", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(r.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
        let health: HealthResponse = r.json().await.unwrap();
        assert!(health.ok);
        assert!(health.auto_sync_enabled);
        assert_eq!(health.cache_size_bytes, 0);
    }

    #[tokio::test]
    async fn cors_preflight_allows_only_spotify_origin_and_blocks_foreign_origins() {
        let h = spawn_test_server().await;
        let client = Client::new();

        // 1. Valid Spotify CORS + Private Network Access preflight (without token) -> 204
        let r = client
            .request(reqwest::Method::OPTIONS, format!("{}/health", h.base_url))
            .header(ORIGIN, ALLOWED_SPOTIFY_ORIGIN)
            .header(ACCESS_CONTROL_REQUEST_METHOD, "GET")
            .header("Access-Control-Request-Headers", "x-lyricsync-token, accept")
            .header("Access-Control-Request-Private-Network", "true")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            r.headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .and_then(|v| v.to_str().ok()),
            Some(ALLOWED_SPOTIFY_ORIGIN)
        );
        assert_eq!(
            r.headers()
                .get("access-control-allow-private-network")
                .and_then(|v| v.to_str().ok()),
            Some("true")
        );
        let allow_headers = r
            .headers()
            .get(ACCESS_CONTROL_ALLOW_HEADERS)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(allow_headers.contains(TOKEN_HEADER));
        assert!(allow_headers.contains("Content-Type"));

        // 2. Foreign Origin on OPTIONS preflight -> 403 and NO Access-Control-Allow-Origin
        let r = client
            .request(reqwest::Method::OPTIONS, format!("{}/sync", h.base_url))
            .header(ORIGIN, "https://evil.example.com")
            .header(ACCESS_CONTROL_REQUEST_METHOD, "POST")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert!(r.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

        // 3. Missing Origin on OPTIONS preflight -> 403
        let r = client
            .request(reqwest::Method::OPTIONS, format!("{}/health", h.base_url))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert!(r.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

        // 4. Disallowed method on OPTIONS preflight -> 403
        let r = client
            .request(reqwest::Method::OPTIONS, format!("{}/health", h.base_url))
            .header(ORIGIN, ALLOWED_SPOTIFY_ORIGIN)
            .header(ACCESS_CONTROL_REQUEST_METHOD, "DELETE")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        assert!(r.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).is_none());
    }

    #[tokio::test]
    async fn settings_lyrics_offset_sync_status_and_cancel_endpoints_end_to_end() {
        let h = spawn_test_server().await;
        let client = Client::new();

        // 1. GET & POST /settings
        let s: AgentSettings = client
            .get(format!("{}/settings", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(s.auto_sync_enabled);

        let updated: SettingsResponse = client
            .post(format!("{}/settings", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .json(&serde_json::json!({
                "auto_sync_enabled": false,
                "style": {
                    "lyrics_font_family": "serif",
                    "lyrics_font_size": 125,
                    "sidebar_font_size": 115,
                    "lyrics_align": "center",
                    "translation_italic": true
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!updated.auto_sync_enabled);
        assert_eq!(updated.style.lyrics_font_family, "serif");
        assert_eq!(updated.style.lyrics_font_size, 125);
        assert_eq!(updated.style.sidebar_font_size, 115);
        assert_eq!(updated.style.lyrics_align, "center");
        assert!(updated.style.translation_italic);

        let reloaded: SettingsResponse = client
            .get(format!("{}/settings", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(reloaded.style.lyrics_font_family, "serif");
        assert_eq!(reloaded.style.lyrics_font_size, 125);
        assert!(reloaded.style.translation_italic);

        // 2. Seed cached lyrics + save offset via POST /offset
        let uri = "spotify:track:cached123";
        let doc = LyricsDocument {
            track: TrackMetadata {
                spotify_uri: uri.to_owned(),
                track_name: "Demo".to_owned(),
                artist_name: "Artist".to_owned(),
                album_name: "Album".to_owned(),
                duration_ms: 180_000,
                is_local: false,
            },
            sync_mode: SyncMode::WordSynced,
            source: LyricsSource::SpotifyUnsynced,
            language: Some("en".to_owned()),
            instrumental: false,
            offset_ms: 0,
            lines: vec![SyncedLine {
                start_ms: 1000,
                end_ms: 2500,
                text: "Hello world".to_owned(),
                words: vec![
                    SyncedWord {
                        text: "Hello ".to_owned(),
                        start_ms: 1000,
                        end_ms: 1700,
                        confidence: 0.95,
                    },
                    SyncedWord {
                        text: "world".to_owned(),
                        start_ms: 1700,
                        end_ms: 2500,
                        confidence: 0.92,
                    },
                ],
            }],
            plain: "Hello world".to_owned(),
            attribution: None,
            source_label: Some("Local AI".to_owned()),
            lrclib_publish_status: LrclibPublishStatus::NotApplicable,
        };
        {
            let st = h.storage.lock().unwrap();
            st.put_lyrics(&NewLyricsCacheEntry {
                spotify_uri: uri.to_owned(),
                lyricsfile_yaml: to_lyricsfile_yaml(&doc),
                lrc_text: to_lrc(&doc),
                sync_mode: SyncMode::WordSynced,
                published_to_lrclib: false,
                published_at: None,
            })
            .unwrap();
        }

        let off_resp: OffsetResponse = client
            .post(format!("{}/offset", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .json(&serde_json::json!({ "spotify_uri": uri, "offset_ms": -350 }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(off_resp.ok);
        assert_eq!(off_resp.offset_ms, -350);

        // 3. GET /lyrics?uri=... returns cached doc + persisted offset_ms
        let lookup: LyricsLookupResponse = client
            .get(format!("{}/lyrics?uri={uri}", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(lookup.found);
        assert_eq!(lookup.offset_ms, -350);
        assert_eq!(lookup.document.unwrap().offset_ms, -350);

        // 4. POST /sync with trigger="auto" while auto_sync_enabled=false -> Skipped
        let skipped: StartSyncResponse = client
            .post(format!("{}/sync", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .json(&serde_json::json!({
                "trigger": "auto",
                "track": {
                    "spotify_uri": "spotify:track:newtrack",
                    "track_name": "Song",
                    "artist_name": "Band",
                    "album_name": "LP",
                    "duration_ms": 200000,
                    "is_local": false
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(skipped.skipped);
        assert_eq!(skipped.skip_reason.as_deref(), Some("auto_sync_disabled"));

        // 5. POST /cancel with user_initiated=true adds track to negative cache, visible in GET /lyrics
        let cancel: CancelResponse = client
            .post(format!("{}/cancel", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .json(&serde_json::json!({
                "track_uri": "spotify:track:skipped99",
                "user_initiated": true
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(cancel.ok);
        assert!(cancel.added_to_negative_cache);
        assert_eq!(
            h.orchestrator.negative_cache_reason("spotify:track:skipped99"),
            Some(NegativeCacheReason::UserCancelled)
        );

        let miss: LyricsLookupResponse = client
            .get(format!("{}/lyrics?uri=spotify:track:skipped99", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(!miss.found);
        assert_eq!(miss.auto_skipped_reason.as_deref(), Some("user_cancelled"));

        // 6. GET /status when idle
        let st: JobStatusResponse = client
            .get(format!("{}/status", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st.status, PollJobStatus::Idle);
    }

    #[tokio::test]
    async fn bind_port_range_skips_occupied_port_strictly_on_loopback() {
        // Reserve a port, then ensure bind_port_range picks the next free port.
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let p0 = occupied.local_addr().unwrap().port();
        if p0 < u16::MAX {
            let bound = BoundLoopbackServer::bind_port_range(p0, p0 + 1).await;
            if let Ok(b) = bound {
                assert_eq!(b.port(), p0 + 1);
                assert_eq!(b.addr().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
            }
        }
    }

    #[tokio::test]
    async fn foreign_host_rejected_and_auth_enforced_on_all_routes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let h = spawn_test_server().await;
        let port: u16 = h.base_url.rsplit(':').next().unwrap().parse().unwrap();

        // Raw TCP request sending a foreign Host header (DNS-rebinding attempt) with valid token.
        let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let raw_req = format!(
            "GET /health HTTP/1.1\r\nHost: evil.attacker.example:{port}\r\n{TOKEN_HEADER}: {}\r\nConnection: close\r\n\r\n",
            h.token
        );
        sock.write_all(raw_req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        sock.read_to_end(&mut buf).await.unwrap();
        let resp_str = String::from_utf8_lossy(&buf);
        assert!(
            resp_str.starts_with("HTTP/1.1 403"),
            "expected 403 for foreign Host, got: {resp_str}"
        );

        // Verify every route rejects missing token with 401.
        let client = Client::new();
        for (method, path) in [
            (reqwest::Method::GET, "/health"),
            (reqwest::Method::GET, "/settings"),
            (reqwest::Method::POST, "/settings"),
            (reqwest::Method::GET, "/lyrics?uri=spotify:track:1"),
            (reqwest::Method::POST, "/resolve"),
            (reqwest::Method::POST, "/sync"),
            (reqwest::Method::GET, "/status"),
            (reqwest::Method::POST, "/confirm"),
            (reqwest::Method::POST, "/offset"),
            (reqwest::Method::POST, "/publish"),
            (reqwest::Method::POST, "/cancel"),
            (reqwest::Method::GET, "/update"),
            (reqwest::Method::POST, "/update/check"),
            (reqwest::Method::POST, "/update/install"),
        ] {
            let r = client
                .request(method.clone(), format!("{}{path}", h.base_url))
                .send()
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                StatusCode::UNAUTHORIZED,
                "{method} {path} must require X-LyricSync-Token"
            );
        }
    }

    #[tokio::test]
    async fn fuzzy_match_triggers_needs_confirmation_and_confirm_resumes_and_publish_works() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // Spin up a lightweight mock LRCLIB server serving:
        // - `/api/get` -> 404 (so fuzzy `/api/search` triggers NeedsConfirmation for short title "Alone")
        // - `/api/search` -> matching record for "Alone" (for fetch) OR `[]` (for publish safety check)
        // - `/api/request-challenge` -> trivially solvable PoW target
        // - `/api/publish` -> 201 Created
        let publish_hits = Arc::new(AtomicUsize::new(0));
        let publish_hits_srv = Arc::clone(&publish_hits);

        let lrclib_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let lrclib_addr = lrclib_listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = lrclib_listener.accept().await else {
                    break;
                };
                let pub_hits = Arc::clone(&publish_hits_srv);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16_384];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");

                    let (status_line, body) = if first.starts_with("GET /api/get") {
                        ("HTTP/1.1 404 Not Found", "{}".to_owned())
                    } else if first.starts_with("GET /api/search") && first.contains("Alone") {
                        (
                            "HTTP/1.1 200 OK",
                            serde_json::json!([{
                                "id": 101,
                                "trackName": "Alone",
                                "artistName": "Indie Band",
                                "albumName": "LP",
                                "duration": 200.0,
                                "instrumental": false,
                                "plainLyrics": "Line one of song\nLine two of song\nLine three of song\nLine four of song\nLine five of song"
                            }])
                            .to_string(),
                        )
                    } else if first.starts_with("GET /api/search") {
                        ("HTTP/1.1 200 OK", "[]".to_owned())
                    } else if first.starts_with("POST /api/request-challenge") {
                        (
                            "HTTP/1.1 200 OK",
                            serde_json::json!({
                                "prefix": "test-prefix-",
                                "target": "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
                            })
                            .to_string(),
                        )
                    } else if first.starts_with("POST /api/publish") {
                        pub_hits.fetch_add(1, Ordering::SeqCst);
                        ("HTTP/1.1 201 Created", "{}".to_owned())
                    } else {
                        ("HTTP/1.1 404 Not Found", "{}".to_owned())
                    };

                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        paths.ensure_dirs().unwrap();
        let token = load_or_create_auth_token(&paths.auth_key_path()).unwrap();
        let storage = Arc::new(Mutex::new(AgentStorage::open_from_paths(&paths).unwrap()));
        let diag = Arc::new(DiagnosticBuffer::new());
        let assets = Arc::new(
            AssetManager::new(paths.clone(), AssetCatalog::default(), Arc::clone(&diag)).unwrap(),
        );
        let lrclib = Arc::new(
            LrclibClient::with_base_url(
                format!("http://{lrclib_addr}"),
                lyricsync_core::DEFAULT_USER_AGENT,
            )
            .unwrap(),
        );
        let fetcher = Arc::new(
            LyricsFetcher::with_clients(
                Some((*lrclib).clone()),
                LyricsFetcherConfig {
                    netease_base_url: None,
                    qq_base_url: None,
                    ..LyricsFetcherConfig::default()
                },
            )
            .unwrap(),
        );
        let audio = Arc::new(
            AudioDownloader::new(AudioDownloaderConfig::from_runtime_paths(&paths)).unwrap(),
        );
        let orchestrator = SyncOrchestrator::with_dependencies(
            paths.clone(),
            Arc::clone(&storage),
            assets,
            fetcher,
            lrclib,
            audio,
            Arc::clone(&diag),
            OrchestratorConfig::default(),
        );
        let updater = UpdateManager::new(paths, Arc::clone(&diag)).unwrap();

        let bound = BoundLoopbackServer::bind_ephemeral().await.unwrap();
        let port = bound.port();
        let state = Arc::new(ServerState {
            auth_token: token.clone(),
            port,
            storage: Arc::clone(&storage),
            orchestrator: Arc::clone(&orchestrator),
            updater,
            diag,
            on_settings_changed: Mutex::new(None),
            inflight_translations: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::spawn(async move {
            bound.serve(state, shutdown_rx).await;
        });

        let base = format!("http://127.0.0.1:{port}");
        let client = Client::new();

        // 1. Auto-sync for ambiguous/short title "Alone" -> pauses at NeedsConfirmation with preview lines.
        let started: StartSyncResponse = client
            .post(format!("{base}/sync"))
            .header(TOKEN_HEADER, &token)
            .json(&serde_json::json!({
                "trigger": "auto",
                "track": {
                    "spotify_uri": "spotify:track:shorttitle1",
                    "track_name": "Alone",
                    "artist_name": "Indie Band",
                    "album_name": "LP",
                    "duration_ms": 200000,
                    "is_local": false
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(started.accepted);
        let job_id = started.job_id.unwrap();

        let mut polled = None;
        for _ in 0..50 {
            let st: JobStatusResponse = client
                .get(format!("{base}/status?job_id={job_id}"))
                .header(TOKEN_HEADER, &token)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if st.status == PollJobStatus::NeedsConfirmation {
                polled = Some(st);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let st = polled.expect("job should transition cleanly to NeedsConfirmation");
        let preview = st.confirmation_preview.expect("preview lines present");
        assert_eq!(preview.preview_lines.len(), 4);
        assert_eq!(preview.preview_lines[0], "Line one of song");

        // Rejecting the fuzzy match via POST /confirm { confirmed: false } transitions to NeedsLyricsInput cleanly.
        let rejected: JobStatusResponse = client
            .post(format!("{base}/confirm"))
            .header(TOKEN_HEADER, &token)
            .json(&serde_json::json!({ "job_id": job_id, "confirmed": false }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rejected.status, PollJobStatus::NeedsLyricsInput);

        // 2. Seed a cached catalog track and test POST /publish -> solves PoW & marks published!
        let pub_uri = "spotify:track:pubtrack1";
        let pub_doc = LyricsDocument {
            track: TrackMetadata {
                spotify_uri: pub_uri.to_owned(),
                track_name: "Publishable Song".to_owned(),
                artist_name: "Great Artist".to_owned(),
                album_name: "Album".to_owned(),
                duration_ms: 195_000,
                is_local: false,
            },
            sync_mode: SyncMode::WordSynced,
            source: LyricsSource::LrclibPlain,
            language: Some("en".to_owned()),
            instrumental: false,
            offset_ms: 0,
            lines: vec![SyncedLine {
                start_ms: 500,
                end_ms: 2000,
                text: "Hello world".to_owned(),
                words: vec![
                    SyncedWord {
                        text: "Hello ".to_owned(),
                        start_ms: 500,
                        end_ms: 1200,
                        confidence: 0.96,
                    },
                    SyncedWord {
                        text: "world".to_owned(),
                        start_ms: 1200,
                        end_ms: 2000,
                        confidence: 0.94,
                    },
                ],
            }],
            plain: "Hello world".to_owned(),
            attribution: None,
            source_label: Some("Local AI".to_owned()),
            lrclib_publish_status: LrclibPublishStatus::NotApplicable,
        };
        {
            let st = storage.lock().unwrap();
            st.put_lyrics(&NewLyricsCacheEntry {
                spotify_uri: pub_uri.to_owned(),
                lyricsfile_yaml: to_lyricsfile_yaml(&pub_doc),
                lrc_text: to_lrc(&pub_doc),
                sync_mode: SyncMode::WordSynced,
                published_to_lrclib: false,
                published_at: None,
            })
            .unwrap();
        }

        let pub_resp: PublishResponse = client
            .post(format!("{base}/publish"))
            .header(TOKEN_HEADER, &token)
            .json(&serde_json::json!({ "spotify_uri": pub_uri }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(pub_resp.ok);
        assert!(pub_resp.published);
        assert!(pub_resp.publish_token.starts_with("test-prefix-:"));
        assert_eq!(publish_hits.load(Ordering::SeqCst), 1);

        // Verify SQLite lyrics_cache row is now marked published_to_lrclib = true.
        assert!(
            storage
                .lock()
                .unwrap()
                .get_lyrics(pub_uri)
                .unwrap()
                .unwrap()
                .published_to_lrclib
        );

        // 3. Local track MUST be blocked from publishing with 409 Conflict!
        let local_uri = "spotify:local:Art:Alb:LocalSong:180";
        let mut local_doc = pub_doc;
        local_doc.track.spotify_uri = local_uri.to_owned();
        local_doc.track.is_local = true;
        {
            let st = storage.lock().unwrap();
            st.put_lyrics(&NewLyricsCacheEntry {
                spotify_uri: local_uri.to_owned(),
                lyricsfile_yaml: to_lyricsfile_yaml(&local_doc),
                lrc_text: to_lrc(&local_doc),
                sync_mode: SyncMode::WordSynced,
                published_to_lrclib: false,
                published_at: None,
            })
            .unwrap();
        }

        let blocked = client
            .post(format!("{base}/publish"))
            .header(TOKEN_HEADER, &token)
            .json(&serde_json::json!({ "spotify_uri": local_uri }))
            .send()
            .await
            .unwrap();
        assert_eq!(blocked.status(), StatusCode::CONFLICT);

        let _ = shutdown_tx.send(true);
    }

    #[tokio::test]
    async fn resolve_endpoint_handles_cache_hit_provider_upgrade_static_and_blocks_third_party_publish() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        use crate::orchestrator::{ResolveResponse, ResolveStatus};
        use lyricsync_text::{MultiProviderConfig, MultiProviderResolver};

        // Mock lrc.red server returning word-synced TTML for ISRC `RUSYL2400001`.
        let lrc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let lrc_addr = lrc_listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = lrc_listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    let (status_line, body) = if first.starts_with("GET /s/RUSYL2400001.ttml") {
                        (
                            "HTTP/1.1 200 OK",
                            r#"<tt xmlns="http://www.w3.org/ns/ttml" xml:lang="ru"><body><div><p begin="0:01.000" end="0:04.000"><span begin="0:01.000" end="0:02.500">Горести</span> <span begin="0:02.500" end="0:04.000">уходят</span></p></div></body></tt>"#.to_owned(),
                        )
                    } else {
                        ("HTTP/1.1 404 Not Found", String::new())
                    };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: application/ttml+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        paths.ensure_dirs().unwrap();
        let token = load_or_create_auth_token(&paths.auth_key_path()).unwrap();
        let storage = Arc::new(Mutex::new(AgentStorage::open_from_paths(&paths).unwrap()));
        let diag = Arc::new(DiagnosticBuffer::new());
        let assets = Arc::new(
            AssetManager::new(paths.clone(), AssetCatalog::default(), Arc::clone(&diag)).unwrap(),
        );
        let fetcher = Arc::new(
            LyricsFetcher::with_clients(
                None,
                LyricsFetcherConfig {
                    netease_base_url: None,
                    qq_base_url: None,
                    ..LyricsFetcherConfig::default()
                },
            )
            .unwrap(),
        );
        let mut mp_cfg = MultiProviderConfig::disabled();
        mp_cfg.lrc_red_base_url = Some(format!("http://{lrc_addr}"));
        let resolver = Arc::new(MultiProviderResolver::with_config(None, mp_cfg).unwrap());
        let lrclib = Arc::new(LrclibClient::new().unwrap());
        let audio = Arc::new(
            AudioDownloader::new(AudioDownloaderConfig::from_runtime_paths(&paths)).unwrap(),
        );
        let orchestrator = SyncOrchestrator::with_dependencies_and_resolver(
            paths.clone(),
            Arc::clone(&storage),
            assets,
            fetcher,
            resolver,
            lrclib,
            audio,
            Arc::clone(&diag),
            OrchestratorConfig::default(),
        );
        let updater = UpdateManager::new(paths, Arc::clone(&diag)).unwrap();

        let bound = BoundLoopbackServer::bind_ephemeral().await.unwrap();
        let port = bound.port();
        let state = Arc::new(ServerState {
            auth_token: token.clone(),
            port,
            storage: Arc::clone(&storage),
            orchestrator: Arc::clone(&orchestrator),
            updater,
            diag,
            on_settings_changed: Mutex::new(None),
            inflight_translations: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::spawn(async move {
            bound.serve(state, shutdown_rx).await;
        });

        let base = format!("http://127.0.0.1:{port}");
        let client = Client::new();

        // 1. Spotify LINE_SYNCED + lrc.red WordSynced -> lrc.red WordSynced wins with attribution!
        let upgraded: ResolveResponse = client
            .post(format!("{base}/resolve"))
            .header(TOKEN_HEADER, &token)
            .header(ORIGIN, ALLOWED_SPOTIFY_ORIGIN)
            .json(&serde_json::json!({
                "track": {
                    "spotify_uri": "spotify:track:1111111111111111111111",
                    "track_name": "Горести",
                    "artist_name": "sylva",
                    "album_name": "",
                    "duration_ms": 180000,
                    "is_local": false
                },
                "isrc": "RUSYL2400001",
                "spotify_lyrics": {
                    "sync_type": "LINE_SYNCED",
                    "lines": [
                        { "start_ms": 1000, "end_ms": 4000, "text": "Горести уходят", "words": [] }
                    ],
                    "plain_text": "Горести уходят"
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(upgraded.status, ResolveStatus::Synced);
        assert_eq!(upgraded.provider.as_deref(), Some("lrc_red"));
        let doc = upgraded.document.expect("document must be present");
        assert_eq!(doc.sync_mode, SyncMode::WordSynced);
        assert_eq!(
            doc.attribution.as_ref().map(|a| a.provider_name.as_str()),
            Some("lrc.red")
        );
        // Must NEVER have been written as publishable local alignment or auto-published to LRCLIB.
        assert!(!upgraded.published_to_lrclib);
        assert!(!upgraded.from_local_cache);

        // 2. Spotify UNSYNCED with no synced online provider -> status = "static" with plain text.
        let static_resp: ResolveResponse = client
            .post(format!("{base}/resolve"))
            .header(TOKEN_HEADER, &token)
            .json(&serde_json::json!({
                "track": {
                    "spotify_uri": "spotify:track:2222222222222222222222",
                    "track_name": "Горести",
                    "artist_name": "sylva",
                    "album_name": "",
                    "duration_ms": 180000,
                    "is_local": false
                },
                "spotify_lyrics": {
                    "sync_type": "UNSYNCED",
                    "lines": [],
                    "plain_text": "Первая строка\nВторая строка"
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(static_resp.status, ResolveStatus::Static);
        assert_eq!(static_resp.provider.as_deref(), Some("spotify"));
        assert_eq!(
            static_resp.document.unwrap().plain,
            "Первая строка\nВторая строка"
        );

        // 3. Seed lyrics_cache with an attributed third-party doc -> POST /publish must reject with 409!
        let third_party_uri = "spotify:track:3333333333333333333333";
        let third_party_doc = LyricsDocument {
            track: TrackMetadata {
                spotify_uri: third_party_uri.to_owned(),
                track_name: "Demo".to_owned(),
                artist_name: "Artist".to_owned(),
                album_name: String::new(),
                duration_ms: 180_000,
                is_local: false,
            },
            sync_mode: SyncMode::WordSynced,
            source: LyricsSource::External,
            language: Some("en".to_owned()),
            instrumental: false,
            offset_ms: 0,
            lines: vec![SyncedLine {
                start_ms: 1000,
                end_ms: 2000,
                text: "Hello".to_owned(),
                words: vec![SyncedWord {
                    text: "Hello".to_owned(),
                    start_ms: 1000,
                    end_ms: 2000,
                    confidence: 1.0,
                }],
            }],
            plain: "Hello".to_owned(),
            attribution: Some(lyricsync_core::LyricsAttribution {
                provider_name: "lrc.red".to_owned(),
                provider_url: Some("https://lrc.red".to_owned()),
                submitter_name: None,
                submitter_url: None,
            }),
            source_label: Some("lrc.red".to_owned()),
            lrclib_publish_status: LrclibPublishStatus::NotApplicable,
        };
        {
            let st = storage.lock().unwrap();
            st.put_lyrics(&NewLyricsCacheEntry {
                spotify_uri: third_party_uri.to_owned(),
                lyricsfile_yaml: to_lyricsfile_yaml(&third_party_doc),
                lrc_text: to_lrc(&third_party_doc),
                sync_mode: SyncMode::WordSynced,
                published_to_lrclib: false,
                published_at: None,
            })
            .unwrap();
            st.set_track_offset(third_party_uri, 250).unwrap();
        }

        // POST /resolve hits SQLite lyrics_cache first and preserves attribution + offset_ms.
        let cache_hit: ResolveResponse = client
            .post(format!("{base}/resolve"))
            .header(TOKEN_HEADER, &token)
            .json(&serde_json::json!({
                "track": {
                    "spotify_uri": third_party_uri,
                    "track_name": "Demo",
                    "artist_name": "Artist",
                    "album_name": "",
                    "duration_ms": 180000,
                    "is_local": false
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(cache_hit.status, ResolveStatus::Synced);
        assert!(cache_hit.from_local_cache);
        assert_eq!(cache_hit.offset_ms, 250);
        assert_eq!(
            cache_hit
                .document
                .unwrap()
                .attribution
                .unwrap()
                .provider_name,
            "lrc.red"
        );

        // Attempting to publish third-party attributed lyrics to LRCLIB must be blocked (409 Conflict).
        let pub_blocked = client
            .post(format!("{base}/publish"))
            .header(TOKEN_HEADER, &token)
            .json(&serde_json::json!({ "spotify_uri": third_party_uri }))
            .send()
            .await
            .unwrap();
        assert_eq!(pub_blocked.status(), StatusCode::CONFLICT);

        // 4. Poisoned empty cached row (`lines: []`, `instrumental: true`, `LineSynced`) MUST self-heal:
        //    - never returned as `Synced` or `LineSynced`
        //    - deleted from SQLite cache so the online cascade runs
        //    - normal vocal tracks like `Venst - Не забывай` return `NotFound` (NOT `Instrumental`)
        let venst_uri = "spotify:track:4444444444444444444444";
        let poisoned_doc = LyricsDocument {
            track: TrackMetadata {
                spotify_uri: venst_uri.to_owned(),
                track_name: "Не забывай".to_owned(),
                artist_name: "Venst".to_owned(),
                album_name: "Не забывай".to_owned(),
                duration_ms: 175_000,
                is_local: false,
            },
            sync_mode: SyncMode::LineSynced,
            source: LyricsSource::LrclibPlain,
            language: Some("ru".to_owned()),
            instrumental: true,
            offset_ms: 0,
            lines: Vec::new(),
            plain: String::new(),
            attribution: None,
            source_label: Some("LRCLIB".to_owned()),
            lrclib_publish_status: LrclibPublishStatus::NotApplicable,
        };
        {
            let st = storage.lock().unwrap();
            st.put_lyrics(&NewLyricsCacheEntry {
                spotify_uri: venst_uri.to_owned(),
                lyricsfile_yaml: to_lyricsfile_yaml(&poisoned_doc),
                lrc_text: String::new(),
                sync_mode: SyncMode::LineSynced,
                published_to_lrclib: false,
                published_at: None,
            })
            .unwrap();
        }

        let venst_resolve: ResolveResponse = client
            .post(format!("{base}/resolve"))
            .header(TOKEN_HEADER, &token)
            .json(&serde_json::json!({
                "track": {
                    "spotify_uri": venst_uri,
                    "track_name": "Не забывай",
                    "artist_name": "Venst",
                    "album_name": "Не забывай",
                    "duration_ms": 175000,
                    "is_local": false
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(venst_resolve.status, ResolveStatus::NotFound);
        assert!(!venst_resolve.instrumental);
        assert!(venst_resolve.document.is_none());
        assert!(
            storage
                .lock()
                .unwrap()
                .get_lyrics(venst_uri)
                .unwrap()
                .is_none(),
            "poisoned empty lyrics_cache entry must be purged during /resolve self-healing"
        );

        // 5. Explicit instrumental title/album with no provider lyrics -> soft `Instrumental` (never `Synced`).
        let inst_resolve: ResolveResponse = client
            .post(format!("{base}/resolve"))
            .header(TOKEN_HEADER, &token)
            .json(&serde_json::json!({
                "track": {
                    "spotify_uri": "spotify:track:5555555555555555555555",
                    "track_name": "Не забывай (Instrumental)",
                    "artist_name": "Venst",
                    "album_name": "Не забывай",
                    "duration_ms": 175000,
                    "is_local": false
                }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(inst_resolve.status, ResolveStatus::Instrumental);
        assert!(inst_resolve.instrumental);

        // 6. Verify source_label and lrclib_publish_status on GET /lyrics for Local AI published track.
        let local_ai_uri = "spotify:track:6666666666666666666666";
        let local_ai_doc = LyricsDocument {
            track: TrackMetadata {
                spotify_uri: local_ai_uri.to_owned(),
                track_name: "Не забывай".to_owned(),
                artist_name: "Venst".to_owned(),
                album_name: "Не забывай".to_owned(),
                duration_ms: 175_000,
                is_local: false,
            },
            sync_mode: SyncMode::WordSynced,
            source: LyricsSource::UserPasted,
            language: Some("ru".to_owned()),
            instrumental: false,
            offset_ms: 0,
            lines: vec![SyncedLine {
                start_ms: 1000,
                end_ms: 3000,
                text: "Не забывай меня".to_owned(),
                words: vec![SyncedWord {
                    text: "Не ".to_owned(),
                    start_ms: 1000,
                    end_ms: 1500,
                    confidence: 0.95,
                }],
            }],
            plain: "Не забывай меня".to_owned(),
            attribution: None,
            source_label: Some("Local AI".to_owned()),
            lrclib_publish_status: LrclibPublishStatus::Published,
        };
        {
            let st = storage.lock().unwrap();
            st.put_lyrics(&NewLyricsCacheEntry {
                spotify_uri: local_ai_uri.to_owned(),
                lyricsfile_yaml: to_lyricsfile_yaml(&local_ai_doc),
                lrc_text: to_lrc(&local_ai_doc),
                sync_mode: SyncMode::WordSynced,
                published_to_lrclib: true,
                published_at: Some(1_797_212_000),
            })
            .unwrap();
        }
        let lookup: LyricsLookupResponse = client
            .get(format!("{base}/lyrics?uri={local_ai_uri}"))
            .header(TOKEN_HEADER, &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(lookup.found);
        assert_eq!(lookup.source_label.as_deref(), Some("Local AI"));
        assert_eq!(lookup.lrclib_publish_status, LrclibPublishStatus::Published);
        assert_eq!(
            lookup.document.as_ref().and_then(|d| d.source_label.as_deref()),
            Some("Local AI")
        );

        let _ = shutdown_tx.send(true);
    }

    #[tokio::test]
    async fn translate_endpoint_supports_settings_masking_caching_and_concurrent_dedup() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let h = spawn_test_server().await;
        let client = Client::new();

        // 1. Security guard: missing token -> 401, untrusted Origin -> 403.
        let unauth = client
            .post(format!("{}/translate", h.base_url))
            .json(&serde_json::json!({
                "spotify_uri": "spotify:track:sec1",
                "lines": ["Hello world"]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let bad_origin = client
            .post(format!("{}/translate", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .header(ORIGIN, "https://evil.example.com")
            .json(&serde_json::json!({
                "spotify_uri": "spotify:track:sec1",
                "lines": ["Hello world"]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

        // 2. Without an API key -> returns `no_api_key` cleanly.
        let no_key: TranslateHttpResponse = client
            .post(format!("{}/translate", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .json(&serde_json::json!({
                "spotify_uri": "spotify:track:en1",
                "lines": ["Hello world", "Wake up tonight"],
                "target_lang": "ru"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(no_key.status, "no_api_key");
        assert!(!no_key.cached);

        // 3. Same language -> returns `same_language` without needing API key.
        let same: TranslateHttpResponse = client
            .post(format!("{}/translate", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .json(&serde_json::json!({
                "spotify_uri": "spotify:track:ru1",
                "lines": ["Мы выходим из дома в ночную тишину", "Город спит под холодным дождём"],
                "target_lang": "ru"
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(same.status, "same_language");

        // 4. Spin up a delayed mock OpenAI server to test settings masking + concurrent dedup + cache hit.
        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_port = mock_listener.local_addr().unwrap().port();
        let upstream_hits = Arc::new(AtomicUsize::new(0));
        let upstream_hits_bg = Arc::clone(&upstream_hits);
        let mock_task = tokio::spawn(async move {
            for _ in 0..2 {
                let Ok((mut sock, _)) = mock_listener.accept().await else {
                    break;
                };
                upstream_hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = vec![0u8; 16 * 1024];
                let _ = sock.read(&mut buf).await;
                // Brief delay so two concurrent callers overlap in-flight.
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                let body = serde_json::json!({
                    "choices": [{
                        "message": {
                            "role": "assistant",
                            "content": r#"{"translations":["Привет, мир","Проснись этой ночью"]}"#
                        }
                    }]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });

        let settings_resp_text = client
            .post(format!("{}/settings", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .json(&serde_json::json!({
                "translate_enabled": true,
                "translate_target_lang": "ru",
                "groq_api_base": format!("http://127.0.0.1:{mock_port}/openai/v1"),
                "groq_model": "openai/gpt-oss-120b",
                "groq_api_key": "demo_secret_token_9999"
            }))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(!settings_resp_text.contains("demo_secret_token_9999"));
        let settings_view: SettingsResponse = serde_json::from_str(&settings_resp_text).unwrap();
        assert!(settings_view.translate_enabled);
        assert!(settings_view.has_groq_key);
        assert_eq!(settings_view.groq_key_preview.as_deref(), Some("demo...9999"));

        // Fire two concurrent POST /translate requests for the same track & lang -> only 1 upstream call!
        let payload = serde_json::json!({
            "spotify_uri": "spotify:track:dedup1",
            "lines": ["Hello world", "Wake up tonight"],
            "target_lang": "ru"
        });
        let req1 = client
            .post(format!("{}/translate", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .json(&payload)
            .send();
        let req2 = client
            .post(format!("{}/translate", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .json(&payload)
            .send();
        let (r1, r2) = tokio::join!(req1, req2);
        let t1: TranslateHttpResponse = r1.unwrap().json().await.unwrap();
        let t2: TranslateHttpResponse = r2.unwrap().json().await.unwrap();

        assert_eq!(t1.status, "ok");
        assert_eq!(t2.status, "ok");
        assert_eq!(t1.translations, vec!["Привет, мир", "Проснись этой ночью"]);
        assert_eq!(t2.translations, vec!["Привет, мир", "Проснись этой ночью"]);
        assert_eq!(
            upstream_hits.load(Ordering::SeqCst),
            1,
            "concurrent duplicate requests must trigger exactly one upstream API call"
        );

        // Next request hits SQLite `translations_cache` immediately with `cached: true` (still 1 upstream hit).
        let t3: TranslateHttpResponse = client
            .post(format!("{}/translate", h.base_url))
            .header(TOKEN_HEADER, &h.token)
            .json(&payload)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(t3.status, "ok");
        assert!(t3.cached);
        assert_eq!(t3.translations, vec!["Привет, мир", "Проснись этой ночью"]);
        assert_eq!(upstream_hits.load(Ordering::SeqCst), 1);

        mock_task.abort();
    }

    #[tokio::test]
    async fn update_endpoints_expose_availability_in_health_and_enforce_token_and_origin() {
        use std::io::{Cursor, Write as _};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use zip::write::SimpleFileOptions;
        use zip::{CompressionMethod, ZipWriter};

        use crate::updater::{StartUpdateResponse, UpdateStateResponse};

        // Build a valid flat release ZIP in memory
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut w = ZipWriter::new(&mut cursor);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            for (name, data) in [
                ("lyricsync-setup.exe", b"SETUP" as &[u8]),
                ("lyricsync-agent.exe", b"AGENT"),
                ("lyricsync-worker.exe", b"WORKER"),
                ("spicetify-app/manifest.json", b"{}"),
                ("spicetify-app/index.js", b"// ui"),
                ("spicetify-app/style.css", b"/* css */"),
                ("spicetify-app/sidebar-card.js", b"const T = \"__LYRICSYNC_TOKEN_PLACEHOLDER__\";"),
            ] {
                w.start_file(name, opts).unwrap();
                w.write_all(data).unwrap();
            }
            w.finish().unwrap();
        }
        let zip_bytes = cursor.into_inner();
        let sha = lyricsync_core::sha256_hex_bytes(&zip_bytes);

        let mock_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_addr = mock_listener.local_addr().unwrap();
        let manifest_body = serde_json::json!({
            "version": "0.9.0",
            "tag": "v0.9.0",
            "published_at": "2026-12-14T15:00:00Z",
            "notes": "Security and speed improvements",
            "download_url": format!("http://{mock_addr}/release.zip"),
            "sha256": sha,
            "size_bytes": zip_bytes.len()
        })
        .to_string();

        let mock_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = mock_listener.accept().await else {
                    break;
                };
                let mb = manifest_body.clone();
                let zb = zip_bytes.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    if first.starts_with("GET /update.json") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            mb.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(mb.as_bytes()).await;
                    } else if first.starts_with("GET /release.zip") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            zb.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&zb).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::from_local_app_data(tmp.path()).unwrap();
        paths.ensure_dirs().unwrap();
        let token = load_or_create_auth_token(&paths.auth_key_path()).unwrap();
        let storage = Arc::new(Mutex::new(AgentStorage::open_from_paths(&paths).unwrap()));
        let diag = Arc::new(DiagnosticBuffer::new());
        let assets = Arc::new(
            AssetManager::new(paths.clone(), AssetCatalog::default(), Arc::clone(&diag)).unwrap(),
        );
        let fetcher = Arc::new(
            LyricsFetcher::with_clients(
                None,
                LyricsFetcherConfig {
                    netease_base_url: None,
                    qq_base_url: None,
                    ..LyricsFetcherConfig::default()
                },
            )
            .unwrap(),
        );
        let lrclib = Arc::new(LrclibClient::new().unwrap());
        let audio = Arc::new(
            AudioDownloader::new(AudioDownloaderConfig::from_runtime_paths(&paths)).unwrap(),
        );
        let orchestrator = SyncOrchestrator::with_dependencies(
            paths.clone(),
            Arc::clone(&storage),
            assets,
            fetcher,
            lrclib,
            audio,
            Arc::clone(&diag),
            OrchestratorConfig::default(),
        );
        let launched = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let launched_ref = Arc::clone(&launched);
        let updater = UpdateManager::with_config(
            paths,
            format!("http://{mock_addr}/update.json"),
            "0.1.0".to_owned(),
            None,
            Arc::clone(&diag),
            Arc::new(move |_, _, _| {
                launched_ref.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            }),
        )
        .unwrap();

        let bound = BoundLoopbackServer::bind_ephemeral().await.unwrap();
        let port = bound.port();
        let state = Arc::new(ServerState {
            auth_token: token.clone(),
            port,
            storage,
            orchestrator,
            updater,
            diag,
            on_settings_changed: Mutex::new(None),
            inflight_translations: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        });
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        tokio::spawn(async move {
            bound.serve(state, shutdown_rx).await;
        });

        let base = format!("http://127.0.0.1:{port}");
        let client = Client::new();

        // 1. POST /update/install rejects foreign Origin even with valid token -> 403
        let bad_origin = client
            .post(format!("{base}/update/install"))
            .header(TOKEN_HEADER, &token)
            .header(ORIGIN, "https://evil.example.com")
            .send()
            .await
            .unwrap();
        assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

        // 2. POST /update/check populates update_available in both GET /update and GET /health
        let checked: UpdateStateResponse = client
            .post(format!("{base}/update/check"))
            .header(TOKEN_HEADER, &token)
            .header(ORIGIN, ALLOWED_SPOTIFY_ORIGIN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(checked.ok);
        assert_eq!(
            checked.update_available.as_ref().map(|u| u.version.as_str()),
            Some("0.9.0")
        );

        let health: HealthResponse = client
            .get(format!("{base}/health"))
            .header(TOKEN_HEADER, &token)
            .header(ORIGIN, ALLOWED_SPOTIFY_ORIGIN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            health.update_available.as_ref().map(|u| u.version.as_str()),
            Some("0.9.0")
        );
        assert_eq!(health.update_status, UpdateStatus::Idle);

        // 3. POST /update/install with trusted Origin + valid token kicks off download -> extract -> apply
        let started: StartUpdateResponse = client
            .post(format!("{base}/update/install"))
            .header(TOKEN_HEADER, &token)
            .header(ORIGIN, ALLOWED_SPOTIFY_ORIGIN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(started.ok);
        assert!(started.started);

        for _ in 0..40 {
            if launched.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            launched.load(std::sync::atomic::Ordering::SeqCst),
            "POST /update/install should complete verified download, extraction, and launcher call"
        );

        let after: UpdateStateResponse = client
            .get(format!("{base}/update"))
            .header(TOKEN_HEADER, &token)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(after.update_status, UpdateStatus::Applying);

        let _ = shutdown_tx.send(true);
        mock_task.abort();
    }
}
