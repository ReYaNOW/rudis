//! Server configuration, HKDF/AEAD cryptography, and external service traits.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
use chacha20poly1305::aead::Aead;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use futures_util::future::BoxFuture;
use hkdf::Hkdf;
use rand::RngCore;
use rand::rngs::OsRng;
use rudis_proto::ServerWsFrame;
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

/// Domain separation label for the HS256 access-token signing key.
const HKDF_INFO_JWT_HS256: &[u8] = b"jwt-hs256";
/// Domain separation label for the ChaCha20-Poly1305 static-invite AEAD key.
const HKDF_INFO_INVITE_AEAD: &[u8] = b"invite-chacha20poly1305";

/// RFC 4648 base32 alphabet (uppercase ASCII, 5 bits per character).
const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// Installs the `rustls` ring crypto provider idempotently.
pub fn init_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Errors produced when loading server configuration or deriving keys.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("missing required environment variable: {0}")]
    MissingEnv(&'static str),

    #[error("invalid {name}: {detail}")]
    InvalidEnv { name: &'static str, detail: String },

    #[error("RUDIS_MASTER_SECRET must be exactly 32 bytes encoded as hex or base64")]
    InvalidMasterSecret,

    #[error("HKDF key derivation failed")]
    KeyDerivation,

    #[error("invite encryption failed")]
    EncryptFailed,

    #[error("invite decryption failed")]
    DecryptFailed,
}

/// Parsed IPv4 or IPv6 CIDR network range for `TRUSTED_PROXY_CIDRS`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpCidr {
    V4 { network: u32, prefix: u8 },
    V6 { network: u128, prefix: u8 },
}

impl IpCidr {
    /// Parses a CIDR string such as `"172.16.0.0/12"` or `"127.0.0.1/32"` or `"::1/128"`.
    pub fn parse(raw: &str) -> Result<Self, ConfigError> {
        let trimmed = raw.trim();
        let (addr_str, prefix_str) =
            trimmed
                .split_once('/')
                .ok_or_else(|| ConfigError::InvalidEnv {
                    name: "TRUSTED_PROXY_CIDRS",
                    detail: format!("missing '/' in CIDR '{trimmed}'"),
                })?;
        let ip: IpAddr = addr_str.parse().map_err(|_| ConfigError::InvalidEnv {
            name: "TRUSTED_PROXY_CIDRS",
            detail: format!("invalid IP address '{addr_str}'"),
        })?;
        let prefix: u8 = prefix_str.parse().map_err(|_| ConfigError::InvalidEnv {
            name: "TRUSTED_PROXY_CIDRS",
            detail: format!("invalid prefix length '{prefix_str}'"),
        })?;
        match ip {
            IpAddr::V4(v4) => {
                if prefix > 32 {
                    return Err(ConfigError::InvalidEnv {
                        name: "TRUSTED_PROXY_CIDRS",
                        detail: format!("IPv4 prefix {prefix} > 32"),
                    });
                }
                let mask = ipv4_mask(prefix);
                Ok(Self::V4 {
                    network: u32::from(v4) & mask,
                    prefix,
                })
            }
            IpAddr::V6(v6) => {
                if prefix > 128 {
                    return Err(ConfigError::InvalidEnv {
                        name: "TRUSTED_PROXY_CIDRS",
                        detail: format!("IPv6 prefix {prefix} > 128"),
                    });
                }
                let mask = ipv6_mask(prefix);
                Ok(Self::V6 {
                    network: u128::from(v6) & mask,
                    prefix,
                })
            }
        }
    }

    /// Returns `true` if `ip` belongs to this CIDR range.
    #[must_use]
    pub fn contains(self, ip: IpAddr) -> bool {
        match (self, ip) {
            (Self::V4 { network, prefix }, IpAddr::V4(v4)) => {
                (u32::from(v4) & ipv4_mask(prefix)) == network
            }
            (Self::V6 { network, prefix }, IpAddr::V6(v6)) => {
                (u128::from(v6) & ipv6_mask(prefix)) == network
            }
            (Self::V4 { network, prefix }, IpAddr::V6(v6)) => v6
                .to_ipv4_mapped()
                .is_some_and(|v4| (u32::from(v4) & ipv4_mask(prefix)) == network),
            (Self::V6 { .. }, IpAddr::V4(_)) => false,
        }
    }
}

