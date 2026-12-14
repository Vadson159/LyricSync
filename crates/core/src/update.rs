//! GitHub Releases update manifest schema, SemVer comparison, SHA-256 verification, and optional
//! Ed25519 release signature verification for LyricSync.
//!
//! Fetches `https://github.com/{GITHUB_REPO}/releases/latest/download/update.json` directly so
//! update checks never hit GitHub's 60 req/hr unauthenticated REST API rate limit.

use std::fmt::Write as _;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use ed25519_dalek::{Signature, VerifyingKey};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Single central GitHub repository identifier (`owner/repo`) used for release update checks.
pub const GITHUB_REPO: &str = "Vadson159/LyricSync";

/// Environment variable allowing a local/test override of the `update.json` manifest URL.
pub const UPDATE_URL_ENV_VAR: &str = "LYRICSYNC_UPDATE_URL";

/// Optional base64-encoded 32-byte Ed25519 public key used to verify `UpdateManifest::signature`.
///
/// When `Some(...)`, every downloaded manifest MUST carry a valid Ed25519 signature over
/// [`UpdateManifest::canonical_signing_message`] (`"{version}|{download_url}|{sha256}"`).
/// When `None`, SHA-256 verification over the downloaded archive is still strictly enforced.
pub const RELEASE_PUBLIC_KEY_B64: Option<&str> = None;

/// Returns the default direct GitHub Releases download URL for `update.json`
/// (zero GitHub REST API rate limits).
#[must_use]
pub fn default_update_manifest_url() -> String {
    format!("https://github.com/{GITHUB_REPO}/releases/latest/download/update.json")
}

/// Resolves the active `update.json` URL, honoring `LYRICSYNC_UPDATE_URL` when set and non-empty.
#[must_use]
pub fn resolve_update_manifest_url() -> String {
    let override_url = std::env::var(UPDATE_URL_ENV_VAR).ok();
    resolve_update_manifest_url_from(override_url.as_deref())
}

/// Pure helper resolving the `update.json` URL from an optional override string.
#[must_use]
pub fn resolve_update_manifest_url_from(override_url: Option<&str>) -> String {
    if let Some(raw) = override_url {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    default_update_manifest_url()
}

/// Release metadata schema published as `update.json` on GitHub Releases.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    /// Semantic version string (e.g. `"0.2.0"`).
    pub version: String,
    /// Git release tag (e.g. `"v0.2.0"`).
    pub tag: String,
    /// ISO-8601 UTC publication timestamp.
    pub published_at: String,
    /// Short human-readable changelog summary.
    pub notes: String,
    /// Direct URL to the Windows x64 release `.zip`.
    pub download_url: String,
    /// Lowercase (or case-insensitive) 64-char hex SHA-256 digest of the release `.zip`.
    pub sha256: String,
    /// Exact byte size of the release `.zip`.
    pub size_bytes: u64,
    /// Optional base64-encoded Ed25519 signature over `"{version}|{download_url}|{sha256}"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

impl UpdateManifest {
    /// Canonical UTF-8 payload covered by optional Ed25519 release signatures:
    /// `version|download_url|sha256`.
    #[must_use]
    pub fn canonical_signing_message(&self) -> String {
        format!(
            "{}|{}|{}",
            self.version.trim(),
            self.download_url.trim(),
            self.sha256.trim().to_ascii_lowercase()
        )
    }

    /// Converts this manifest into the lightweight public DTO surfaced by `/health` and `/update`.
    #[must_use]
    pub fn to_available_info(&self) -> UpdateAvailableInfo {
        UpdateAvailableInfo {
            version: normalize_version_display(&self.version),
            notes: self.notes.clone(),
        }
    }
}

/// Lightweight update summary returned in `GET /health` and `GET /update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateAvailableInfo {
    pub version: String,
    pub notes: String,
}

/// Current lifecycle state of the updater surfaced over loopback HTTP and in the system tray.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    Downloading {
        /// Download progress percentage in `0..=100`.
        progress: u8,
    },
    Extracting,
    Applying,
    Error {
        message: String,
    },
}

