//! Auto-update manifest protocol types, validation, and version evaluation.

use std::collections::BTreeMap;
use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

use chrono::{DateTime, Utc};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use url::{Host, Url};

/// Maximum accepted size of `manifest.json` in bytes (256 KiB).
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// Maximum accepted size of a single update artifact in bytes (256 MiB).
pub const MAX_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum accepted byte length of `release_notes` (4 KiB).
pub const MAX_RELEASE_NOTES_BYTES: usize = 4096;

/// Prefix for self-hosted local update artifact URLs served by `rudis-server`.
pub const LOCAL_ARTIFACT_PREFIX: &str = "/api/v1/updates/artifacts/";

/// Allowed platform target keys in `UpdateManifestDto::targets`.
pub const ALLOWED_TARGETS: &[&str] = &[
    "linux-x86_64",
    "linux-aarch64",
    "windows-x86_64",
    "windows-aarch64",
    "macos-aarch64",
    "macos-x86_64",
    "macos-universal",
];

const MAX_TARGETS: usize = 16;
const MAX_URL_BYTES: usize = 2048;
const MAX_FILENAME_BYTES: usize = 128;

/// Strict `MAJOR.MINOR.PATCH` application version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AppVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl AppVersion {
    /// Constructs a new `AppVersion`.
    #[must_use]
    pub const fn new(major: u64, minor: u64, patch: u64) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }
}

impl fmt::Display for AppVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn parse_version_component(part: &str, raw: &str) -> Result<u64, ManifestValidationError> {
    if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ManifestValidationError::InvalidVersion(raw.to_owned()));
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err(ManifestValidationError::InvalidVersion(raw.to_owned()));
    }
    part.parse::<u64>()
        .map_err(|_| ManifestValidationError::InvalidVersion(raw.to_owned()))
}

impl FromStr for AppVersion {
    type Err = ManifestValidationError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let mut parts = s.split('.');
        let major_str = parts
            .next()
            .ok_or_else(|| ManifestValidationError::InvalidVersion(s.to_owned()))?;
        let minor_str = parts
            .next()
            .ok_or_else(|| ManifestValidationError::InvalidVersion(s.to_owned()))?;
        let patch_str = parts
            .next()
            .ok_or_else(|| ManifestValidationError::InvalidVersion(s.to_owned()))?;
        if parts.next().is_some() {
            return Err(ManifestValidationError::InvalidVersion(s.to_owned()));
        }

        let major = parse_version_component(major_str, s)?;
        let minor = parse_version_component(minor_str, s)?;
        let patch = parse_version_component(patch_str, s)?;
        Ok(Self {
            major,
            minor,
            patch,
        })
    }
}

impl Serialize for AppVersion {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for AppVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct AppVersionVisitor;

        impl Visitor<'_> for AppVersionVisitor {
            type Value = AppVersion;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a version string in MAJOR.MINOR.PATCH format")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                AppVersion::from_str(value).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(AppVersionVisitor)
    }
}

/// Validation failures for `AppVersion`, artifact filenames, and `UpdateManifestDto`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ManifestValidationError {
    #[error("invalid version string: {0}")]
    InvalidVersion(String),
    #[error("unsupported manifest schema_version: {0}")]
    UnsupportedSchemaVersion(u32),
    #[error("min_supported_version ({min_supported}) cannot exceed version ({version})")]
    MinSupportedAboveVersion {
        min_supported: AppVersion,
        version: AppVersion,
    },
    #[error("release_notes exceeds maximum size ({len} > {max} bytes)")]
    ReleaseNotesTooLong { len: usize, max: usize },
    #[error("release_notes contains forbidden control characters")]
    ReleaseNotesControlChar,
    #[error("manifest targets map must not be empty")]
    EmptyTargets,
    #[error("manifest targets count ({count}) exceeds maximum ({max})")]
    TooManyTargets { count: usize, max: usize },
    #[error("unknown update target key: {0}")]
    UnknownTarget(String),
    #[error("invalid sha256 digest for target '{target}' field '{field}'")]
    InvalidSha256 { target: String, field: &'static str },
    #[error("invalid size_bytes ({size_bytes}) for target '{target}' field '{field}'")]
    InvalidSizeBytes {
        target: String,
        field: &'static str,
        size_bytes: u64,
    },
    #[error("invalid URL for target '{target}' field '{field}': {reason}")]
    InvalidUrl {
        target: String,
        field: &'static str,
        reason: &'static str,
    },
    #[error("invalid artifact filename: {0}")]
    InvalidArtifactFilename(&'static str),
    #[error(
        "incomplete installer metadata for target '{target}': all installer_* fields must be set or omitted together"
    )]
    IncompleteInstallerMetadata { target: String },
    #[error("url for target '{target}' must end with .zip")]
    InvalidTargetExtension { target: String },
    #[error("installer_url for target '{target}' must end with .exe")]
    InvalidInstallerExtension { target: String },
    #[error("local artifact '{filename}' is referenced with conflicting sha256 or size_bytes")]
    LocalArtifactCollision { filename: String },
}