const fn ipv4_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    }
}

const fn ipv6_mask(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    }
}

/// Parses a comma-separated list of CIDR ranges.
pub fn parse_trusted_proxy_cidrs(raw: &str) -> Result<Vec<IpCidr>, ConfigError> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.push(IpCidr::parse(trimmed)?);
    }
    Ok(out)
}

/// Runtime configuration loaded from environment variables.
#[derive(Clone)]
pub struct ServerConfig {
    pub bind_addr: SocketAddr,
    pub webhook_bind_addr: SocketAddr,
    pub database_url: String,
    pub server_name: String,
    pub master_secret: [u8; 32],
    pub trusted_proxy_cidrs: Vec<IpCidr>,
    pub livekit_public_url: String,
    pub livekit_internal_url: String,
    pub livekit_api_key: String,
    pub livekit_api_secret: String,
    pub storage_dir: PathBuf,
    pub releases_dir: Option<PathBuf>,
    pub klipy_api_key: Option<String>,
    pub klipy_base_url: String,
    pub klipy_allowed_hosts: Vec<String>,
    pub klipy_allow_insecure_http: bool,
    pub log_format: crate::logging::LogFormat,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("bind_addr", &self.bind_addr)
            .field("webhook_bind_addr", &self.webhook_bind_addr)
            .field("database_url", &"[REDACTED]")
            .field("server_name", &self.server_name)
            .field("master_secret", &"[REDACTED]")
            .field("trusted_proxy_cidrs", &self.trusted_proxy_cidrs)
            .field("livekit_public_url", &self.livekit_public_url)
            .field("livekit_internal_url", &self.livekit_internal_url)
            .field("livekit_api_key", &self.livekit_api_key)
            .field("livekit_api_secret", &"[REDACTED]")
            .field("storage_dir", &self.storage_dir)
            .field("releases_dir", &self.releases_dir)
            .field(
                "klipy_api_key",
                &self.klipy_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .field("klipy_base_url", &self.klipy_base_url)
            .field("klipy_allowed_hosts", &self.klipy_allowed_hosts)
            .field("klipy_allow_insecure_http", &self.klipy_allow_insecure_http)
            .field("log_format", &self.log_format)
            .finish()
    }
}