impl UpdateStatus {
    /// Convenience constructor for [`Self::Downloading`] clamping `progress` to `0..=100`.
    #[must_use]
    pub fn downloading(progress: u8) -> Self {
        Self::Downloading {
            progress: progress.min(100),
        }
    }

    /// Convenience constructor for [`Self::Error`].
    #[must_use]
    pub fn error(message: impl Into<String>) -> Self {
        Self::Error {
            message: message.into(),
        }
    }

    /// Returns `true` when an update installation step is actively running.
    #[must_use]
    pub const fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Checking | Self::Downloading { .. } | Self::Extracting | Self::Applying
        )
    }
}

/// Errors returned while validating manifests, hashes, or Ed25519 signatures.
#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("invalid manifest SemVer version: {0:?}")]
    InvalidManifestVersion(String),

    #[error("invalid or insecure download URL: {0:?}")]
    InvalidDownloadUrl(String),

    #[error("invalid SHA-256 hex digest in manifest: {0:?}")]
    InvalidSha256Format(String),

    #[error("SHA-256 mismatch: expected {expected}, got {actual}")]
    Sha256Mismatch { expected: String, actual: String },

    #[error("release public key is configured but manifest is missing `signature`")]
    MissingSignature,

    #[error("invalid Ed25519 public key configuration: {0}")]
    InvalidPublicKey(String),

    #[error("Ed25519 signature verification failed: {0}")]
    InvalidSignature(String),

    #[error("failed to parse update manifest JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Parses a SemVer string (tolerating a single leading `v` if followed by an ASCII digit).
///
/// Returns `None` for invalid or incomplete version strings.
#[must_use]
pub fn parse_semver(raw: &str) -> Option<Version> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = match trimmed.strip_prefix(['v', 'V']) {
        Some(rest) if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) => rest,
        _ => trimmed,
    };
    Version::parse(normalized).ok()
}

/// Normalizes a version string for display without a leading `v` (e.g. `"v0.2.0"` -> `"0.2.0"`).
#[must_use]
pub fn normalize_version_display(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.strip_prefix(['v', 'V']) {
        Some(rest) if rest.as_bytes().first().is_some_and(u8::is_ascii_digit) => rest.to_owned(),
        _ => trimmed.to_owned(),
    }
}

/// Compares `current` against `candidate` using strict SemVer ordering.
///
/// Returns `true` ONLY when both parse as valid SemVer and `candidate > current`.
/// Equal, older, or invalid versions always return `false`.
#[must_use]
pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let (Some(cur), Some(cand)) = (parse_semver(current), parse_semver(candidate)) else {
        return false;
    };
    cand > cur
}

/// Returns `true` when `manifest` is valid and represents a strictly newer SemVer than
/// `current_version`.
#[must_use]
pub fn is_update_available(current_version: &str, manifest: &UpdateManifest) -> bool {
    validate_manifest(manifest).is_ok() && is_newer_version(current_version, &manifest.version)
}

/// Returns `true` when `manifest` is valid and strictly newer than this build's
/// `env!("CARGO_PKG_VERSION")`.
#[must_use]
pub fn is_update_available_for_current(manifest: &UpdateManifest) -> bool {
    is_update_available(env!("CARGO_PKG_VERSION"), manifest)
}

/// Returns `true` when `hex` is a valid 64-character ASCII hexadecimal SHA-256 digest.
#[must_use]
pub fn is_valid_sha256_hex(hex: &str) -> bool {
    let trimmed = hex.trim();
    trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns `true` when `url` is an allowed update archive download URL (`https://`, or loopback
/// `http://127.0.0.1` / `http://localhost` exclusively for local testing).
#[must_use]
pub fn is_allowed_download_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return false;
    }
    if let Some(rest) = trimmed.strip_prefix("https://") {
        return !rest.is_empty();
    }
    if let Some(rest) = trimmed.strip_prefix("http://") {
        return rest.starts_with("127.0.0.1:")
            || rest.starts_with("127.0.0.1/")
            || rest.starts_with("localhost:")
            || rest.starts_with("localhost/");
    }
    false
}

