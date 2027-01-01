#!/usr/bin/env python3
"""Generate and validate Rudis auto-update manifest.json with atomic 0644 writes."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import stat
import sys
import tempfile
from typing import Any, Sequence
import unicodedata
from urllib.parse import urlsplit

SCHEMA_VERSION = 1
DEFAULT_BASE_URL = "/api/v1/updates/artifacts"
LOCAL_ARTIFACT_PREFIX = "/api/v1/updates/artifacts/"

MAX_MANIFEST_BYTES = 256 * 1024
MAX_ARTIFACT_BYTES = 256 * 1024 * 1024
MAX_RELEASE_NOTES_BYTES = 4096
MAX_TARGETS = 16
MAX_URL_BYTES = 2048
MAX_FILENAME_BYTES = 128
MAX_U64 = (1 << 64) - 1

ALLOWED_TARGETS: tuple[str, ...] = (
    "linux-x86_64",
    "linux-aarch64",
    "windows-x86_64",
    "windows-aarch64",
    "macos-aarch64",
    "macos-x86_64",
    "macos-universal",
)
ALLOWED_TARGET_SET = frozenset(ALLOWED_TARGETS)

_SHA256_RE = re.compile(r"\A[0-9a-f]{64}\Z")
_FILENAME_RE = re.compile(r"\A[A-Za-z0-9._-]+\Z")
_RFC3339_RE = re.compile(
    r"\A\d{4}-\d{2}-\d{2}[Tt](?:[01]\d|2[0-3]):[0-5]\d:[0-5]\d"
    r"(?:\.\d+)?(?:[Zz]|[+-](?:[01]\d|2[0-3]):[0-5]\d)\Z"
)


class ManifestError(ValueError):
    """Raised when manifest inputs or protocol invariants are invalid."""


@dataclass(frozen=True, order=True)
class AppVersion:
    """Strict MAJOR.MINOR.PATCH application version matching rudis-proto."""

    major: int
    minor: int
    patch: int

    def __str__(self) -> str:
        return f"{self.major}.{self.minor}.{self.patch}"

    @classmethod
    def parse(cls, raw: str) -> "AppVersion":
        parts = raw.split(".")
        if len(parts) != 3:
            raise ManifestError(f"invalid version string: {raw!r}")
        values: list[int] = []
        for part in parts:
            if not part or not all("0" <= ch <= "9" for ch in part):
                raise ManifestError(f"invalid version string: {raw!r}")
            if len(part) > 1 and part.startswith("0"):
                raise ManifestError(f"invalid version string: {raw!r}")
            if len(part) > 20:
                raise ManifestError(f"invalid version string: {raw!r}")
            try:
                num = int(part)
            except ValueError as exc:
                raise ManifestError(f"invalid version string: {raw!r}") from exc
            if num > MAX_U64:
                raise ManifestError(f"invalid version string: {raw!r}")
            values.append(num)
        return cls(values[0], values[1], values[2])


def validate_published_at(raw: str) -> str:
    """Validate an RFC 3339 timestamp string and normalize it to UTC."""
    if not _RFC3339_RE.fullmatch(raw):
        raise ManifestError(f"invalid RFC 3339 timestamp: {raw!r}")
    normalized = raw[:-1] + "+00:00" if raw[-1] in ("Z", "z") else raw
    # Python 3.11+ fromisoformat supports arbitrary fractional digits; truncate >6 if needed.
    dot_idx = normalized.find(".")
    if dot_idx != -1:
        tz_idx = max(normalized.find("+", dot_idx), normalized.find("-", dot_idx))
        frac = normalized[dot_idx + 1 : tz_idx]
        if len(frac) > 6:
            normalized = normalized[: dot_idx + 1] + frac[:6] + normalized[tz_idx:]
    try:
        dt = datetime.fromisoformat(normalized)
    except ValueError as exc:
        raise ManifestError(f"invalid RFC 3339 timestamp: {raw!r}") from exc
    if dt.tzinfo is None or dt.utcoffset() is None:
        raise ManifestError(f"published_at must include a timezone offset: {raw!r}")
    dt_utc = dt.astimezone(timezone.utc)
    if dt_utc.microsecond:
        return dt_utc.strftime("%Y-%m-%dT%H:%M:%S.%f").rstrip("0") + "Z"
    return dt_utc.strftime("%Y-%m-%dT%H:%M:%SZ")


def current_utc_rfc3339() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def normalize_and_validate_release_notes(raw: str) -> str:
    """Normalize CRLF/CR to LF and enforce byte length and control-character rules."""
    normalized = raw.replace("\r\n", "\n").replace("\r", "\n")
    for ch in normalized:
        code = ord(ch)
        if ch in ("\n", "\t"):
            continue
        if code == 0 or code < 0x20 or code == 0x7F or unicodedata.category(ch) == "Cc":
            raise ManifestError("release_notes contains forbidden control characters")
    encoded_len = len(normalized.encode("utf-8"))
    if encoded_len > MAX_RELEASE_NOTES_BYTES:
        raise ManifestError(
            f"release_notes exceeds maximum size ({encoded_len} > {MAX_RELEASE_NOTES_BYTES} bytes)"
        )
    return normalized


def validate_artifact_filename(name: str) -> None:
    """Validate a local artifact filename matching rudis-proto::updates."""
    if not name or len(name.encode("utf-8")) > MAX_FILENAME_BYTES:
        raise ManifestError(
            f"invalid artifact filename {name!r}: length must be 1..={MAX_FILENAME_BYTES} bytes"
        )
    if not _FILENAME_RE.fullmatch(name):
        raise ManifestError(
            f"invalid artifact filename {name!r}: only ASCII [A-Za-z0-9._-] characters are allowed"
        )
    if name.startswith("."):
        raise ManifestError(f"invalid artifact filename {name!r}: must not start with '.'")
    if ".." in name:
        raise ManifestError(f"invalid artifact filename {name!r}: must not contain '..'")
    if name.lower() == "manifest.json":
        raise ManifestError(f"invalid artifact filename {name!r}: manifest.json is reserved")


def has_exe_extension(path: str) -> bool:
    segment = path.rsplit("/", 1)[-1]
    return len(segment) > 4 and segment[-4:].lower() == ".exe"


def has_zip_extension(path: str) -> bool:
    segment = path.rsplit("/", 1)[-1]
    return len(segment) > 4 and segment[-4:].lower() == ".zip"


def is_valid_sha256(digest: str) -> bool:
    return bool(_SHA256_RE.fullmatch(digest))


def validate_target_url(
    raw_url: str,
    target: str,
    field: str,
    *,
    require_zip: bool = False,
    require_exe: bool = False,
) -> str | None:
    """Validate target/installer URL. Returns local filename if local artifact, else None."""
    encoded_len = len(raw_url.encode("utf-8"))
    if not raw_url or encoded_len > MAX_URL_BYTES:
        raise ManifestError(
            f"invalid URL for target '{target}' field '{field}': URL must be 1..={MAX_URL_BYTES} bytes"
        )
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F or ch in " \t\n\r\x0b\x0c" for ch in raw_url):
        raise ManifestError(
            f"invalid URL for target '{target}' field '{field}': "
            "URL must not contain whitespace or control characters"
        )

    if raw_url.startswith(LOCAL_ARTIFACT_PREFIX):
        filename = raw_url[len(LOCAL_ARTIFACT_PREFIX) :]
        validate_artifact_filename(filename)
        if require_zip and not has_zip_extension(filename):
            raise ManifestError(f"url for target '{target}' must end with .zip")
        if require_exe and not has_exe_extension(filename):
            raise ManifestError(f"installer_url for target '{target}' must end with .exe")
        return filename

    try:
        parsed = urlsplit(raw_url)
    except ValueError as exc:
        raise ManifestError(
            f"invalid URL for target '{target}' field '{field}': {exc}"
        ) from exc
    scheme = parsed.scheme.lower()
    if not scheme or not parsed.netloc:
        raise ManifestError(
            f"invalid URL for target '{target}' field '{field}': "
            "must be an absolute URL or /api/v1/updates/artifacts/<filename>"
        )

    if parsed.username is not None or parsed.password is not None or "@" in parsed.netloc:
        raise ManifestError(
            f"invalid URL for target '{target}' field '{field}': URL userinfo is forbidden"
        )

    try:
        _ = parsed.port
    except ValueError as exc:
        raise ManifestError(
            f"invalid URL for target '{target}' field '{field}': invalid port"
        ) from exc

    hostname = parsed.hostname
    if not hostname:
        raise ManifestError(
            f"invalid URL for target '{target}' field '{field}': URL must include a valid host"
        )

    if scheme == "https":
        pass
    elif scheme == "http":
        is_loopback = hostname.lower() == "localhost"
        if not is_loopback:
            try:
                ip = ipaddress.ip_address(hostname)
                is_loopback = ip == ipaddress.IPv4Address(
                    "127.0.0.1"
                ) or ip == ipaddress.IPv6Address("::1")
            except ValueError:
                is_loopback = False
        if not is_loopback:
            raise ManifestError(
                f"invalid URL for target '{target}' field '{field}': "
                "http URLs are only allowed for loopback hosts"
            )
    else:
        raise ManifestError(
            f"invalid URL for target '{target}' field '{field}': "
            "URL scheme must be https or loopback http"
        )

    if require_zip and not has_zip_extension(parsed.path):
        raise ManifestError(f"url for target '{target}' must end with .zip")
    if require_exe and not has_exe_extension(parsed.path):
        raise ManifestError(f"installer_url for target '{target}' must end with .exe")

    return None


def hash_and_size_file(path: Path) -> tuple[str, int]:
    """Compute lowercase SHA-256 hex digest and size_bytes of an existing regular file."""
    if not path.is_file():
        raise ManifestError(f"artifact file does not exist or is not a file: {path}")
    hasher = hashlib.sha256()
    total = 0
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(1024 * 1024)
            if not chunk:
                break
            total += len(chunk)
            if total > MAX_ARTIFACT_BYTES:
                raise ManifestError(
                    f"artifact '{path}' exceeds maximum size ({MAX_ARTIFACT_BYTES} bytes)"
                )
            hasher.update(chunk)
    if total == 0:
        raise ManifestError(f"artifact '{path}' must not be empty (size_bytes must be >= 1)")
    return hasher.hexdigest(), total


def parse_key_path_pair(raw: str, flag_name: str) -> tuple[str, Path]:
    """Parse `<key>=<path>` CLI option."""
    if "=" not in raw:
        raise ManifestError(f"{flag_name} expects <key>=<path>, got: {raw!r}")
    key, path_str = raw.split("=", 1)
    if not key or not path_str:
        raise ManifestError(f"{flag_name} expects non-empty <key>=<path>, got: {raw!r}")
    return key, Path(path_str)


def build_artifact_url(base_url: str, artifact_path: Path) -> str:
    """Build `<base_url without trailing />/<filename>` after validating filename."""
    filename = artifact_path.name
    validate_artifact_filename(filename)
    prefix = base_url.rstrip("/")
    if not prefix:
        raise ManifestError(f"invalid --base-url: {base_url!r}")
    return f"{prefix}/{filename}"


def validate_manifest(manifest: dict[str, Any]) -> None:
    """Validate all protocol invariants of a manifest dict matching rudis-proto."""
    if manifest.get("schema_version") != SCHEMA_VERSION:
        raise ManifestError(
            f"unsupported manifest schema_version: {manifest.get('schema_version')!r}"
        )

    version_raw = manifest.get("version")
    if not isinstance(version_raw, str):
        raise ManifestError(f"invalid version: {version_raw!r}")
    version = AppVersion.parse(version_raw)

    min_supported_raw = manifest.get("min_supported_version")
    if min_supported_raw is not None:
        if not isinstance(min_supported_raw, str):
            raise ManifestError(f"invalid min_supported_version: {min_supported_raw!r}")
        min_supported = AppVersion.parse(min_supported_raw)
        if min_supported > version:
            raise ManifestError(
                f"min_supported_version ({min_supported}) cannot exceed version ({version})"
            )

    published_at = manifest.get("published_at")
    if published_at is not None:
        if not isinstance(published_at, str):
            raise ManifestError(f"invalid published_at: {published_at!r}")
        validate_published_at(published_at)

    release_notes = manifest.get("release_notes")
    if release_notes is not None:
        if not isinstance(release_notes, str):
            raise ManifestError("release_notes must be a string")
        if "\r" in release_notes:
            raise ManifestError("release_notes must have normalized LF line endings")
        normalize_and_validate_release_notes(release_notes)

    targets = manifest.get("targets")
    if not isinstance(targets, dict) or not targets:
        raise ManifestError("manifest targets map must not be empty")
    if len(targets) > MAX_TARGETS:
        raise ManifestError(
            f"manifest targets count ({len(targets)}) exceeds maximum ({MAX_TARGETS})"
        )

    local_artifacts: dict[str, tuple[str, int]] = {}

    for target_key, entry in targets.items():
        if target_key not in ALLOWED_TARGET_SET:
            raise ManifestError(f"unknown update target key: {target_key!r}")
        if not isinstance(entry, dict):
            raise ManifestError(f"target '{target_key}' entry must be an object")

        url = entry.get("url")
        sha256 = entry.get("sha256")
        size_bytes = entry.get("size_bytes")

        if not isinstance(sha256, str) or not is_valid_sha256(sha256):
            raise ManifestError(f"invalid sha256 digest for target '{target_key}' field 'sha256'")
        if (
            not isinstance(size_bytes, int)
            or isinstance(size_bytes, bool)
            or size_bytes <= 0
            or size_bytes > MAX_ARTIFACT_BYTES
        ):
            raise ManifestError(
                f"invalid size_bytes ({size_bytes!r}) for target '{target_key}' field 'size_bytes'"
            )
        if not isinstance(url, str):
            raise ManifestError(f"invalid URL for target '{target_key}' field 'url'")

        local_name = validate_target_url(
            url, target_key, "url", require_zip=True, require_exe=False
        )
        if local_name is not None:
            meta = (sha256, size_bytes)
            existing = local_artifacts.get(local_name)
            if existing is not None and existing != meta:
                raise ManifestError(
                    f"local artifact '{local_name}' is referenced with conflicting sha256 or size_bytes"
                )
            local_artifacts[local_name] = meta

        inst_url = entry.get("installer_url")
        inst_sha = entry.get("installer_sha256")
        inst_size = entry.get("installer_size_bytes")
        inst_present = [inst_url is not None, inst_sha is not None, inst_size is not None]
        if any(inst_present) and not all(inst_present):
            raise ManifestError(
                f"incomplete installer metadata for target '{target_key}': "
                "all installer_* fields must be set or omitted together"
            )
        if all(inst_present):
            if not isinstance(inst_sha, str) or not is_valid_sha256(inst_sha):
                raise ManifestError(
                    f"invalid sha256 digest for target '{target_key}' field 'installer_sha256'"
                )
            if (
                not isinstance(inst_size, int)
                or isinstance(inst_size, bool)
                or inst_size <= 0
                or inst_size > MAX_ARTIFACT_BYTES
            ):
                raise ManifestError(
                    f"invalid size_bytes ({inst_size!r}) for target '{target_key}' "
                    "field 'installer_size_bytes'"
                )
            if not isinstance(inst_url, str):
                raise ManifestError(
                    f"invalid URL for target '{target_key}' field 'installer_url'"
                )
            inst_local = validate_target_url(
                inst_url, target_key, "installer_url", require_exe=True
            )
            if inst_local is not None:
                meta = (inst_sha, inst_size)
                existing = local_artifacts.get(inst_local)
                if existing is not None and existing != meta:
                    raise ManifestError(
                        f"local artifact '{inst_local}' is referenced with conflicting "
                        "sha256 or size_bytes"
                    )
                local_artifacts[inst_local] = meta


def build_manifest(
    *,
    version: str,
    targets: Sequence[tuple[str, Path]],
    base_url: str = DEFAULT_BASE_URL,
    min_supported_version: str | None = None,
    published_at: str | None = None,
    release_notes: str | None = None,
    windows_installers: Sequence[tuple[str, Path]] = (),
) -> dict[str, Any]:
    """Build and validate a release manifest dictionary."""
    parsed_version = AppVersion.parse(version)
    parsed_min_supported: AppVersion | None = None
    if min_supported_version is not None:
        parsed_min_supported = AppVersion.parse(min_supported_version)
        if parsed_min_supported > parsed_version:
            raise ManifestError(
                f"min_supported_version ({parsed_min_supported}) cannot exceed version ({parsed_version})"
            )

    resolved_published_at = (
        validate_published_at(published_at) if published_at is not None else current_utc_rfc3339()
    )

    normalized_notes: str | None = None
    if release_notes is not None:
        normalized_notes = normalize_and_validate_release_notes(release_notes)

    if not targets:
        raise ManifestError("at least one --target <key>=<path> is required")
    if len(targets) > MAX_TARGETS:
        raise ManifestError(
            f"manifest targets count ({len(targets)}) exceeds maximum ({MAX_TARGETS})"
        )

    target_paths: dict[str, Path] = {}
    for key, path in targets:
        if key not in ALLOWED_TARGET_SET:
            raise ManifestError(f"unknown update target key: {key!r}")
        if key in target_paths:
            raise ManifestError(f"duplicate --target key: {key!r}")
        if not has_zip_extension(path.name):
            raise ManifestError(f"target artifact for '{key}' must end with .zip: {path}")
        target_paths[key] = path

    installer_paths: dict[str, Path] = {}
    for key, path in windows_installers:
        if key not in target_paths:
            raise ManifestError(
                f"--windows-installer target '{key}' must also be specified via --target"
            )
        if key in installer_paths:
            raise ManifestError(f"duplicate --windows-installer key: {key!r}")
        if not has_exe_extension(path.name):
            raise ManifestError(f"installer file for target '{key}' must end with .exe: {path}")
        installer_paths[key] = path

    manifest_targets: dict[str, dict[str, Any]] = {}
    for key in sorted(target_paths):
        artifact_path = target_paths[key]
        url = build_artifact_url(base_url, artifact_path)
        sha256, size_bytes = hash_and_size_file(artifact_path)
        entry: dict[str, Any] = {
            "url": url,
            "sha256": sha256,
            "size_bytes": size_bytes,
        }
        if key in installer_paths:
            inst_path = installer_paths[key]
            inst_url = build_artifact_url(base_url, inst_path)
            inst_sha, inst_size = hash_and_size_file(inst_path)
            entry["installer_url"] = inst_url
            entry["installer_sha256"] = inst_sha
            entry["installer_size_bytes"] = inst_size
        manifest_targets[key] = entry

    manifest: dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "version": str(parsed_version),
    }
    if parsed_min_supported is not None:
        manifest["min_supported_version"] = str(parsed_min_supported)
    manifest["published_at"] = resolved_published_at
    if normalized_notes is not None:
        manifest["release_notes"] = normalized_notes
    manifest["targets"] = manifest_targets

    validate_manifest(manifest)
    return manifest


def write_manifest_atomic(manifest: dict[str, Any], output_path: Path) -> None:
    """Serialize and atomically write manifest.json with 0644 permissions on POSIX."""
    validate_manifest(manifest)
    payload = (json.dumps(manifest, indent=2, ensure_ascii=False) + "\n").encode("utf-8")
    if len(payload) > MAX_MANIFEST_BYTES:
        raise ManifestError(
            f"serialized manifest exceeds maximum size ({len(payload)} > {MAX_MANIFEST_BYTES} bytes)"
        )

    output_path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(
        prefix=f".{output_path.name}.",
        suffix=".tmp",
        dir=output_path.parent,
    )
    tmp_path = Path(tmp_name)
    try:
        try:
            with os.fdopen(fd, "wb") as fh:
                fh.write(payload)
                fh.flush()
                os.fsync(fh.fileno())
        except BaseException:
            # os.fdopen takes ownership once created; if fdopen itself failed, close fd.
            raise
        if os.name == "posix":
            os.chmod(tmp_path, 0o644)
        os.replace(tmp_path, output_path)
    except BaseException:
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Generate and validate Rudis auto-update manifest.json"
    )
    parser.add_argument(
        "--version",
        help="Release version in strict MAJOR.MINOR.PATCH format (e.g. 0.2.0)",
    )
    parser.add_argument(
        "--min-supported-version",
        help="Optional minimum supported version (must be <= --version)",
    )
    notes_group = parser.add_mutually_exclusive_group()
    notes_group.add_argument(
        "--release-notes",
        help="Inline release notes text (UTF-8, <= 4096 bytes after LF normalization)",
    )
    notes_group.add_argument(
        "--release-notes-file",
        type=Path,
        help="Path to UTF-8 file containing release notes",
    )
    parser.add_argument(
        "--base-url",
        default=DEFAULT_BASE_URL,
        help=f"Base URL prefix for artifact links (default: {DEFAULT_BASE_URL})",
    )
    parser.add_argument(
        "--target",
        action="append",
        default=[],
        metavar="KEY=PATH",
        help="Repeatable target artifact mapping (1..=16 entries)",
    )
    parser.add_argument(
        "--windows-installer",
        action="append",
        default=[],
        metavar="KEY=EXE_PATH",
        help="Optional repeatable Windows .exe installer mapping for an existing --target key",
    )
    parser.add_argument(
        "--output",
        type=Path,
        help="Output path for manifest.json",
    )
    parser.add_argument(
        "--published-at",
        help="Optional RFC 3339 UTC timestamp (default: current UTC YYYY-MM-DDTHH:MM:SSZ)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run built-in self-tests and exit",
    )
    return parser


def run_cli(argv: Sequence[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if args.self_test:
        self_test()
        return 0

    if not args.version:
        raise ManifestError("--version is required")
    if args.output is None:
        raise ManifestError("--output is required")
    if not args.target:
        raise ManifestError("at least one --target <key>=<path> is required")

    release_notes: str | None = args.release_notes
    if args.release_notes_file is not None:
        try:
            release_notes = args.release_notes_file.read_text(encoding="utf-8")
        except OSError as exc:
            raise ManifestError(
                f"failed to read --release-notes-file '{args.release_notes_file}': {exc}"
            ) from exc

    targets = [parse_key_path_pair(item, "--target") for item in args.target]
    installers = [
        parse_key_path_pair(item, "--windows-installer") for item in args.windows_installer
    ]

    manifest = build_manifest(
        version=args.version,
        targets=targets,
        base_url=args.base_url,
        min_supported_version=args.min_supported_version,
        published_at=args.published_at,
        release_notes=release_notes,
        windows_installers=installers,
    )
    write_manifest_atomic(manifest, args.output)
    return 0


def _expect_error(fn, label: str) -> None:
    try:
        fn()
    except ManifestError:
        return
    raise AssertionError(f"expected ManifestError for: {label}")


def self_test() -> None:
    """Run built-in self-tests covering manifest generation, validation, and atomic write."""
    with tempfile.TemporaryDirectory(prefix="rudis-manifest-selftest-") as tmp:
        root = Path(tmp)

        # 1. Valid manifest with linux-x86_64, windows-x86_64 (+ installer), macos-aarch64
        linux_zip = root / "Rudis-0.2.0-linux-x86_64.zip"
        win_zip = root / "Rudis-0.2.0-windows-x86_64.zip"
        win_exe = root / "Rudis-0.2.0-setup.exe"
        mac_zip = root / "Rudis-0.2.0-macos-aarch64.zip"

        linux_bytes = b"linux-archive-payload"
        win_bytes = b"windows-archive-payload"
        exe_bytes = b"MZ-windows-installer-payload"
        mac_bytes = b"macos-archive-payload"

        linux_zip.write_bytes(linux_bytes)
        win_zip.write_bytes(win_bytes)
        win_exe.write_bytes(exe_bytes)
        mac_zip.write_bytes(mac_bytes)

        out_dir = root / "out"
        out_path = out_dir / "manifest.json"
        rc = run_cli(
            [
                "--version",
                "0.2.0",
                "--min-supported-version",
                "0.1.0",
                "--published-at",
                "2026-12-30T12:00:00Z",
                "--release-notes",
                "Line 1\r\nLine 2\rLine 3\tTabbed",
                "--target",
                f"windows-x86_64={win_zip}",
                "--target",
                f"linux-x86_64={linux_zip}",
                "--target",
                f"macos-aarch64={mac_zip}",
                "--windows-installer",
                f"windows-x86_64={win_exe}",
                "--output",
                str(out_path),
            ]
        )
        assert rc == 0
        raw_text = out_path.read_text(encoding="utf-8")
        assert raw_text.endswith("\n")
        data = json.loads(raw_text)
        assert data["schema_version"] == 1
        assert data["version"] == "0.2.0"
        assert data["min_supported_version"] == "0.1.0"
        assert data["published_at"] == "2026-12-30T12:00:00Z"
        assert data["release_notes"] == "Line 1\nLine 2\nLine 3\tTabbed"
        assert list(data["targets"].keys()) == [
            "linux-x86_64",
            "macos-aarch64",
            "windows-x86_64",
        ]
        assert data["targets"]["linux-x86_64"] == {
            "url": "/api/v1/updates/artifacts/Rudis-0.2.0-linux-x86_64.zip",
            "sha256": hashlib.sha256(linux_bytes).hexdigest(),
            "size_bytes": len(linux_bytes),
        }
        assert data["targets"]["macos-aarch64"] == {
            "url": "/api/v1/updates/artifacts/Rudis-0.2.0-macos-aarch64.zip",
            "sha256": hashlib.sha256(mac_bytes).hexdigest(),
            "size_bytes": len(mac_bytes),
        }
        assert data["targets"]["windows-x86_64"] == {
            "url": "/api/v1/updates/artifacts/Rudis-0.2.0-windows-x86_64.zip",
            "sha256": hashlib.sha256(win_bytes).hexdigest(),
            "size_bytes": len(win_bytes),
            "installer_url": "/api/v1/updates/artifacts/Rudis-0.2.0-setup.exe",
            "installer_sha256": hashlib.sha256(exe_bytes).hexdigest(),
            "installer_size_bytes": len(exe_bytes),
        }

        # 2. POSIX 0o644 permissions and no leftover temp files after atomic write
        if os.name == "posix":
            mode = stat.S_IMODE(out_path.stat().st_mode)
            assert mode == 0o644, f"expected 0o644, got {oct(mode)}"
        assert [p.name for p in out_dir.iterdir()] == ["manifest.json"]

        # 3. release_notes normalization, control-char rejection, > 4096 bytes rejection
        assert normalize_and_validate_release_notes("a\r\nb\rc\td") == "a\nb\nc\td"
        _expect_error(
            lambda: normalize_and_validate_release_notes("bad\x00note"),
            "NUL in release_notes",
        )
        _expect_error(
            lambda: normalize_and_validate_release_notes("bad\x07note"),
            "BEL control char in release_notes",
        )
        _expect_error(
            lambda: normalize_and_validate_release_notes("x" * (MAX_RELEASE_NOTES_BYTES + 1)),
            "release_notes > 4096 bytes",
        )
        # Exactly 4096 UTF-8 bytes is accepted
        assert (
            len(normalize_and_validate_release_notes("a" * MAX_RELEASE_NOTES_BYTES).encode("utf-8"))
            == MAX_RELEASE_NOTES_BYTES
        )

        # 4. Reject min_supported_version > version and invalid version strings
        for bad_ver in ("v1.0.0", "01.0.0", "1.0", "1.0.0-rc1", " 1.0.0", "1.0.0.0"):
            _expect_error(lambda v=bad_ver: AppVersion.parse(v), f"bad version {bad_ver}")
        assert str(AppVersion.parse("0.0.0")) == "0.0.0"
        _expect_error(
            lambda: build_manifest(
                version="0.2.0",
                min_supported_version="0.3.0",
                targets=[("linux-x86_64", linux_zip)],
            ),
            "min_supported_version > version",
        )

        # 5. Reject non-.exe installer, invalid filenames, and manifest.json/MANIFEST.JSON
        bad_installer = root / "Rudis-0.2.0-setup.msi"
        bad_installer.write_bytes(b"msi-payload")
        _expect_error(
            lambda: build_manifest(
                version="0.2.0",
                targets=[("windows-x86_64", win_zip)],
                windows_installers=[("windows-x86_64", bad_installer)],
            ),
            "non-.exe installer",
        )
        for bad_name in ("../a.zip", ".hidden.zip", "a..b.zip", "manifest.json", "MANIFEST.JSON"):
            _expect_error(
                lambda n=bad_name: validate_artifact_filename(n),
                f"invalid filename {bad_name}",
            )
        hidden_file = root / ".hidden.zip"
        hidden_file.write_bytes(b"hidden")
        _expect_error(
            lambda: build_manifest(
                version="0.2.0",
                targets=[("linux-x86_64", hidden_file)],
            ),
            "CLI hidden filename",
        )
        double_dot_file = root / "a..b.zip"
        double_dot_file.write_bytes(b"dots")
        _expect_error(
            lambda: build_manifest(
                version="0.2.0",
                targets=[("linux-x86_64", double_dot_file)],
            ),
            "CLI double-dot filename",
        )
        reserved_file = root / "MANIFEST.JSON"
        reserved_file.write_bytes(b"reserved")
        _expect_error(
            lambda: build_manifest(
                version="0.2.0",
                targets=[("linux-x86_64", reserved_file)],
            ),
            "CLI reserved MANIFEST.JSON",
        )

        # 6. Local artifact collision: reject differing (sha256, size_bytes), accept identical
        dir_a = root / "dir_a"
        dir_b = root / "dir_b"
        dir_c = root / "dir_c"
        dir_a.mkdir()
        dir_b.mkdir()
        dir_c.mkdir()

        same_name_a = dir_a / "Rudis-universal.zip"
        same_name_b = dir_b / "Rudis-universal.zip"
        same_name_c = dir_c / "Rudis-universal.zip"
        same_name_a.write_bytes(b"payload-version-a")
        same_name_b.write_bytes(b"payload-version-b-different")
        same_name_c.write_bytes(b"payload-version-a")

        _expect_error(
            lambda: build_manifest(
                version="0.2.0",
                targets=[
                    ("macos-aarch64", same_name_a),
                    ("macos-x86_64", same_name_b),
                ],
            ),
            "conflicting local artifact collision",
        )

        ok_shared = build_manifest(
            version="0.2.0",
            targets=[
                ("macos-aarch64", same_name_a),
                ("macos-x86_64", same_name_c),
            ],
        )
        assert (
            ok_shared["targets"]["macos-aarch64"]["sha256"]
            == ok_shared["targets"]["macos-x86_64"]["sha256"]
        )

        # 7. Reject trailing newlines in sha256, filename, and published_at
        assert not is_valid_sha256("a" * 64 + "\n")
        _expect_error(
            lambda: validate_artifact_filename("a.zip\n"),
            "trailing newline in artifact filename",
        )
        _expect_error(
            lambda: validate_published_at("2026-12-30T12:00:00Z\n"),
            "trailing newline in published_at",
        )

        # 8. Wrap urlsplit and oversized int ValueError into ManifestError
        for bad_url in (
            "https://[bad/a.zip",
            "https://example.com\uff0fa.zip",
            "https://example.com:99999/a.zip",
        ):
            _expect_error(
                lambda u=bad_url: validate_target_url(u, "linux-x86_64", "url"),
                f"malformed URL {bad_url!r}",
            )
        _expect_error(
            lambda: AppVersion.parse("9" * 5000 + ".0.0"),
            "oversized version digits (>4300)",
        )
        _expect_error(
            lambda: AppVersion.parse("1" * 21 + ".0.0"),
            "version part >20 digits",
        )

        # 9. Accept RFC 3339 timestamps with non-UTC offsets and normalize to UTC
        assert validate_published_at("2026-12-30T17:00:00+05:00") == "2026-12-30T12:00:00Z"
        assert validate_published_at("2026-12-30T07:00:00-05:00") == "2026-12-30T12:00:00Z"
        assert validate_published_at("2026-12-30t17:00:00.25+05:00") == "2026-12-30T12:00:00.25Z"
        _expect_error(
            lambda: validate_published_at("2026-12-30T12:00:00+25:00"),
            "invalid RFC 3339 offset hour",
        )
        _expect_error(
            lambda: validate_published_at("2026-12-30T12:00:00+05:60"),
            "invalid RFC 3339 offset minute 60",
        )
        _expect_error(
            lambda: validate_published_at("2026-12-30T12:00:00+05:99"),
            "invalid RFC 3339 offset minute 99",
        )
        _expect_error(
            lambda: validate_published_at("2026-12-30T24:00:00Z"),
            "invalid RFC 3339 hour 24",
        )
        offset_manifest = build_manifest(
            version="0.2.0",
            published_at="2026-12-30T17:00:00+05:00",
            targets=[("linux-x86_64", linux_zip)],
        )
        assert offset_manifest["published_at"] == "2026-12-30T12:00:00Z"

        # 10. Require .zip extension for target artifacts and target URLs
        linux_targz = root / "Rudis-0.2.0-linux-x86_64.tar.gz"
        linux_targz.write_bytes(b"linux-tarball")
        _expect_error(
            lambda: build_manifest(
                version="0.2.0",
                targets=[("linux-x86_64", linux_targz)],
            ),
            "build_manifest non-.zip .tar.gz for linux-x86_64",
        )
        mac_dmg = root / "Rudis-0.2.0-macos-aarch64.dmg"
        mac_dmg.write_bytes(b"macos-dmg")
        _expect_error(
            lambda: build_manifest(
                version="0.2.0",
                targets=[("macos-aarch64", mac_dmg)],
            ),
            "build_manifest non-.zip .dmg for macos-aarch64",
        )
        for bad_target_url in (
            "/api/v1/updates/artifacts/Rudis-0.2.0-linux-x86_64.tar.gz",
            "/api/v1/updates/artifacts/Rudis-0.2.0-macos-aarch64.dmg",
            "/api/v1/updates/artifacts/Rudis-0.2.0-setup.exe",
            "/api/v1/updates/artifacts/.zip",
            "https://example.com/Rudis-0.2.0-linux-x86_64.tar.gz",
            "https://example.com/Rudis-0.2.0-macos-aarch64.dmg",
            "https://example.com/Rudis-0.2.0-setup.exe",
            "https://example.com/.zip",
        ):
            _expect_error(
                lambda u=bad_target_url: validate_target_url(
                    u, "linux-x86_64", "url", require_zip=True
                ),
                f"validate_target_url require_zip rejects {bad_target_url!r}",
            )
            bad_manifest = {
                "schema_version": SCHEMA_VERSION,
                "version": "0.2.0",
                "published_at": "2026-12-30T12:00:00Z",
                "targets": {
                    "linux-x86_64": {
                        "url": bad_target_url,
                        "sha256": hashlib.sha256(linux_bytes).hexdigest(),
                        "size_bytes": len(linux_bytes),
                    }
                },
            }
            _expect_error(
                lambda m=bad_manifest: validate_manifest(m),
                f"validate_manifest rejects non-.zip url {bad_target_url!r}",
            )

    print("[build_manifest] self-test passed (10/10 checks)")


def main(argv: Sequence[str] | None = None) -> int:
    try:
        return run_cli(argv)
    except ManifestError as exc:
        print(f"[build_manifest] error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