/// Parses an optional `RUDIS_RELEASES_DIR` environment value.
///
/// Returns `None` when unset, empty, or whitespace-only; otherwise returns the
/// trimmed path.
#[must_use]
pub fn parse_releases_dir_env(val: Option<&str>) -> Option<PathBuf> {
    val.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

impl ServerConfig {
    /// Loads server configuration from process environment variables.
    ///
    /// Fails closed if `DATABASE_URL` or `RUDIS_MASTER_SECRET` is missing or invalid.
    pub fn from_env() -> Result<Self, ConfigError> {
        let database_url =
            std::env::var("DATABASE_URL").map_err(|_| ConfigError::MissingEnv("DATABASE_URL"))?;
        if database_url.trim().is_empty() {
            return Err(ConfigError::MissingEnv("DATABASE_URL"));
        }

        let master_raw = std::env::var("RUDIS_MASTER_SECRET")
            .map_err(|_| ConfigError::MissingEnv("RUDIS_MASTER_SECRET"))?;
        let master_secret = parse_master_secret(&master_raw)?;

        let bind_addr = match std::env::var("RUDIS_BIND_ADDR") {
            Ok(raw) if !raw.trim().is_empty() => {
                raw.trim().parse().map_err(|_| ConfigError::InvalidEnv {
                    name: "RUDIS_BIND_ADDR",
                    detail: format!("invalid socket address '{raw}'"),
                })?
            }
            _ => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080)),
        };

        let webhook_bind_addr = match std::env::var("RUDIS_WEBHOOK_BIND_ADDR") {
            Ok(raw) if !raw.trim().is_empty() => {
                raw.trim().parse().map_err(|_| ConfigError::InvalidEnv {
                    name: "RUDIS_WEBHOOK_BIND_ADDR",
                    detail: format!("invalid socket address '{raw}'"),
                })?
            }
            _ => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 3001)),
        };

        let server_name = std::env::var("RUDIS_SERVER_NAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Rudis".to_owned());

        let trusted_proxy_cidrs = match std::env::var("TRUSTED_PROXY_CIDRS") {
            Ok(raw) => parse_trusted_proxy_cidrs(&raw)?,
            Err(_) => Vec::new(),
        };

        let livekit_public_url = std::env::var("LIVEKIT_PUBLIC_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "ws://localhost:7880".to_owned());

        let livekit_internal_url = std::env::var("LIVEKIT_INTERNAL_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "http://127.0.0.1:7880".to_owned());

        let livekit_api_key = std::env::var("LIVEKIT_API_KEY").unwrap_or_default();
        let livekit_api_secret = std::env::var("LIVEKIT_API_SECRET").unwrap_or_default();

        let storage_dir = std::env::var("RUDIS_STORAGE_DIR")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map_or_else(|| PathBuf::from("./data/attachments"), PathBuf::from);

        let releases_dir =
            parse_releases_dir_env(std::env::var("RUDIS_RELEASES_DIR").ok().as_deref());

        let klipy_api_key = std::env::var("RUDIS_KLIPY_API_KEY")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::env::var("KLIPY_API_KEY")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            });

        let klipy_base_url = std::env::var("RUDIS_KLIPY_BASE_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://api.klipy.com".to_owned());

        let klipy_allowed_hosts = vec!["klipy.com".to_owned()];
        let klipy_allow_insecure_http = false;
        let log_format = crate::logging::LogFormat::from_env();

        Ok(Self {
            bind_addr,
            webhook_bind_addr,
            database_url,
            server_name,
            master_secret,
            trusted_proxy_cidrs,
            livekit_public_url,
            livekit_internal_url,
            livekit_api_key,
            livekit_api_secret,
            storage_dir,
            releases_dir,
            klipy_api_key,
            klipy_base_url,
            klipy_allowed_hosts,
            klipy_allow_insecure_http,
            log_format,
        })
    }

    /// Creates a deterministic test configuration with an explicit master secret
    /// and optional trusted proxy CIDRs.
    #[must_use]
    pub fn for_test(master_secret: [u8; 32], trusted_proxy_cidrs: Vec<IpCidr>) -> Self {
        Self {
            bind_addr: SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
            webhook_bind_addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            database_url: String::new(),
            server_name: "Rudis Test".to_owned(),
            master_secret,
            trusted_proxy_cidrs,
            livekit_public_url: "ws://localhost:7880".to_owned(),
            livekit_internal_url: "http://127.0.0.1:7880".to_owned(),
            livekit_api_key: "test-key".to_owned(),
            livekit_api_secret: "test-secret".to_owned(),
            storage_dir: PathBuf::from("/tmp/rudis-test-attachments"),
            releases_dir: None,
            klipy_api_key: None,
            klipy_base_url: "https://api.klipy.com".to_owned(),
            klipy_allowed_hosts: vec!["klipy.com".to_owned()],
            klipy_allow_insecure_http: false,
            log_format: crate::logging::LogFormat::Text,
        }
    }
}