/// Validates structural and security invariants of a deserialized [`UpdateManifest`].
pub fn validate_manifest(manifest: &UpdateManifest) -> Result<(), UpdateError> {
    if parse_semver(&manifest.version).is_none() {
        return Err(UpdateError::InvalidManifestVersion(
            manifest.version.clone(),
        ));
    }
    if !is_allowed_download_url(&manifest.download_url) {
        return Err(UpdateError::InvalidDownloadUrl(
            manifest.download_url.clone(),
        ));
    }
    if !is_valid_sha256_hex(&manifest.sha256) {
        return Err(UpdateError::InvalidSha256Format(manifest.sha256.clone()));
    }
    Ok(())
}

/// Parses and validates an [`UpdateManifest`] from JSON text.
pub fn parse_and_validate_manifest(json_str: &str) -> Result<UpdateManifest, UpdateError> {
    let manifest: UpdateManifest = serde_json::from_str(json_str)?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

/// Computes the lowercase 64-character hex SHA-256 digest of an in-memory byte slice.
#[must_use]
pub fn sha256_hex_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    encode_sha256_digest(&hasher.finalize())
}

/// Computes the lowercase 64-character hex SHA-256 digest of a file using streaming 64 KiB reads.
pub fn sha256_hex_file(path: &Path) -> Result<String, UpdateError> {
    let mut file = File::open(path).map_err(|source| UpdateError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|source| UpdateError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(encode_sha256_digest(&hasher.finalize()))
}

/// Verifies that `data` matches `expected_hex` (case-insensitive 64-char hex SHA-256).
pub fn verify_sha256_bytes(data: &[u8], expected_hex: &str) -> Result<(), UpdateError> {
    if !is_valid_sha256_hex(expected_hex) {
        return Err(UpdateError::InvalidSha256Format(expected_hex.to_owned()));
    }
    let expected = expected_hex.trim().to_ascii_lowercase();
    let actual = sha256_hex_bytes(data);
    if actual != expected {
        return Err(UpdateError::Sha256Mismatch { expected, actual });
    }
    Ok(())
}

/// Verifies that the file at `path` matches `expected_hex` (case-insensitive 64-char hex SHA-256).
pub fn verify_sha256_file(path: &Path, expected_hex: &str) -> Result<(), UpdateError> {
    if !is_valid_sha256_hex(expected_hex) {
        return Err(UpdateError::InvalidSha256Format(expected_hex.to_owned()));
    }
    let expected = expected_hex.trim().to_ascii_lowercase();
    let actual = sha256_hex_file(path)?;
    if actual != expected {
        return Err(UpdateError::Sha256Mismatch { expected, actual });
    }
    Ok(())
}

/// Verifies `manifest.signature` using Ed25519 when `public_key_b64` is configured (`Some`).
///
/// When `public_key_b64` is `None` (or empty), signature verification is disabled and `Ok(())` is
/// returned cleanly.
pub fn verify_manifest_signature(
    manifest: &UpdateManifest,
    public_key_b64: Option<&str>,
) -> Result<(), UpdateError> {
    let Some(pk_b64) = public_key_b64.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };

    let pk_raw = BASE64_STANDARD
        .decode(pk_b64)
        .map_err(|e| UpdateError::InvalidPublicKey(format!("base64 decode failed: {e}")))?;
    let pk_bytes: [u8; 32] = pk_raw.try_into().map_err(|v: Vec<u8>| {
        UpdateError::InvalidPublicKey(format!("expected 32-byte key, got {} bytes", v.len()))
    })?;
    let verifying_key = VerifyingKey::from_bytes(&pk_bytes)
        .map_err(|e| UpdateError::InvalidPublicKey(e.to_string()))?;

    let sig_b64 = manifest
        .signature
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(UpdateError::MissingSignature)?;

    let sig_raw = BASE64_STANDARD
        .decode(sig_b64)
        .map_err(|e| UpdateError::InvalidSignature(format!("base64 decode failed: {e}")))?;
    let sig_bytes: [u8; 64] = sig_raw.try_into().map_err(|v: Vec<u8>| {
        UpdateError::InvalidSignature(format!(
            "expected 64-byte signature, got {} bytes",
            v.len()
        ))
    })?;
    let signature = Signature::from_bytes(&sig_bytes);

    let message = manifest.canonical_signing_message();
    verifying_key
        .verify_strict(message.as_bytes(), &signature)
        .map_err(|e| UpdateError::InvalidSignature(e.to_string()))
}