/// Download metadata for a single platform target.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateTargetDto {
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installer_size_bytes: Option<u64>,
}

/// Signed/validated release manifest returned by `GET /api/v1/updates/manifest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifestDto {
    pub schema_version: u32,
    pub version: AppVersion,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_supported_version: Option<AppVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_notes: Option<String>,
    pub targets: BTreeMap<String, UpdateTargetDto>,
}

/// Outcome of comparing the running client version against an update manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateEvaluation {
    UpToDate,
    Available {
        mandatory: bool,
        target: UpdateTargetDto,
    },
    MandatoryUnsupportedPlatform,
}

/// Validates a local artifact filename (without directory separators).
pub fn validate_artifact_filename(name: &str) -> Result<(), ManifestValidationError> {
    if name.is_empty() || name.len() > MAX_FILENAME_BYTES {
        return Err(ManifestValidationError::InvalidArtifactFilename(
            "length must be 1..=128 bytes",
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(ManifestValidationError::InvalidArtifactFilename(
            "only ASCII [A-Za-z0-9._-] characters are allowed",
        ));
    }
    if name.starts_with('.') {
        return Err(ManifestValidationError::InvalidArtifactFilename(
            "must not start with '.'",
        ));
    }
    if name.contains("..") {
        return Err(ManifestValidationError::InvalidArtifactFilename(
            "must not contain '..'",
        ));
    }
    if name.eq_ignore_ascii_case("manifest.json") {
        return Err(ManifestValidationError::InvalidArtifactFilename(
            "manifest.json is reserved",
        ));
    }
    Ok(())
}

/// Normalizes CRLF (`\r\n`) and standalone CR (`\r`) line endings to LF (`\n`).
#[must_use]
pub fn normalize_release_notes(raw: &str) -> String {
    raw.replace("\r\n", "\n").replace('\r', "\n")
}

/// Evaluates whether an update is available or mandatory for `current` on `target_key`.
#[must_use]
pub fn evaluate_update(
    current: AppVersion,
    manifest: &UpdateManifestDto,
    target_key: &str,
) -> UpdateEvaluation {
    if manifest.version <= current {
        return UpdateEvaluation::UpToDate;
    }

    let mandatory = manifest.version.major > current.major
        || manifest
            .min_supported_version
            .is_some_and(|min| current < min);

    let resolved = manifest.targets.get(target_key).or_else(|| {
        target_key
            .starts_with("macos-")
            .then(|| manifest.targets.get("macos-universal"))
            .flatten()
    });

    match resolved {
        Some(target) => UpdateEvaluation::Available {
            mandatory,
            target: target.clone(),
        },
        None if mandatory => UpdateEvaluation::MandatoryUnsupportedPlatform,
        None => UpdateEvaluation::UpToDate,
    }
}

fn is_valid_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn has_exe_extension(path: &str) -> bool {
    let segment = path.rsplit('/').next().unwrap_or(path);
    segment.len() > 4
        && segment.is_char_boundary(segment.len() - 4)
        && segment[segment.len() - 4..].eq_ignore_ascii_case(".exe")
}

fn has_zip_extension(path: &str) -> bool {
    let segment = path.rsplit('/').next().unwrap_or(path);
    segment.len() > 4
        && segment.is_char_boundary(segment.len() - 4)
        && segment[segment.len() - 4..].eq_ignore_ascii_case(".zip")
}

fn validate_target_url<'a>(
    raw_url: &'a str,
    target: &str,
    field: &'static str,
    require_zip: bool,
    require_exe: bool,
) -> Result<Option<&'a str>, ManifestValidationError> {
    if raw_url.is_empty() || raw_url.len() > MAX_URL_BYTES {
        return Err(ManifestValidationError::InvalidUrl {
            target: target.to_owned(),
            field,
            reason: "URL must be 1..=2048 bytes",
        });
    }
    if raw_url
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(ManifestValidationError::InvalidUrl {
            target: target.to_owned(),
            field,
            reason: "URL must not contain whitespace or control characters",
        });
    }

    if let Some(filename) = raw_url.strip_prefix(LOCAL_ARTIFACT_PREFIX) {
        validate_artifact_filename(filename)?;
        if require_zip && !has_zip_extension(filename) {
            return Err(ManifestValidationError::InvalidTargetExtension {
                target: target.to_owned(),
            });
        }
        if require_exe && !has_exe_extension(filename) {
            return Err(ManifestValidationError::InvalidInstallerExtension {
                target: target.to_owned(),
            });
        }
        return Ok(Some(filename));
    }

    let parsed = Url::parse(raw_url).map_err(|_| ManifestValidationError::InvalidUrl {
        target: target.to_owned(),
        field,
        reason: "must be an absolute URL or /api/v1/updates/artifacts/<filename>",
    })?;

    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ManifestValidationError::InvalidUrl {
            target: target.to_owned(),
            field,
            reason: "URL userinfo is forbidden",
        });
    }

    let host = parsed
        .host()
        .ok_or_else(|| ManifestValidationError::InvalidUrl {
            target: target.to_owned(),
            field,
            reason: "URL must include a valid host",
        })?;

    match parsed.scheme() {
        "https" => {
            if parsed.host_str().is_none_or(str::is_empty) {
                return Err(ManifestValidationError::InvalidUrl {
                    target: target.to_owned(),
                    field,
                    reason: "URL must include a non-empty host",
                });
            }
        }
        "http" => {
            let is_loopback = match host {
                Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
                Host::Ipv4(ip) => ip == Ipv4Addr::LOCALHOST,
                Host::Ipv6(ip) => ip == Ipv6Addr::LOCALHOST,
            };
            if !is_loopback {
                return Err(ManifestValidationError::InvalidUrl {
                    target: target.to_owned(),
                    field,
                    reason: "http URLs are only allowed for loopback hosts",
                });
            }
        }
        _ => {
            return Err(ManifestValidationError::InvalidUrl {
                target: target.to_owned(),
                field,
                reason: "URL scheme must be https or loopback http",
            });
        }
    }

    if require_zip && !has_zip_extension(parsed.path()) {
        return Err(ManifestValidationError::InvalidTargetExtension {
            target: target.to_owned(),
        });
    }
    if require_exe && !has_exe_extension(parsed.path()) {
        return Err(ManifestValidationError::InvalidInstallerExtension {
            target: target.to_owned(),
        });
    }

    Ok(None)
}