/// Parses a 32-byte `RUDIS_MASTER_SECRET` from 64-char hex or base64 (standard/URL-safe).
pub fn parse_master_secret(raw: &str) -> Result<[u8; 32], ConfigError> {
    let trimmed = raw.trim();
    if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        let mut out = [0u8; 32];
        for (i, chunk) in trimmed.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            let hi = hex_nibble(chunk[0]).ok_or(ConfigError::InvalidMasterSecret)?;
            let lo = hex_nibble(chunk[1]).ok_or(ConfigError::InvalidMasterSecret)?;
            out[i] = (hi << 4) | lo;
        }
        return Ok(out);
    }

    for engine in [&STANDARD, &STANDARD_NO_PAD, &URL_SAFE, &URL_SAFE_NO_PAD] {
        if let Ok(bytes) = engine.decode(trimmed)
            && bytes.len() == 32
        {
            let mut out = [0u8; 32];
            out.copy_from_slice(&bytes);
            return Ok(out);
        }
    }

    Err(ConfigError::InvalidMasterSecret)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Independent cryptographic keys derived via HKDF-SHA256 from `RUDIS_MASTER_SECRET`.
#[derive(Clone)]
pub struct CryptoKeys {
    jwt_hs256: [u8; 32],
    invite_aead: [u8; 32],
}

impl std::fmt::Debug for CryptoKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CryptoKeys")
            .field("jwt_hs256", &"[REDACTED]")
            .field("invite_aead", &"[REDACTED]")
            .finish()
    }
}

impl CryptoKeys {
    /// Derives `jwt-hs256` and `invite-chacha20poly1305` keys from the 32-byte master secret.
    pub fn derive(master_secret: &[u8; 32]) -> Result<Self, ConfigError> {
        let hk = Hkdf::<Sha256>::new(None, master_secret);
        let mut jwt_hs256 = [0u8; 32];
        let mut invite_aead = [0u8; 32];
        hk.expand(HKDF_INFO_JWT_HS256, &mut jwt_hs256)
            .map_err(|_| ConfigError::KeyDerivation)?;
        hk.expand(HKDF_INFO_INVITE_AEAD, &mut invite_aead)
            .map_err(|_| ConfigError::KeyDerivation)?;
        Ok(Self {
            jwt_hs256,
            invite_aead,
        })
    }

    /// Returns the 32-byte key used to sign/verify HS256 access JWTs.
    #[must_use]
    pub const fn jwt_hs256_key(&self) -> &[u8; 32] {
        &self.jwt_hs256
    }

    /// Encrypts a plaintext invite code using ChaCha20-Poly1305 with a fresh random 12-byte nonce.
    pub fn encrypt_invite(&self, plaintext: &str) -> Result<(Vec<u8>, [u8; 12]), ConfigError> {
        let cipher = ChaCha20Poly1305::new(&self.invite_aead.into());
        let mut nonce_bytes = [0u8; 12];
        OsRng.fill_bytes(&mut nonce_bytes);
        let nonce = Nonce::from_slice(&nonce_bytes);
        let ciphertext = cipher
            .encrypt(nonce, plaintext.as_bytes())
            .map_err(|_| ConfigError::EncryptFailed)?;
        Ok((ciphertext, nonce_bytes))
    }

    /// Decrypts a stored invite code using ChaCha20-Poly1305.
    pub fn decrypt_invite(
        &self,
        ciphertext: &[u8],
        nonce_bytes: &[u8],
    ) -> Result<String, ConfigError> {
        if nonce_bytes.len() != 12 {
            return Err(ConfigError::DecryptFailed);
        }
        let cipher = ChaCha20Poly1305::new(&self.invite_aead.into());
        let nonce = Nonce::from_slice(nonce_bytes);
        let plaintext = cipher
            .decrypt(nonce, ciphertext)
            .map_err(|_| ConfigError::DecryptFailed)?;
        String::from_utf8(plaintext).map_err(|_| ConfigError::DecryptFailed)
    }
}

/// Generates a cryptographically secure invite code with 160 bits of entropy
/// formatted as 8 hyphen-separated 4-char RFC 4648 base32 groups (39 chars total).
#[must_use]
pub fn generate_invite_code() -> String {
    let mut raw = [0u8; 20];
    OsRng.fill_bytes(&mut raw);
    encode_base32_grouped(&raw)
}