fn encode_sha256_digest(digest: &[u8]) -> String {
    let mut hex = String::with_capacity(digest.len() * 2);
    for b in digest {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::{Signer as _, SigningKey};

    use super::*;

    fn sample_manifest(version: &str, sha256: &str) -> UpdateManifest {
        UpdateManifest {
            version: version.to_owned(),
            tag: format!("v{version}"),
            published_at: "2026-12-14T14:00:00Z".to_owned(),
            notes: "Bug fixes and faster alignment.".to_owned(),
            download_url: format!(
                "https://github.com/{GITHUB_REPO}/releases/download/v{version}/LyricSync-v{version}-win-x64.zip"
            ),
            sha256: sha256.to_owned(),
            size_bytes: 12_345_678,
            signature: None,
        }
    }

    #[test]
    fn semver_comparison_triggers_only_on_strictly_newer_valid_versions() {
        // Newer -> triggers update
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.1.0", "0.1.1"));
        assert!(is_newer_version("0.1.0", "1.0.0"));
        assert!(is_newer_version("0.1.0", "v0.2.0"));
        assert!(is_newer_version("0.2.0-beta.1", "0.2.0"));

        // Equal -> does NOT trigger
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "v0.2.0"));

        // Older -> does NOT trigger
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("1.0.0", "0.9.9"));
        assert!(!is_newer_version("0.2.0", "0.2.0-rc.1"));

        // Invalid -> safely ignored (returns false)
        assert!(!is_newer_version("0.1.0", ""));
        assert!(!is_newer_version("0.1.0", "not-a-version"));
        assert!(!is_newer_version("0.1.0", "0.2"));
        assert!(!is_newer_version("bad", "0.2.0"));
    }

    #[test]
    fn manifest_deserialization_and_validation() {
        let payload = b"lyricsync release zip bytes";
        let sha = sha256_hex_bytes(payload);
        let raw_json = format!(
            r#"{{
                "version": "0.2.0",
                "tag": "v0.2.0",
                "published_at": "2026-12-14T15:00:00Z",
                "notes": "Auto-updater and UI polish.",
                "download_url": "https://github.com/Vadson159/LyricSync/releases/download/v0.2.0/LyricSync-v0.2.0-win-x64.zip",
                "sha256": "{sha}",
                "size_bytes": {}
            }}"#,
            payload.len()
        );

        let manifest = parse_and_validate_manifest(&raw_json).unwrap();
        assert_eq!(manifest.version, "0.2.0");
        assert_eq!(manifest.tag, "v0.2.0");
        assert_eq!(manifest.size_bytes, payload.len() as u64);
        assert!(manifest.signature.is_none());
        assert!(is_update_available("0.1.0", &manifest));
        assert!(!is_update_available("0.2.0", &manifest));
        assert!(!is_update_available("0.2.1", &manifest));

        // Reject cleartext remote HTTP URLs (only HTTPS or local loopback test URLs allowed)
        let mut bad_url = manifest.clone();
        bad_url.download_url = "http://evil.example.com/release.zip".to_owned();
        assert!(matches!(
            validate_manifest(&bad_url),
            Err(UpdateError::InvalidDownloadUrl(_))
        ));

        // Allow loopback URL for local tests
        let mut local_url = manifest.clone();
        local_url.download_url = "http://127.0.0.1:49999/release.zip".to_owned();
        assert!(validate_manifest(&local_url).is_ok());

        // Reject malformed SHA-256
        let mut bad_sha = manifest;
        bad_sha.sha256 = "not-hex".to_owned();
        assert!(matches!(
            validate_manifest(&bad_sha),
            Err(UpdateError::InvalidSha256Format(_))
        ));
    }

    #[test]
    fn sha256_verification_passes_on_exact_match_and_rejects_tampering() {
        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("release.zip");
        let original = b"legitimate-lyricsync-release-archive-v0.2.0";
        std::fs::write(&zip_path, original).unwrap();

        let expected = sha256_hex_bytes(original);
        assert!(verify_sha256_bytes(original, &expected).is_ok());
        assert!(verify_sha256_file(&zip_path, &expected).is_ok());
        assert!(verify_sha256_file(&zip_path, &expected.to_ascii_uppercase()).is_ok());

        // Single-byte tamper MUST fail
        let mut tampered = original.to_vec();
        tampered[0] ^= 0x01;
        std::fs::write(&zip_path, &tampered).unwrap();
        assert!(matches!(
            verify_sha256_bytes(&tampered, &expected),
            Err(UpdateError::Sha256Mismatch { .. })
        ));
        assert!(matches!(
            verify_sha256_file(&zip_path, &expected),
            Err(UpdateError::Sha256Mismatch { .. })
        ));
    }

    #[test]
    fn optional_ed25519_signature_verification_accepts_valid_and_rejects_tampered() {
        let signing_key = SigningKey::from_bytes(&[42u8; 32]);
        let verifying_key = signing_key.verifying_key();
        let pk_b64 = BASE64_STANDARD.encode(verifying_key.to_bytes());

        let sha = sha256_hex_bytes(b"zip-payload");
        let mut manifest = sample_manifest("0.2.0", &sha);

        // When no public key is configured, unsigned manifests succeed.
        assert!(verify_manifest_signature(&manifest, None).is_ok());

        // When a public key IS configured, missing signature fails.
        assert!(matches!(
            verify_manifest_signature(&manifest, Some(&pk_b64)),
            Err(UpdateError::MissingSignature)
        ));

        // Valid signature over `version|download_url|sha256` passes.
        let sig = signing_key.sign(manifest.canonical_signing_message().as_bytes());
        manifest.signature = Some(BASE64_STANDARD.encode(sig.to_bytes()));
        assert!(verify_manifest_signature(&manifest, Some(&pk_b64)).is_ok());

        // Tampering with sha256 or download_url invalidates the signature.
        let mut tampered_manifest = manifest.clone();
        tampered_manifest.sha256 = sha256_hex_bytes(b"evil-payload");
        assert!(matches!(
            verify_manifest_signature(&tampered_manifest, Some(&pk_b64)),
            Err(UpdateError::InvalidSignature(_))
        ));

        let mut tampered_url = manifest;
        tampered_url.download_url = "https://attacker.example/evil.zip".to_owned();
        assert!(matches!(
            verify_manifest_signature(&tampered_url, Some(&pk_b64)),
            Err(UpdateError::InvalidSignature(_))
        ));
    }

    #[test]
    fn manifest_url_defaults_to_github_releases_latest_download_and_supports_override() {
        assert_eq!(
            default_update_manifest_url(),
            "https://github.com/Vadson159/LyricSync/releases/latest/download/update.json"
        );
        assert_eq!(
            resolve_update_manifest_url_from(None),
            "https://github.com/Vadson159/LyricSync/releases/latest/download/update.json"
        );
        assert_eq!(
            resolve_update_manifest_url_from(Some("   ")),
            "https://github.com/Vadson159/LyricSync/releases/latest/download/update.json"
        );
        assert_eq!(
            resolve_update_manifest_url_from(Some("http://127.0.0.1:8080/update.json")),
            "http://127.0.0.1:8080/update.json"
        );
    }
}