impl UpdateManifestDto {
    /// Validates all protocol invariants of this manifest.
    pub fn validate(&self) -> Result<(), ManifestValidationError> {
        if self.schema_version != 1 {
            return Err(ManifestValidationError::UnsupportedSchemaVersion(
                self.schema_version,
            ));
        }

        if let Some(min_supported) = self.min_supported_version
            && min_supported > self.version
        {
            return Err(ManifestValidationError::MinSupportedAboveVersion {
                min_supported,
                version: self.version,
            });
        }

        if let Some(notes) = &self.release_notes {
            if notes.len() > MAX_RELEASE_NOTES_BYTES {
                return Err(ManifestValidationError::ReleaseNotesTooLong {
                    len: notes.len(),
                    max: MAX_RELEASE_NOTES_BYTES,
                });
            }
            if notes
                .chars()
                .any(|c| c == '\0' || (c.is_control() && !matches!(c, '\n' | '\r' | '\t')))
            {
                return Err(ManifestValidationError::ReleaseNotesControlChar);
            }
        }

        if self.targets.is_empty() {
            return Err(ManifestValidationError::EmptyTargets);
        }
        if self.targets.len() > MAX_TARGETS {
            return Err(ManifestValidationError::TooManyTargets {
                count: self.targets.len(),
                max: MAX_TARGETS,
            });
        }

        let mut local_artifacts: BTreeMap<&str, (&str, u64)> = BTreeMap::new();

        for (target_key, target) in &self.targets {
            if !ALLOWED_TARGETS.contains(&target_key.as_str()) {
                return Err(ManifestValidationError::UnknownTarget(target_key.clone()));
            }

            if !is_valid_sha256(&target.sha256) {
                return Err(ManifestValidationError::InvalidSha256 {
                    target: target_key.clone(),
                    field: "sha256",
                });
            }
            if target.size_bytes == 0 || target.size_bytes > MAX_ARTIFACT_BYTES {
                return Err(ManifestValidationError::InvalidSizeBytes {
                    target: target_key.clone(),
                    field: "size_bytes",
                    size_bytes: target.size_bytes,
                });
            }

            if let Some(filename) =
                validate_target_url(&target.url, target_key, "url", true, false)?
            {
                let meta = (target.sha256.as_str(), target.size_bytes);
                if let Some(&existing) = local_artifacts.get(filename) {
                    if existing != meta {
                        return Err(ManifestValidationError::LocalArtifactCollision {
                            filename: filename.to_owned(),
                        });
                    }
                } else {
                    local_artifacts.insert(filename, meta);
                }
            }

            match (
                target.installer_url.as_deref(),
                target.installer_sha256.as_deref(),
                target.installer_size_bytes,
            ) {
                (None, None, None) => {}
                (Some(inst_url), Some(inst_sha), Some(inst_size)) => {
                    if !is_valid_sha256(inst_sha) {
                        return Err(ManifestValidationError::InvalidSha256 {
                            target: target_key.clone(),
                            field: "installer_sha256",
                        });
                    }
                    if inst_size == 0 || inst_size > MAX_ARTIFACT_BYTES {
                        return Err(ManifestValidationError::InvalidSizeBytes {
                            target: target_key.clone(),
                            field: "installer_size_bytes",
                            size_bytes: inst_size,
                        });
                    }
                    if let Some(filename) =
                        validate_target_url(inst_url, target_key, "installer_url", false, true)?
                    {
                        let meta = (inst_sha, inst_size);
                        if let Some(&existing) = local_artifacts.get(filename) {
                            if existing != meta {
                                return Err(ManifestValidationError::LocalArtifactCollision {
                                    filename: filename.to_owned(),
                                });
                            }
                        } else {
                            local_artifacts.insert(filename, meta);
                        }
                    }
                }
                _ => {
                    return Err(ManifestValidationError::IncompleteInstallerMetadata {
                        target: target_key.clone(),
                    });
                }
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID_SHA_A: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const VALID_SHA_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

    fn sample_target() -> UpdateTargetDto {
        UpdateTargetDto {
            url: "/api/v1/updates/artifacts/rudis-0.2.0-linux-x86_64.zip".to_owned(),
            sha256: VALID_SHA_A.to_owned(),
            size_bytes: 1024,
            installer_url: None,
            installer_sha256: None,
            installer_size_bytes: None,
        }
    }

    fn sample_manifest() -> UpdateManifestDto {
        let mut targets = BTreeMap::new();
        targets.insert("linux-x86_64".to_owned(), sample_target());
        UpdateManifestDto {
            schema_version: 1,
            version: AppVersion::new(0, 2, 0),
            min_supported_version: Some(AppVersion::new(0, 1, 0)),
            published_at: None,
            release_notes: Some("Bug fixes\r\nand improvements".to_owned()),
            targets,
        }
    }

    #[test]
    fn app_version_parse_ord_and_string_serde() {
        let v0 = "0.0.0".parse::<AppVersion>().unwrap();
        let v1 = "0.1.0".parse::<AppVersion>().unwrap();
        let v2 = "0.1.10".parse::<AppVersion>().unwrap();
        let v3 = "1.0.0".parse::<AppVersion>().unwrap();
        assert!(v0 < v1 && v1 < v2 && v2 < v3);
        assert_eq!(v2.to_string(), "0.1.10");

        let json = serde_json::to_string(&v2).unwrap();
        assert_eq!(json, "\"0.1.10\"");
        let parsed: AppVersion = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, v2);

        // Negative parsing cases.
        for bad in [
            "",
            "1.0",
            "1.0.0.0",
            "01.0.0",
            "1.00.0",
            "1.0.01",
            "v1.0.0",
            " 1.0.0",
            "1.0.0 ",
            "1. 0.0",
            "1.0.0-rc1",
            "1.0.0+build",
            "+1.0.0",
            "-1.0.0",
            "1.0.a",
        ] {
            assert!(
                bad.parse::<AppVersion>().is_err(),
                "expected '{bad}' to be rejected"
            );
        }

        // Negative JSON inputs: non-string, garbage JSON, bad string.
        assert!(serde_json::from_str::<AppVersion>("123").is_err());
        assert!(
            serde_json::from_str::<AppVersion>("{\"major\":1,\"minor\":0,\"patch\":0}").is_err()
        );
        assert!(serde_json::from_str::<AppVersion>("null").is_err());
        assert!(serde_json::from_str::<AppVersion>("not json").is_err());
        assert!(serde_json::from_str::<AppVersion>("\"01.2.3\"").is_err());
        assert!(serde_json::from_str::<UpdateManifestDto>("not json").is_err());
        assert!(serde_json::from_str::<UpdateManifestDto>("42").is_err());
    }

    #[test]
    fn validate_artifact_filename_rules() {
        assert!(validate_artifact_filename("rudis-0.2.0-linux-x86_64.tar.gz").is_ok());
        assert!(validate_artifact_filename("Rudis_Setup-1.0.0.EXE").is_ok());
        assert!(validate_artifact_filename("a").is_ok());
        assert!(validate_artifact_filename(&"a".repeat(128)).is_ok());

        for bad in [
            "",
            &"a".repeat(129),
            ".hidden",
            "..",
            "a..b.zip",
            "dir/file.zip",
            "dir\\file.zip",
            "file name.zip",
            "file?v=1.zip",
            "file#frag.zip",
            "manifest.json",
            "MANIFEST.JSON",
            "Manifest.Json",
            "файл.zip",
        ] {
            assert!(
                validate_artifact_filename(bad).is_err(),
                "expected filename '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn manifest_validate_schema_version_min_supported_and_release_notes() {
        let valid = sample_manifest();
        assert!(valid.validate().is_ok());
        assert_eq!(
            normalize_release_notes("line1\r\nline2\rline3\nline4"),
            "line1\nline2\nline3\nline4"
        );

        let mut bad_schema = sample_manifest();
        bad_schema.schema_version = 2;
        assert_eq!(
            bad_schema.validate(),
            Err(ManifestValidationError::UnsupportedSchemaVersion(2))
        );

        let mut bad_min = sample_manifest();
        bad_min.min_supported_version = Some(AppVersion::new(0, 3, 0));
        assert!(matches!(
            bad_min.validate(),
            Err(ManifestValidationError::MinSupportedAboveVersion { .. })
        ));

        let mut too_long_notes = sample_manifest();
        too_long_notes.release_notes = Some("x".repeat(MAX_RELEASE_NOTES_BYTES + 1));
        assert!(matches!(
            too_long_notes.validate(),
            Err(ManifestValidationError::ReleaseNotesTooLong { .. })
        ));

        let mut exact_notes = sample_manifest();
        exact_notes.release_notes = Some("a\t\r\n".repeat(MAX_RELEASE_NOTES_BYTES / 4));
        assert!(exact_notes.validate().is_ok());

        for bad_note in ["hello\0world", "bell\x07note", "esc\x1b[31mred"] {
            let mut m = sample_manifest();
            m.release_notes = Some(bad_note.to_owned());
            assert_eq!(
                m.validate(),
                Err(ManifestValidationError::ReleaseNotesControlChar)
            );
        }

        let mut empty_targets = sample_manifest();
        empty_targets.targets.clear();
        assert_eq!(
            empty_targets.validate(),
            Err(ManifestValidationError::EmptyTargets)
        );

        let mut unknown_target = sample_manifest();
        unknown_target
            .targets
            .insert("freebsd-x86_64".to_owned(), sample_target());
        assert_eq!(
            unknown_target.validate(),
            Err(ManifestValidationError::UnknownTarget(
                "freebsd-x86_64".to_owned()
            ))
        );
    }

    #[test]
    fn manifest_validate_urls_sha_size_and_installer_triples() {
        // Allowed URL forms: local artifact, https, loopback http.
        for url in [
            "/api/v1/updates/artifacts/rudis-0.2.0.zip",
            "https://downloads.rudis.example/rudis-0.2.0.zip",
            "http://127.0.0.1:8080/rudis-0.2.0.zip",
            "http://localhost:8080/rudis-0.2.0.zip",
            "http://[::1]:8080/rudis-0.2.0.zip",
        ] {
            let mut m = sample_manifest();
            m.targets.get_mut("linux-x86_64").unwrap().url = url.to_owned();
            assert!(m.validate().is_ok(), "expected URL '{url}' to be accepted");
        }

        // Rejected URL forms: non-loopback http, userinfo, non-https schemes, bad local paths, spaces.
        for bad_url in [
            "",
            "http://example.com/rudis.zip",
            "http://192.168.1.10/rudis.zip",
            "https://user:pass@example.com/rudis.zip",
            "https://user@example.com/rudis.zip",
            "http://user@127.0.0.1:8080/rudis.zip",
            "file:///tmp/rudis.zip",
            "ftp://example.com/rudis.zip",
            "/other/path/rudis.zip",
            "/api/v1/updates/artifacts/manifest.json",
            "/api/v1/updates/artifacts/MANIFEST.JSON",
            "/api/v1/updates/artifacts/../secret.bin",
            " https://example.com/rudis.zip",
            &format!("https://example.com/{}", "a".repeat(2050)),
        ] {
            let mut m = sample_manifest();
            m.targets.get_mut("linux-x86_64").unwrap().url = bad_url.to_owned();
            assert!(
                m.validate().is_err(),
                "expected URL '{bad_url}' to be rejected"
            );
        }

        // SHA-256 must be 64 lowercase hex.
        for bad_sha in [
            "",
            "0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef",
            "0123456789abcdef",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
        ] {
            let mut m = sample_manifest();
            m.targets.get_mut("linux-x86_64").unwrap().sha256 = bad_sha.to_owned();
            assert!(matches!(
                m.validate(),
                Err(ManifestValidationError::InvalidSha256 { .. })
            ));
        }

        // Size bounds: 1..=MAX_ARTIFACT_BYTES.
        for bad_size in [0, MAX_ARTIFACT_BYTES + 1] {
            let mut m = sample_manifest();
            m.targets.get_mut("linux-x86_64").unwrap().size_bytes = bad_size;
            assert!(matches!(
                m.validate(),
                Err(ManifestValidationError::InvalidSizeBytes { .. })
            ));
        }

        // Valid installer triple (case-insensitive .EXE on both local and remote URLs).
        for inst_url in [
            "/api/v1/updates/artifacts/rudis-setup.exe",
            "https://downloads.rudis.example/RudisSetup.EXE?token=1",
        ] {
            let mut m = sample_manifest();
            let t = m.targets.get_mut("linux-x86_64").unwrap();
            t.installer_url = Some(inst_url.to_owned());
            t.installer_sha256 = Some(VALID_SHA_B.to_owned());
            t.installer_size_bytes = Some(2048);
            assert!(m.validate().is_ok());
        }

        // Incomplete installer triple.
        let mut partial = sample_manifest();
        partial
            .targets
            .get_mut("linux-x86_64")
            .unwrap()
            .installer_url = Some("https://downloads.rudis.example/setup.exe".to_owned());
        assert!(matches!(
            partial.validate(),
            Err(ManifestValidationError::IncompleteInstallerMetadata { .. })
        ));

        // Non-.exe installer URL.
        for bad_inst in [
            "/api/v1/updates/artifacts/rudis-setup.msi",
            "https://downloads.rudis.example/rudis-setup.zip",
            "https://downloads.rudis.example/rudis-setup.exe.zip",
        ] {
            let mut m = sample_manifest();
            let t = m.targets.get_mut("linux-x86_64").unwrap();
            t.installer_url = Some(bad_inst.to_owned());
            t.installer_sha256 = Some(VALID_SHA_B.to_owned());
            t.installer_size_bytes = Some(2048);
            assert!(matches!(
                m.validate(),
                Err(ManifestValidationError::InvalidInstallerExtension { .. })
            ));
        }
    }

    #[test]
    fn manifest_validate_requires_zip_extension_for_target_url() {
        for ok_url in [
            "/api/v1/updates/artifacts/rudis-0.2.0-linux.ZIP",
            "https://downloads.rudis.example/Rudis-0.2.0.ZIP?token=1#frag",
        ] {
            let mut m = sample_manifest();
            m.targets.get_mut("linux-x86_64").unwrap().url = ok_url.to_owned();
            assert!(
                m.validate().is_ok(),
                "expected target URL '{ok_url}' to be accepted"
            );
        }

        for bad_url in [
            "/api/v1/updates/artifacts/rudis-0.2.0-linux.tar.gz",
            "/api/v1/updates/artifacts/rudis-0.2.0-macos.dmg",
            "https://downloads.rudis.example/rudis-0.2.0-linux.tar.gz",
            "https://downloads.rudis.example/rudis-0.2.0-macos.dmg",
            "https://downloads.rudis.example/.zip",
            "https://downloads.rudis.example/a.tar.gz?file=a.zip",
            "https://downloads.rudis.example/a.tar.gz#a.zip",
        ] {
            let mut m = sample_manifest();
            m.targets.get_mut("linux-x86_64").unwrap().url = bad_url.to_owned();
            assert_eq!(
                m.validate(),
                Err(ManifestValidationError::InvalidTargetExtension {
                    target: "linux-x86_64".to_owned(),
                }),
                "expected target URL '{bad_url}' to fail with InvalidTargetExtension"
            );
        }

        let mut dot_zip = sample_manifest();
        dot_zip.targets.get_mut("linux-x86_64").unwrap().url =
            "/api/v1/updates/artifacts/.zip".to_owned();
        assert!(dot_zip.validate().is_err());
    }

    #[test]
    fn manifest_validate_rejects_local_artifact_collision_with_different_metadata() {
        // Same local artifact across two targets with identical metadata is allowed.
        let mut shared_ok = sample_manifest();
        shared_ok.targets.insert(
            "linux-aarch64".to_owned(),
            UpdateTargetDto {
                url: "/api/v1/updates/artifacts/rudis-0.2.0-linux-x86_64.zip".to_owned(),
                sha256: VALID_SHA_A.to_owned(),
                size_bytes: 1024,
                installer_url: None,
                installer_sha256: None,
                installer_size_bytes: None,
            },
        );
        assert!(shared_ok.validate().is_ok());

        // Different sha256 on same local artifact across targets is rejected.
        let mut diff_sha = shared_ok.clone();
        diff_sha.targets.get_mut("linux-aarch64").unwrap().sha256 = VALID_SHA_B.to_owned();
        assert_eq!(
            diff_sha.validate(),
            Err(ManifestValidationError::LocalArtifactCollision {
                filename: "rudis-0.2.0-linux-x86_64.zip".to_owned()
            })
        );

        // Different size_bytes on same local installer artifact across targets is rejected.
        let mut diff_inst = sample_manifest();
        let t1 = diff_inst.targets.get_mut("linux-x86_64").unwrap();
        t1.installer_url = Some("/api/v1/updates/artifacts/rudis-shared.exe".to_owned());
        t1.installer_sha256 = Some(VALID_SHA_A.to_owned());
        t1.installer_size_bytes = Some(1024);
        diff_inst.targets.insert(
            "windows-x86_64".to_owned(),
            UpdateTargetDto {
                url: "/api/v1/updates/artifacts/rudis-0.2.0-windows-x86_64.zip".to_owned(),
                sha256: VALID_SHA_B.to_owned(),
                size_bytes: 2048,
                installer_url: Some("/api/v1/updates/artifacts/rudis-shared.exe".to_owned()),
                installer_sha256: Some(VALID_SHA_A.to_owned()),
                installer_size_bytes: Some(2048),
            },
        );
        assert_eq!(
            diff_inst.validate(),
            Err(ManifestValidationError::LocalArtifactCollision {
                filename: "rudis-shared.exe".to_owned()
            })
        );
    }

    #[test]
    fn evaluate_update_matrix() {
        let mut manifest = sample_manifest();
        manifest.version = AppVersion::new(1, 2, 0);
        manifest.min_supported_version = Some(AppVersion::new(1, 1, 0));
        let mac_universal = UpdateTargetDto {
            url: "https://downloads.rudis.example/rudis-1.2.0-universal.zip".to_owned(),
            sha256: VALID_SHA_B.to_owned(),
            size_bytes: 4096,
            installer_url: None,
            installer_sha256: None,
            installer_size_bytes: None,
        };
        manifest
            .targets
            .insert("macos-universal".to_owned(), mac_universal.clone());

        // Equal or newer current version -> UpToDate.
        assert_eq!(
            evaluate_update(AppVersion::new(1, 2, 0), &manifest, "linux-x86_64"),
            UpdateEvaluation::UpToDate
        );
        assert_eq!(
            evaluate_update(AppVersion::new(1, 3, 0), &manifest, "linux-x86_64"),
            UpdateEvaluation::UpToDate
        );

        // Optional update (same major, >= min_supported_version).
        assert_eq!(
            evaluate_update(AppVersion::new(1, 1, 0), &manifest, "linux-x86_64"),
            UpdateEvaluation::Available {
                mandatory: false,
                target: sample_target(),
            }
        );

        // Mandatory because current < min_supported_version.
        assert_eq!(
            evaluate_update(AppVersion::new(1, 0, 9), &manifest, "linux-x86_64"),
            UpdateEvaluation::Available {
                mandatory: true,
                target: sample_target(),
            }
        );

        // Mandatory because manifest.version.major > current.major.
        let mut major_only = manifest.clone();
        major_only.min_supported_version = None;
        assert_eq!(
            evaluate_update(AppVersion::new(0, 9, 9), &major_only, "linux-x86_64"),
            UpdateEvaluation::Available {
                mandatory: true,
                target: sample_target(),
            }
        );

        // macOS fallback to macos-universal.
        assert_eq!(
            evaluate_update(AppVersion::new(1, 1, 0), &manifest, "macos-aarch64"),
            UpdateEvaluation::Available {
                mandatory: false,
                target: mac_universal,
            }
        );

        // Unsupported platform: optional -> UpToDate; mandatory -> MandatoryUnsupportedPlatform.
        assert_eq!(
            evaluate_update(AppVersion::new(1, 1, 0), &manifest, "windows-x86_64"),
            UpdateEvaluation::UpToDate
        );
        assert_eq!(
            evaluate_update(AppVersion::new(1, 0, 0), &manifest, "windows-x86_64"),
            UpdateEvaluation::MandatoryUnsupportedPlatform
        );
    }
}