/// Encodes 20 bytes (160 bits) into 32 base32 chars grouped as `XXXX-XXXX-...`.
fn encode_base32_grouped(bytes: &[u8; 20]) -> String {
    let mut out = String::with_capacity(39);
    let mut char_idx = 0usize;
    for chunk in bytes.as_chunks::<5>().0 {
        let v = (u64::from(chunk[0]) << 32)
            | (u64::from(chunk[1]) << 24)
            | (u64::from(chunk[2]) << 16)
            | (u64::from(chunk[3]) << 8)
            | u64::from(chunk[4]);
        for shift in [35, 30, 25, 20, 15, 10, 5, 0] {
            if char_idx > 0 && char_idx.is_multiple_of(4) {
                out.push('-');
            }
            let idx = ((v >> shift) & 0x1F) as usize;
            out.push(char::from(BASE32_ALPHABET[idx]));
            char_idx += 1;
        }
    }
    out
}

/// Computes the SHA-256 digest of a UTF-8 string (tokens, canonical invite codes).
#[must_use]
pub fn sha256_bytes(input: &str) -> [u8; 32] {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Constant-time equality comparison for two byte slices of equal length.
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

/// Builds a non-secret preview of an invite code (e.g. `ABCD...WXYZ`).
#[must_use]
pub fn invite_code_preview(canonical: &str) -> String {
    let chars: Vec<char> = canonical.chars().collect();
    if chars.len() <= 8 {
        return "***".to_owned();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}...{suffix}")
}

/// Abstraction over the LiveKit server HTTP Twirp API.
pub trait LiveKitClient: Send + Sync {
    /// Checks whether the LiveKit server is reachable and healthy.
    fn is_healthy(&self) -> BoxFuture<'_, bool>;

    /// Removes a participant identity from a LiveKit room.
    fn remove_participant<'a>(
        &'a self,
        room: &'a str,
        identity: &'a str,
    ) -> BoxFuture<'a, Result<(), String>>;

    /// Deletes a LiveKit room and disconnects all remaining participants.
    fn delete_room<'a>(&'a self, room: &'a str) -> BoxFuture<'a, Result<(), String>>;

    /// Lists active participant identities currently inside a LiveKit room.
    fn list_participants<'a>(&'a self, room: &'a str)
    -> BoxFuture<'a, Result<Vec<String>, String>>;
}

/// No-op [`LiveKitClient`] implementation used as a default stub and in tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopLiveKitClient {
    pub healthy: bool,
}

impl NoopLiveKitClient {
    /// Creates a no-op LiveKit client reporting healthy status.
    #[must_use]
    pub const fn healthy() -> Self {
        Self { healthy: true }
    }

    /// Creates a no-op LiveKit client reporting degraded status.
    #[must_use]
    pub const fn degraded() -> Self {
        Self { healthy: false }
    }
}

impl LiveKitClient for NoopLiveKitClient {
    fn is_healthy(&self) -> BoxFuture<'_, bool> {
        let healthy = self.healthy;
        Box::pin(async move { healthy })
    }

    fn remove_participant<'a>(
        &'a self,
        _room: &'a str,
        _identity: &'a str,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn delete_room<'a>(&'a self, _room: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn list_participants<'a>(
        &'a self,
        _room: &'a str,
    ) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// Abstraction over the WebSocket event fan-out and presence hub.
pub trait EventHub: Send + Sync {
    /// Publishes a frame to all active subscribers of `chat_id`.
    fn publish_chat_event(&self, chat_id: Uuid, frame: ServerWsFrame) -> BoxFuture<'_, ()>;

    /// Publishes a frame to all active connections of `user_id`.
    fn publish_user_event(&self, user_id: Uuid, frame: ServerWsFrame) -> BoxFuture<'_, ()>;

    /// Publishes an ephemeral frame to all currently connected online users.
    fn publish_global(&self, _frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    /// Registers `user_id` as a live subscriber of `chat_id`.
    fn add_chat_member(&self, chat_id: Uuid, user_id: Uuid) -> BoxFuture<'_, ()>;

    /// Removes `user_id` from live subscriptions of `chat_id`.
    fn remove_chat_member(&self, chat_id: Uuid, user_id: Uuid) -> BoxFuture<'_, ()>;

    /// Notifies and disconnects active WS sessions for `user_id`.
    fn revoke_sessions(&self, user_id: Uuid, session_ids: Vec<Uuid>) -> BoxFuture<'_, ()>;

    /// Returns the list of currently online user IDs.
    fn online_user_ids(&self) -> BoxFuture<'_, Vec<Uuid>> {
        Box::pin(async { Vec::new() })
    }
}

/// No-op [`EventHub`] implementation used before WS fan-out is wired and in tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoopEventHub;

impl EventHub for NoopEventHub {
    fn publish_chat_event(&self, _chat_id: Uuid, _frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn publish_user_event(&self, _user_id: Uuid, _frame: ServerWsFrame) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn add_chat_member(&self, _chat_id: Uuid, _user_id: Uuid) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn remove_chat_member(&self, _chat_id: Uuid, _user_id: Uuid) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn revoke_sessions(&self, _user_id: Uuid, _session_ids: Vec<Uuid>) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn master_secret_parses_hex_and_base64_and_rejects_bad_lengths() {
        let secret = [0xABu8; 32];
        let hex_str = "ab".repeat(32);
        assert_eq!(parse_master_secret(&hex_str).unwrap(), secret);

        let b64_std = STANDARD.encode(secret);
        assert_eq!(parse_master_secret(&b64_std).unwrap(), secret);

        let b64_url = URL_SAFE_NO_PAD.encode(secret);
        assert_eq!(parse_master_secret(&b64_url).unwrap(), secret);

        assert!(parse_master_secret("").is_err());
        assert!(parse_master_secret("deadbeef").is_err());
        assert!(parse_master_secret(&"zz".repeat(32)).is_err());
        assert!(parse_master_secret(&STANDARD.encode([1u8; 16])).is_err());
    }

    #[test]
    fn hkdf_derives_distinct_keys_and_aead_roundtrips() {
        let secret = [0x42u8; 32];
        let keys = CryptoKeys::derive(&secret).unwrap();
        assert_ne!(keys.jwt_hs256, keys.invite_aead);

        let code = generate_invite_code();
        let canonical = rudis_proto::canonicalize_invite_code(&code).unwrap();
        assert_eq!(canonical, code);
        assert_eq!(code.len(), 39);

        let (ct1, nonce1) = keys.encrypt_invite(&code).unwrap();
        let (ct2, nonce2) = keys.encrypt_invite(&code).unwrap();
        assert_ne!(nonce1, nonce2, "fresh 12-byte nonce per encryption");
        assert_ne!(ct1, ct2);

        assert_eq!(keys.decrypt_invite(&ct1, &nonce1).unwrap(), code);
        assert_eq!(keys.decrypt_invite(&ct2, &nonce2).unwrap(), code);

        // Wrong nonce or tampered ciphertext must fail.
        assert!(keys.decrypt_invite(&ct1, &nonce2).is_err());
        assert!(keys.decrypt_invite(&ct1, &[0u8; 8]).is_err());

        let other_keys = CryptoKeys::derive(&[0x99u8; 32]).unwrap();
        assert!(other_keys.decrypt_invite(&ct1, &nonce1).is_err());
    }

    #[test]
    fn ip_cidr_matching_handles_v4_v6_and_mapped() {
        let cidrs = parse_trusted_proxy_cidrs("172.16.0.0/12, 127.0.0.1/32, ::1/128").unwrap();
        assert_eq!(cidrs.len(), 3);
        assert!(cidrs[0].contains("172.20.0.5".parse().unwrap()));
        assert!(!cidrs[0].contains("172.32.0.1".parse().unwrap()));
        assert!(cidrs[1].contains("127.0.0.1".parse().unwrap()));
        assert!(cidrs[1].contains("::ffff:127.0.0.1".parse().unwrap()));
        assert!(cidrs[2].contains("::1".parse().unwrap()));
        assert!(IpCidr::parse("10.0.0.1/33").is_err());
        assert!(IpCidr::parse("not-an-ip/24").is_err());
    }
}
