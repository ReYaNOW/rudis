#!/usr/bin/env python3
"""Deployment and operations CLI for Rudis on homesrv (Incus + Docker Compose)."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
import hashlib
import io
import ipaddress
import json
import os
from pathlib import Path
import re
import shlex
import stat
import subprocess
import sys
import tempfile
from typing import Any, Sequence
from urllib.parse import urlsplit

DEFAULT_SSH_HOST = "reyan@192.168.0.231"
DEFAULT_CONTAINER = "rudis"
DEFAULT_REMOTE_DIR = "/opt/rudis/deploy/homesrv"
DEFAULT_BASE_URL = "https://rudis.wexy-dev.ru"
DEFAULT_BACKUP_ROOT = "/var/backups/rudis"
DEFAULT_RETENTION_DAYS = 14

ALLOWED_SERVICES: tuple[str, ...] = (
    "postgres",
    "rudis-server",
    "openresty",
    "livekit",
)
ALLOWED_SERVICE_SET = frozenset(ALLOWED_SERVICES)

LOCAL_ARTIFACT_PREFIX = "/api/v1/updates/artifacts/"
MANIFEST_SCHEMA_VERSION = 1
MAX_MANIFEST_BYTES = 256 * 1024
MAX_ARTIFACT_BYTES = 256 * 1024 * 1024
MAX_TARGETS = 16
MAX_FILENAME_BYTES = 128

_CONTAINER_RE = re.compile(r"\A[A-Za-z0-9][A-Za-z0-9._-]{0,62}\Z")
_GIT_REF_RE = re.compile(r"\A[A-Za-z0-9][A-Za-z0-9._/@-]{0,127}\Z")
_SHA256_RE = re.compile(r"\A[0-9a-f]{64}\Z")
_FILENAME_RE = re.compile(r"\A[A-Za-z0-9._-]+\Z")

PLACEHOLDER_COMPOSE_ENV: dict[str, str] = {
    "POSTGRES_PASSWORD": "placeholder_postgres_password",
    "RUDIS_MASTER_SECRET": "0" * 64,
    "LIVEKIT_API_KEY": "placeholder_livekit_key",
    "LIVEKIT_API_SECRET": "placeholder_livekit_secret",
}


class DeployError(ValueError):
    """Raised on invalid CLI arguments, manifest validation errors, or failed commands."""


@dataclass(frozen=True)
class RemoteConfig:
    ssh_host: str
    container: str
    remote_dir: str
    base_url: str
    dry_run: bool


@dataclass(frozen=True)
class ValidatedRelease:
    version: str
    manifest_path: Path
    artifacts: tuple[str, ...]


def _has_control_or_ws(value: str, *, allow_space: bool = False) -> bool:
    for ch in value:
        code = ord(ch)
        if code < 0x20 or code == 0x7F:
            return True
        if not allow_space and ch.isspace():
            return True
    return False


def validate_ssh_host(host: str) -> str:
    if not host or len(host) > 255 or _has_control_or_ws(host):
        raise DeployError(f"invalid --ssh-host: {host!r}")
    if host.startswith("-"):
        raise DeployError(f"invalid --ssh-host (must not start with '-'): {host!r}")
    return host


def validate_container(container: str) -> str:
    if not _CONTAINER_RE.fullmatch(container):
        raise DeployError(
            f"invalid --container {container!r}: must match [A-Za-z0-9][A-Za-z0-9._-]{{0,62}}"
        )
    return container


def validate_posix_abs_path(path: str, flag_name: str) -> str:
    if not path or not path.startswith("/") or _has_control_or_ws(path, allow_space=True):
        raise DeployError(f"invalid {flag_name}: must be an absolute POSIX path without control chars")
    return path.rstrip("/") or "/"


def validate_base_url(url: str) -> str:
    if not url or _has_control_or_ws(url):
        raise DeployError(f"invalid --base-url: {url!r}")
    parsed = urlsplit(url)
    if parsed.scheme.lower() not in ("https", "http") or not parsed.hostname:
        raise DeployError(f"invalid --base-url {url!r}: expected http(s)://host")
    if parsed.username is not None or parsed.password is not None:
        raise DeployError(f"invalid --base-url {url!r}: userinfo is not allowed")
    return url.rstrip("/")


def validate_services(services: Sequence[str]) -> list[str]:
    result: list[str] = []
    seen: set[str] = set()
    for svc in services:
        if svc not in ALLOWED_SERVICE_SET:
            allowed = ", ".join(ALLOWED_SERVICES)
            raise DeployError(f"invalid service name {svc!r}; allowed: {allowed}")
        if svc not in seen:
            seen.add(svc)
            result.append(svc)
    return result


def validate_git_ref(ref: str) -> str:
    if not _GIT_REF_RE.fullmatch(ref) or ".." in ref:
        raise DeployError(f"invalid --ref {ref!r}")
    return ref


def _parse_semver(raw: Any) -> str:
    if not isinstance(raw, str):
        raise DeployError(f"manifest 'version' must be a string, got {type(raw).__name__}")
    parts = raw.split(".")
    if len(parts) != 3:
        raise DeployError(f"invalid manifest version {raw!r}: expected MAJOR.MINOR.PATCH")
    for part in parts:
        if not part or not all("0" <= ch <= "9" for ch in part):
            raise DeployError(f"invalid manifest version {raw!r}: expected MAJOR.MINOR.PATCH")
        if len(part) > 1 and part.startswith("0"):
            raise DeployError(f"invalid manifest version {raw!r}: leading zeros are not allowed")
    return raw


def _validate_artifact_filename(name: str) -> None:
    if not name or len(name.encode("utf-8")) > MAX_FILENAME_BYTES:
        raise DeployError(f"invalid artifact filename {name!r}")
    if not _FILENAME_RE.fullmatch(name):
        raise DeployError(
            f"invalid artifact filename {name!r}: only ASCII [A-Za-z0-9._-] characters allowed"
        )
    if name.startswith(".") or ".." in name or name.lower() == "manifest.json":
        raise DeployError(f"forbidden artifact filename {name!r}")


def has_exe_extension(path: str) -> bool:
    segment = path.rsplit("/", 1)[-1]
    return len(segment) > 4 and segment[-4:].lower() == ".exe"


def has_zip_extension(path: str) -> bool:
    segment = path.rsplit("/", 1)[-1]
    return len(segment) > 4 and segment[-4:].lower() == ".zip"


def _validate_manifest_url(
    raw_url: Any,
    target: str,
    field: str,
    *,
    require_zip: bool = False,
    require_exe: bool = False,
) -> str | None:
    if not isinstance(raw_url, str) or not raw_url or _has_control_or_ws(raw_url):
        raise DeployError(f"invalid URL for target '{target}' field '{field}'")

    if raw_url.startswith(LOCAL_ARTIFACT_PREFIX):
        filename = raw_url[len(LOCAL_ARTIFACT_PREFIX) :]
        _validate_artifact_filename(filename)
        if require_zip and not has_zip_extension(filename):
            raise DeployError(f"url for target '{target}' must end with .zip")
        if require_exe and not has_exe_extension(filename):
            raise DeployError(f"installer_url for target '{target}' must end with .exe")
        return filename

    parsed = urlsplit(raw_url)
    scheme = parsed.scheme.lower()
    hostname = parsed.hostname
    if not hostname or parsed.username is not None or parsed.password is not None:
        raise DeployError(f"invalid URL for target '{target}' field '{field}': {raw_url!r}")
    if scheme == "https":
        pass
    elif scheme == "http":
        is_loopback = hostname.lower() == "localhost"
        if not is_loopback:
            try:
                ip = ipaddress.ip_address(hostname)
                is_loopback = ip in (
                    ipaddress.IPv4Address("127.0.0.1"),
                    ipaddress.IPv6Address("::1"),
                )
            except ValueError:
                is_loopback = False
        if not is_loopback:
            raise DeployError(
                f"invalid URL for target '{target}' field '{field}': http only allowed on loopback"
            )
    else:
        raise DeployError(
            f"invalid URL for target '{target}' field '{field}': scheme must be https or local artifact"
        )

    if require_zip and not has_zip_extension(parsed.path):
        raise DeployError(f"url for target '{target}' must end with .zip")
    if require_exe and not has_exe_extension(parsed.path):
        raise DeployError(f"installer_url for target '{target}' must end with .exe")
    return None


def _require_regular_file(path: Path, label: str) -> None:
    try:
        st = os.lstat(path)
    except OSError as exc:
        raise DeployError(f"{label} is missing: {path}") from exc
    if path.is_symlink() or stat.S_ISLNK(st.st_mode):
        raise DeployError(f"{label} must not be a symlink: {path}")
    if not stat.S_ISREG(st.st_mode):
        raise DeployError(f"{label} must be a regular file: {path}")


def _open_regular_file_rb(path: Path, label: str) -> Any:
    _require_regular_file(path, label)
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_BINARY", 0)
    try:
        fd = os.open(path, flags)
    except OSError as exc:
        raise DeployError(f"failed to open {label} {path}: {exc}") from exc
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode):
            raise DeployError(f"{label} must be a regular file: {path}")
        return os.fdopen(fd, "rb")
    except Exception:
        os.close(fd)
        raise


def _hash_and_size(path: Path) -> tuple[str, int]:
    hasher = hashlib.sha256()
    total = 0
    with _open_regular_file_rb(path, "referenced artifact file") as fh:
        while True:
            chunk = fh.read(1024 * 1024)
            if not chunk:
                break
            total += len(chunk)
            if total > MAX_ARTIFACT_BYTES:
                raise DeployError(f"artifact '{path}' exceeds max size ({MAX_ARTIFACT_BYTES} bytes)")
            hasher.update(chunk)
    if total == 0:
        raise DeployError(f"artifact '{path}' must not be empty")
    return hasher.hexdigest(), total


def _verify_local_artifact(
    release_dir: Path, filename: str, expected_sha: str, expected_size: int
) -> None:
    artifact_path = release_dir / filename
    _require_regular_file(artifact_path, f"artifact '{filename}' referenced by manifest.json")
    actual_sha, actual_size = _hash_and_size(artifact_path)
    if actual_size != expected_size:
        raise DeployError(
            f"artifact '{filename}' size mismatch: manifest={expected_size}, disk={actual_size}"
        )
    if actual_sha != expected_sha:
        raise DeployError(
            f"artifact '{filename}' sha256 mismatch: manifest={expected_sha}, disk={actual_sha}"
        )


def validate_release_dir(release_dir: Path) -> ValidatedRelease:
    """Validate manifest.json schema and verify all referenced local artifacts exist and match."""
    try:
        dir_st = os.lstat(release_dir)
    except OSError as exc:
        raise DeployError(f"release directory does not exist: {release_dir}") from exc
    if release_dir.is_symlink() or stat.S_ISLNK(dir_st.st_mode):
        raise DeployError(f"release directory must not be a symlink: {release_dir}")
    if not stat.S_ISDIR(dir_st.st_mode):
        raise DeployError(f"release directory is not a directory: {release_dir}")

    manifest_path = release_dir / "manifest.json"
    with _open_regular_file_rb(manifest_path, "manifest.json") as fh:
        raw_bytes = fh.read(MAX_MANIFEST_BYTES + 1)
    if len(raw_bytes) > MAX_MANIFEST_BYTES:
        raise DeployError(f"manifest.json exceeds max size ({MAX_MANIFEST_BYTES} bytes)")

    try:
        manifest = json.loads(raw_bytes.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise DeployError(f"invalid JSON in {manifest_path}: {exc}") from exc

    if not isinstance(manifest, dict):
        raise DeployError("manifest.json root must be a JSON object")

    schema_version = manifest.get("schema_version")
    if isinstance(schema_version, bool) or schema_version != MANIFEST_SCHEMA_VERSION:
        raise DeployError(
            f"unsupported manifest schema_version: {schema_version!r} (expected {MANIFEST_SCHEMA_VERSION})"
        )

    version = _parse_semver(manifest.get("version"))

    targets = manifest.get("targets")
    if not isinstance(targets, dict) or not targets:
        raise DeployError("manifest 'targets' must be a non-empty object")
    if len(targets) > MAX_TARGETS:
        raise DeployError(f"manifest 'targets' count ({len(targets)}) exceeds max ({MAX_TARGETS})")

    local_artifacts: dict[str, tuple[str, int]] = {}
    for target_key, entry in targets.items():
        if not isinstance(target_key, str) or not target_key:
            raise DeployError("manifest target key must be a non-empty string")
        if not isinstance(entry, dict):
            raise DeployError(f"manifest target '{target_key}' must be an object")

        sha256 = entry.get("sha256")
        size_bytes = entry.get("size_bytes")
        url = entry.get("url")
        if not isinstance(sha256, str) or not _SHA256_RE.fullmatch(sha256):
            raise DeployError(f"invalid sha256 for target '{target_key}'")
        if (
            not isinstance(size_bytes, int)
            or isinstance(size_bytes, bool)
            or size_bytes <= 0
            or size_bytes > MAX_ARTIFACT_BYTES
        ):
            raise DeployError(f"invalid size_bytes for target '{target_key}': {size_bytes!r}")

        local_name = _validate_manifest_url(url, target_key, "url", require_zip=True)
        if local_name is not None:
            meta = (sha256, size_bytes)
            existing = local_artifacts.get(local_name)
            if existing is not None and existing != meta:
                raise DeployError(
                    f"conflicting sha256/size_bytes for local artifact '{local_name}'"
                )
            local_artifacts[local_name] = meta

        inst_url = entry.get("installer_url")
        inst_sha = entry.get("installer_sha256")
        inst_size = entry.get("installer_size_bytes")
        inst_flags = [inst_url is not None, inst_sha is not None, inst_size is not None]
        if any(inst_flags) and not all(inst_flags):
            raise DeployError(
                f"incomplete installer_* metadata for target '{target_key}'"
            )
        if all(inst_flags):
            if not isinstance(inst_sha, str) or not _SHA256_RE.fullmatch(inst_sha):
                raise DeployError(f"invalid installer_sha256 for target '{target_key}'")
            if (
                not isinstance(inst_size, int)
                or isinstance(inst_size, bool)
                or inst_size <= 0
                or inst_size > MAX_ARTIFACT_BYTES
            ):
                raise DeployError(
                    f"invalid installer_size_bytes for target '{target_key}': {inst_size!r}"
                )
            inst_local = _validate_manifest_url(
                inst_url, target_key, "installer_url", require_exe=True
            )
            if inst_local is not None:
                meta = (inst_sha, inst_size)
                existing = local_artifacts.get(inst_local)
                if existing is not None and existing != meta:
                    raise DeployError(
                        f"conflicting sha256/size_bytes for local artifact '{inst_local}'"
                    )
                local_artifacts[inst_local] = meta

    for filename, (expected_sha, expected_size) in sorted(local_artifacts.items()):
        _verify_local_artifact(release_dir, filename, expected_sha, expected_size)

    return ValidatedRelease(
        version=version,
        manifest_path=manifest_path,
        artifacts=tuple(sorted(local_artifacts.keys())),
    )


def build_ssh_incus_argv(cfg: RemoteConfig, inner_script: str) -> list[str]:
    """Build SSH argv executing inner_script inside the homesrv Incus container."""
    remote_cmd = shlex.join(["incus", "exec", cfg.container, "--", "bash", "-lc", inner_script])
    return ["ssh", "-o", "BatchMode=yes", "--", cfg.ssh_host, remote_cmd]


def build_health_argv(base_url: str, path: str = "/readyz") -> list[str]:
    return ["curl", "-fsS", "--max-time", "10", f"{base_url}{path}"]


def build_status_plan(cfg: RemoteConfig, *, skip_health: bool = False) -> list[list[str]]:
    inner = f"set -euo pipefail; cd {shlex.quote(cfg.remote_dir)} && docker compose ps"
    cmds = [build_ssh_incus_argv(cfg, inner)]
    if not skip_health:
        cmds.append(build_health_argv(cfg.base_url, "/healthz"))
        cmds.append(build_health_argv(cfg.base_url, "/readyz"))
    return cmds


def build_deploy_plan(
    cfg: RemoteConfig,
    *,
    ref: str | None = None,
    no_pull: bool = False,
    no_build: bool = False,
    services: Sequence[str] = (),
    skip_health: bool = False,
) -> list[list[str]]:
    valid_services = validate_services(services)
    steps: list[str] = ["set -euo pipefail", f"cd {shlex.quote(cfg.remote_dir)}"]

    if not no_pull:
        steps.append("git fetch --prune")
        if ref is not None:
            valid_ref = validate_git_ref(ref)
            steps.append(f"git checkout {shlex.quote(valid_ref)}")
        steps.append("git pull --ff-only")

    steps.append("docker compose config -q")

    up_parts = ["docker", "compose", "up", "-d"]
    if not no_build:
        up_parts.append("--build")
    up_parts.extend(valid_services)
    steps.append(shlex.join(up_parts))
    steps.append("docker compose ps")

    inner = " && ".join(steps)
    cmds = [build_ssh_incus_argv(cfg, inner)]
    if not skip_health:
        cmds.append(build_health_argv(cfg.base_url))
    return cmds


def build_restart_plan(cfg: RemoteConfig, *, services: Sequence[str] = ()) -> list[list[str]]:
    valid_services = validate_services(services)
    restart_cmd = shlex.join(["docker", "compose", "restart", *valid_services])
    inner = (
        f"set -euo pipefail; cd {shlex.quote(cfg.remote_dir)} && {restart_cmd} && docker compose ps"
    )
    return [build_ssh_incus_argv(cfg, inner)]


def build_publish_release_pipeline(
    cfg: RemoteConfig,
    release_dir: Path,
    validated: ValidatedRelease,
) -> tuple[list[str], list[str]]:
    """Build (local_tar_argv, remote_ssh_argv) for staging and atomic switch of releases/."""
    # Never pass -h/--dereference to tar so symlinks are never silently followed.
    tar_argv = ["tar", "-C", str(release_dir), "-cf", "-", "manifest.json", *validated.artifacts]

    releases_dir = f"{cfg.remote_dir.rstrip('/')}/releases"
    stage_template = f"{cfg.remote_dir.rstrip('/')}/.releases-stage.XXXXXX"

    lines = [
        "set -euo pipefail",
        f"releases_dir={shlex.quote(releases_dir)}",
        '[ ! -L "$releases_dir" ]',
        'mkdir -p -- "$releases_dir"',
        '[ ! -L "$releases_dir" ]',
        f'stage="$(mktemp -d {shlex.quote(stage_template)})"',
        'cleanup() { rm -rf -- "$stage"; }',
        "trap cleanup EXIT",
        'tar -xf - -C "$stage"',
        '[ -z "$(find "$stage" -type l)" ]',
        'find "$stage" -type f -exec chmod 0644 {} +',
        '[ ! -L "$stage/manifest.json" ] && [ -f "$stage/manifest.json" ]',
        '[ ! -L "$releases_dir" ]',
    ]
    # Move artifacts first, then atomically replace manifest.json last so the bind-mounted
    # releases/ directory inode stays intact and clients never observe a dangling manifest.
    for artifact in validated.artifacts:
        q_art = shlex.quote(artifact)
        lines.append(f'[ ! -L "$stage/"{q_art} ] && [ -f "$stage/"{q_art} ]')
        lines.append(f'mv -f -- "$stage/"{q_art} "$releases_dir/"{q_art}')
    lines.append('mv -f -- "$stage/manifest.json" "$releases_dir/manifest.json"')

    inner = "; ".join(lines)
    ssh_argv = build_ssh_incus_argv(cfg, inner)
    return tar_argv, ssh_argv


def build_backup_plan(
    cfg: RemoteConfig,
    *,
    backup_root: str = DEFAULT_BACKUP_ROOT,
    retention_days: int = DEFAULT_RETENTION_DAYS,
) -> list[list[str]]:
    valid_root = validate_posix_abs_path(backup_root, "--backup-root")
    if retention_days < 0:
        raise DeployError(f"--retention-days must be >= 0, got {retention_days}")
    inner = (
        f"set -euo pipefail; cd {shlex.quote(cfg.remote_dir)} && "
        f"BACKUP_ROOT={shlex.quote(valid_root)} "
        f"RETENTION_DAYS={shlex.quote(str(retention_days))} ./backup-rudis.sh"
    )
    return [build_ssh_incus_argv(cfg, inner)]


def default_local_compose_file() -> Path:
    return Path(__file__).resolve().parent.parent / "deploy" / "homesrv" / "docker-compose.yml"


def build_local_config_cmd(
    compose_file: Path, *, quiet: bool = True
) -> tuple[list[str], dict[str, str]]:
    if not compose_file.is_file():
        raise DeployError(f"docker-compose file not found: {compose_file}")
    argv = ["docker", "compose", "-f", str(compose_file), "config"]
    if quiet:
        argv.append("-q")
    env_overlay = {
        key: val for key, val in PLACEHOLDER_COMPOSE_ENV.items() if not os.environ.get(key)
    }
    return argv, env_overlay


def build_remote_config_plan(cfg: RemoteConfig, *, quiet: bool = True) -> list[list[str]]:
    if not quiet:
        raise DeployError("printing expanded remote compose config is disallowed (would leak secrets)")
    inner = f"set -euo pipefail; cd {shlex.quote(cfg.remote_dir)} && docker compose config -q"
    return [build_ssh_incus_argv(cfg, inner)]


def _run_commands(
    commands: Sequence[list[str]],
    *,
    dry_run: bool,
    env_overlay: dict[str, str] | None = None,
    stream: Any = None,
) -> None:
    out = stream if stream is not None else sys.stdout
    for argv in commands:
        if dry_run:
            if env_overlay:
                prefix = " ".join(f"{k}={shlex.quote(v)}" for k, v in sorted(env_overlay.items()))
                print(f"[dry-run] {prefix} {shlex.join(argv)}", file=out)
            else:
                print(f"[dry-run] {shlex.join(argv)}", file=out)
            continue

        run_env = os.environ.copy()
        if env_overlay:
            run_env.update(env_overlay)
        proc = subprocess.run(argv, env=run_env, check=False)
        if proc.returncode != 0:
            raise DeployError(f"command failed (exit {proc.returncode}): {shlex.join(argv)}")


def _run_pipeline(
    left_argv: list[str],
    right_argv: list[str],
    *,
    dry_run: bool,
    stream: Any = None,
) -> None:
    out = stream if stream is not None else sys.stdout
    if dry_run:
        print(f"[dry-run] {shlex.join(left_argv)} | {shlex.join(right_argv)}", file=out)
        return

    with subprocess.Popen(left_argv, stdout=subprocess.PIPE) as left_proc:
        assert left_proc.stdout is not None
        with subprocess.Popen(right_argv, stdin=left_proc.stdout) as right_proc:
            left_proc.stdout.close()
            right_rc = right_proc.wait()
        left_rc = left_proc.wait()

    if left_rc != 0:
        raise DeployError(f"pipeline source failed (exit {left_rc}): {shlex.join(left_argv)}")
    if right_rc != 0:
        raise DeployError(f"pipeline target failed (exit {right_rc}): {shlex.join(right_argv)}")


def _add_common_options(parser: argparse.ArgumentParser, *, suppress_defaults: bool) -> None:
    dry_kwargs: dict[str, Any] = {"action": "store_true", "help": "Print commands without executing."}
    str_default = argparse.SUPPRESS if suppress_defaults else None
    if suppress_defaults:
        dry_kwargs["default"] = argparse.SUPPRESS

    parser.add_argument("--dry-run", **dry_kwargs)
    parser.add_argument(
        "--ssh-host",
        default=str_default,
        help=f"SSH target for homesrv (default: {DEFAULT_SSH_HOST}).",
    )
    parser.add_argument(
        "--container",
        default=str_default,
        help=f"Incus container name (default: {DEFAULT_CONTAINER}).",
    )
    parser.add_argument(
        "--remote-dir",
        default=str_default,
        help=f"Compose directory inside container (default: {DEFAULT_REMOTE_DIR}).",
    )
    parser.add_argument(
        "--base-url",
        default=str_default,
        help=f"Public Rudis base URL for health checks (default: {DEFAULT_BASE_URL}).",
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="homesrv_deploy.py",
        description="Manage Rudis deployment on homesrv (Incus + Docker Compose).",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run built-in unit and dry-run tests without SSH or Docker.",
    )
    _add_common_options(parser, suppress_defaults=False)

    sub = parser.add_subparsers(dest="command")

    p_status = sub.add_parser("status", help="Show docker compose status and public health.")
    _add_common_options(p_status, suppress_defaults=True)
    p_status.add_argument("--skip-health", action="store_true", help="Skip HTTP health check.")

    p_deploy = sub.add_parser("deploy", help="Pull updates, rebuild, and restart homesrv stack.")
    _add_common_options(p_deploy, suppress_defaults=True)
    p_deploy.add_argument("--ref", help="Optional git branch/tag to check out before pulling.")
    p_deploy.add_argument("--no-pull", action="store_true", help="Skip git fetch/pull.")
    p_deploy.add_argument("--no-build", action="store_true", help="Skip --build in docker compose up.")
    p_deploy.add_argument(
        "--service",
        dest="services",
        action="append",
        default=[],
        help="Limit deploy to specific compose service(s) (repeatable).",
    )
    p_deploy.add_argument("--skip-health", action="store_true", help="Skip HTTP health check.")

    p_restart = sub.add_parser("restart", help="Restart all or selected compose services.")
    _add_common_options(p_restart, suppress_defaults=True)
    p_restart.add_argument(
        "--service",
        dest="services_opt",
        action="append",
        default=[],
        help="Service to restart (repeatable).",
    )
    p_restart.add_argument(
        "services",
        nargs="*",
        help="Optional positional service names to restart.",
    )

    p_pub = sub.add_parser(
        "publish-release",
        help="Validate manifest.json + artifacts locally and atomically publish to releases/.",
    )
    _add_common_options(p_pub, suppress_defaults=True)
    p_pub.add_argument(
        "--dir",
        required=True,
        dest="release_dir",
        help="Local directory containing manifest.json and release artifacts.",
    )

    p_backup = sub.add_parser("backup", help="Trigger backup-rudis.sh inside the homesrv container.")
    _add_common_options(p_backup, suppress_defaults=True)
    p_backup.add_argument(
        "--backup-root",
        default=DEFAULT_BACKUP_ROOT,
        help=f"Backup destination root inside container (default: {DEFAULT_BACKUP_ROOT}).",
    )
    p_backup.add_argument(
        "--retention-days",
        type=int,
        default=DEFAULT_RETENTION_DAYS,
        help=f"Backup retention period in days (default: {DEFAULT_RETENTION_DAYS}).",
    )

    p_cfg = sub.add_parser("config", help="Validate docker-compose.yml locally or remotely.")
    _add_common_options(p_cfg, suppress_defaults=True)
    p_cfg.add_argument(
        "--remote",
        action="store_true",
        help="Validate docker compose config inside the remote homesrv container.",
    )
    p_cfg.add_argument(
        "--compose-file",
        default=None,
        help="Local docker-compose.yml path (default: deploy/homesrv/docker-compose.yml).",
    )
    p_cfg.add_argument(
        "-q",
        "--quiet",
        action="store_true",
        help="Validate silently with -q (default; kept for CLI compatibility).",
    )
    p_cfg.add_argument(
        "--print-config",
        action="store_true",
        help="Print expanded local compose config to stdout (local only; disallowed with --remote).",
    )

    return parser


def resolve_remote_config(args: argparse.Namespace) -> RemoteConfig:
    ssh_host = validate_ssh_host(
        args.ssh_host or os.environ.get("RUDIS_OPS_SSH_HOST") or DEFAULT_SSH_HOST
    )
    container = validate_container(
        args.container or os.environ.get("RUDIS_OPS_INCUS_CONTAINER") or DEFAULT_CONTAINER
    )
    remote_dir = validate_posix_abs_path(
        args.remote_dir or os.environ.get("RUDIS_OPS_COMPOSE_DIR") or DEFAULT_REMOTE_DIR,
        "--remote-dir",
    )
    base_url = validate_base_url(
        args.base_url or os.environ.get("RUDIS_OPS_BASE_URL") or DEFAULT_BASE_URL
    )
    return RemoteConfig(
        ssh_host=ssh_host,
        container=container,
        remote_dir=remote_dir,
        base_url=base_url,
        dry_run=bool(getattr(args, "dry_run", False)),
    )


def dispatch(args: argparse.Namespace, *, stream: Any = None) -> int:
    cfg = resolve_remote_config(args)
    cmd = args.command

    if cmd == "status":
        plan = build_status_plan(cfg, skip_health=args.skip_health)
        _run_commands(plan, dry_run=cfg.dry_run, stream=stream)
        return 0

    if cmd == "deploy":
        plan = build_deploy_plan(
            cfg,
            ref=args.ref,
            no_pull=args.no_pull,
            no_build=args.no_build,
            services=args.services,
            skip_health=args.skip_health,
        )
        _run_commands(plan, dry_run=cfg.dry_run, stream=stream)
        return 0

    if cmd == "restart":
        combined_services = [*args.services_opt, *args.services]
        plan = build_restart_plan(cfg, services=combined_services)
        _run_commands(plan, dry_run=cfg.dry_run, stream=stream)
        return 0

    if cmd == "publish-release":
        raw_release_dir = Path(args.release_dir)
        validated = validate_release_dir(raw_release_dir)
        release_dir = raw_release_dir.resolve()
        out = stream if stream is not None else sys.stdout
        print(
            f"Validated release v{validated.version} ({len(validated.artifacts)} local artifact(s))",
            file=out,
        )
        tar_argv, ssh_argv = build_publish_release_pipeline(cfg, release_dir, validated)
        _run_pipeline(tar_argv, ssh_argv, dry_run=cfg.dry_run, stream=stream)
        return 0

    if cmd == "backup":
        plan = build_backup_plan(
            cfg,
            backup_root=args.backup_root,
            retention_days=args.retention_days,
        )
        _run_commands(plan, dry_run=cfg.dry_run, stream=stream)
        return 0

    if cmd == "config":
        if args.quiet and args.print_config:
            raise DeployError("cannot combine --quiet with --print-config")
        if args.remote:
            if args.print_config:
                raise DeployError(
                    "--print-config is not allowed with --remote (would expose production secrets)"
                )
            plan = build_remote_config_plan(cfg, quiet=True)
            _run_commands(plan, dry_run=cfg.dry_run, stream=stream)
        else:
            compose_path = (
                Path(args.compose_file).resolve()
                if args.compose_file
                else default_local_compose_file()
            )
            argv, env_overlay = build_local_config_cmd(
                compose_path, quiet=not args.print_config
            )
            _run_commands([argv], dry_run=cfg.dry_run, env_overlay=env_overlay, stream=stream)
        return 0

    raise DeployError(f"unknown command: {cmd!r}")


def _write_valid_release(dir_path: Path) -> dict[str, Any]:
    linux_bytes = b"rudis-linux-archive-payload"
    win_bytes = b"rudis-win-zip-payload"
    inst_bytes = b"rudis-win-setup-exe-payload"

    (dir_path / "rudis-1.2.3-linux.zip").write_bytes(linux_bytes)
    (dir_path / "rudis-1.2.3-win.zip").write_bytes(win_bytes)
    (dir_path / "rudis-1.2.3-setup.exe").write_bytes(inst_bytes)

    manifest = {
        "schema_version": 1,
        "version": "1.2.3",
        "published_at": "2026-01-01T00:00:00Z",
        "targets": {
            "linux-x86_64": {
                "url": "/api/v1/updates/artifacts/rudis-1.2.3-linux.zip",
                "sha256": hashlib.sha256(linux_bytes).hexdigest(),
                "size_bytes": len(linux_bytes),
            },
            "windows-x86_64": {
                "url": "/api/v1/updates/artifacts/rudis-1.2.3-win.zip",
                "sha256": hashlib.sha256(win_bytes).hexdigest(),
                "size_bytes": len(win_bytes),
                "installer_url": "/api/v1/updates/artifacts/rudis-1.2.3-setup.exe",
                "installer_sha256": hashlib.sha256(inst_bytes).hexdigest(),
                "installer_size_bytes": len(inst_bytes),
            },
        },
    }
    (dir_path / "manifest.json").write_text(json.dumps(manifest, indent=2), encoding="utf-8")
    return manifest


def _assert_raises(exc_type: type[BaseException], fn: Any, label: str) -> None:
    try:
        fn()
    except exc_type:
        return
    raise AssertionError(f"expected {exc_type.__name__} for case: {label}")


def run_self_test() -> int:
    parser = build_parser()

    with tempfile.TemporaryDirectory(prefix="rudis-homesrv-selftest-") as tmp:
        tmp_path = Path(tmp)
        rel_dir = tmp_path / "release-ok"
        rel_dir.mkdir()
        _write_valid_release(rel_dir)

        # 1. Dry-run of every subcommand (both --dry-run before and after subcommand).
        subcmd_cases: list[list[str]] = [
            ["status", "--dry-run"],
            ["--dry-run", "status", "--skip-health"],
            ["deploy", "--dry-run", "--ref", "main", "--service", "rudis-server"],
            ["restart", "--dry-run", "rudis-server", "openresty"],
            ["publish-release", "--dry-run", "--dir", str(rel_dir)],
            ["backup", "--dry-run", "--retention-days", "7"],
            ["config", "--dry-run"],
            ["config", "--remote", "--dry-run", "-q"],
        ]
        for argv in subcmd_cases:
            buf = io.StringIO()
            args = parser.parse_args(argv)
            rc = dispatch(args, stream=buf)
            assert rc == 0, f"non-zero rc for {argv}"
            output = buf.getvalue()
            assert "[dry-run]" in output, f"missing [dry-run] marker for {argv}: {output}"

        # 2. Verify publish-release dry-run orders artifacts before atomic manifest.json move
        #    and enforces remote symlink / chmod guards without tar -h dereferencing.
        buf = io.StringIO()
        args = parser.parse_args(["publish-release", "--dry-run", "--dir", str(rel_dir)])
        assert dispatch(args, stream=buf) == 0
        pub_out = buf.getvalue()
        assert "Validated release v1.2.3 (3 local artifact(s))" in pub_out
        assert "rudis-1.2.3-linux.zip" in pub_out
        assert "rudis-1.2.3-setup.exe" in pub_out
        assert 'find "$stage" -type l' in pub_out
        assert 'find "$stage" -type f -exec chmod 0644 {} +' in pub_out
        assert '[ ! -L "$releases_dir" ]' in pub_out
        tar_argv, _ = build_publish_release_pipeline(
            RemoteConfig(
                ssh_host=DEFAULT_SSH_HOST,
                container=DEFAULT_CONTAINER,
                remote_dir=DEFAULT_REMOTE_DIR,
                base_url=DEFAULT_BASE_URL,
                dry_run=True,
            ),
            rel_dir,
            validate_release_dir(rel_dir),
        )
        assert "-h" not in tar_argv and "--dereference" not in tar_argv
        art_pos = pub_out.rfind("rudis-1.2.3-win.zip")
        manifest_mv_pos = pub_out.rfind('"$releases_dir/manifest.json"')
        assert art_pos != -1 and manifest_mv_pos != -1 and art_pos < manifest_mv_pos, (
            "manifest.json must be moved last for atomic release switch"
        )

        # 3. Verify config uses -q by default (local and remote), allows local --print-config,
        #    and rejects --remote --print-config to avoid leaking secrets.
        buf = io.StringIO()
        saved_env = {k: os.environ.pop(k, None) for k in PLACEHOLDER_COMPOSE_ENV}
        try:
            args = parser.parse_args(["config", "--dry-run"])
            assert dispatch(args, stream=buf) == 0
            cfg_out = buf.getvalue()
            assert "config -q" in cfg_out, f"local config must default to -q: {cfg_out}"
            for key in PLACEHOLDER_COMPOSE_ENV:
                assert f"{key}=" in cfg_out, f"missing placeholder {key} in local config dry-run"

            buf_print = io.StringIO()
            args_print = parser.parse_args(["config", "--dry-run", "--print-config"])
            assert dispatch(args_print, stream=buf_print) == 0
            assert "config -q" not in buf_print.getvalue()

            buf_remote = io.StringIO()
            args_remote = parser.parse_args(["config", "--remote", "--dry-run"])
            assert dispatch(args_remote, stream=buf_remote) == 0
            assert "docker compose config -q" in buf_remote.getvalue()

            args_remote_print = parser.parse_args(
                ["config", "--remote", "--dry-run", "--print-config"]
            )
            _assert_raises(
                DeployError,
                lambda: dispatch(args_remote_print, stream=io.StringIO()),
                "remote config --print-config must be rejected",
            )
        finally:
            for k, v in saved_env.items():
                if v is not None:
                    os.environ[k] = v

        # 4. Negative manifest cases: missing artifact, broken JSON, missing manifest,
        #    bad sha256, path traversal filename, and symlinks (release_dir, manifest, artifact).
        missing_art_dir = tmp_path / "missing-art"
        missing_art_dir.mkdir()
        _write_valid_release(missing_art_dir)
        (missing_art_dir / "rudis-1.2.3-linux.zip").unlink()
        _assert_raises(DeployError, lambda: validate_release_dir(missing_art_dir), "missing artifact")

        broken_json_dir = tmp_path / "broken-json"
        broken_json_dir.mkdir()
        (broken_json_dir / "manifest.json").write_text("{not valid json", encoding="utf-8")
        _assert_raises(DeployError, lambda: validate_release_dir(broken_json_dir), "broken JSON")

        no_manifest_dir = tmp_path / "no-manifest"
        no_manifest_dir.mkdir()
        _assert_raises(DeployError, lambda: validate_release_dir(no_manifest_dir), "missing manifest")

        bad_sha_dir = tmp_path / "bad-sha"
        bad_sha_dir.mkdir()
        _write_valid_release(bad_sha_dir)
        (bad_sha_dir / "rudis-1.2.3-linux.zip").write_bytes(b"corrupted-same-len-bytes!!!")
        _assert_raises(DeployError, lambda: validate_release_dir(bad_sha_dir), "sha256 mismatch")

        traversal_dir = tmp_path / "traversal"
        traversal_dir.mkdir()
        manifest = _write_valid_release(traversal_dir)
        manifest["targets"]["linux-x86_64"]["url"] = "/api/v1/updates/artifacts/../evil.zip"
        (traversal_dir / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
        _assert_raises(DeployError, lambda: validate_release_dir(traversal_dir), "path traversal")

        for idx, bad_target_url in enumerate(
            (
                "/api/v1/updates/artifacts/rudis-1.2.3-linux.tar.gz",
                "/api/v1/updates/artifacts/rudis-1.2.3-macos.dmg",
                "https://downloads.rudis.example/rudis-1.2.3-linux.tar.gz",
                "https://downloads.rudis.example/rudis-1.2.3-macos.dmg",
                "https://downloads.rudis.example/.zip",
                "https://downloads.rudis.example/a.tar.gz?file=a.zip",
            )
        ):
            bad_ext_dir = tmp_path / f"bad-ext-{idx}"
            bad_ext_dir.mkdir()
            manifest = _write_valid_release(bad_ext_dir)
            manifest["targets"]["linux-x86_64"]["url"] = bad_target_url
            (bad_ext_dir / "manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
            _assert_raises(
                DeployError,
                lambda d=bad_ext_dir: validate_release_dir(d),
                f"non-.zip target url {bad_target_url!r}",
            )

        symlink_rel_dir = tmp_path / "release-link"
        symlink_rel_dir.symlink_to(rel_dir)
        _assert_raises(DeployError, lambda: validate_release_dir(symlink_rel_dir), "symlink release_dir")
        _assert_raises(
            DeployError,
            lambda: dispatch(
                parser.parse_args(["publish-release", "--dry-run", "--dir", str(symlink_rel_dir)]),
                stream=io.StringIO(),
            ),
            "dispatch symlink release_dir",
        )

        symlink_manifest_dir = tmp_path / "symlink-manifest"
        symlink_manifest_dir.mkdir()
        _write_valid_release(symlink_manifest_dir)
        (symlink_manifest_dir / "manifest.json").unlink()
        (symlink_manifest_dir / "manifest.json").symlink_to(rel_dir / "manifest.json")
        _assert_raises(
            DeployError,
            lambda: validate_release_dir(symlink_manifest_dir),
            "symlink manifest.json",
        )

        symlink_art_dir = tmp_path / "symlink-artifact"
        symlink_art_dir.mkdir()
        _write_valid_release(symlink_art_dir)
        (symlink_art_dir / "rudis-1.2.3-linux.zip").unlink()
        (symlink_art_dir / "rudis-1.2.3-linux.zip").symlink_to(
            rel_dir / "rudis-1.2.3-linux.zip"
        )
        _assert_raises(
            DeployError,
            lambda: validate_release_dir(symlink_art_dir),
            "symlink artifact",
        )

        # 5. Negative service / container / ssh-host validation.
        _assert_raises(
            DeployError,
            lambda: validate_services(["rudis-server; rm -rf /"]),
            "shell injection in service name",
        )
        _assert_raises(DeployError, lambda: validate_services(["unknown-svc"]), "unknown service")
        _assert_raises(DeployError, lambda: validate_container("rudis;id"), "bad container name")
        _assert_raises(DeployError, lambda: validate_ssh_host("-oProxyCommand=id"), "ssh option injection")
        _assert_raises(DeployError, lambda: validate_git_ref("main;id"), "bad git ref")

        # 6. Shell escaping verification: remote_dir with spaces, quotes, and command substitution.
        tricky_dir = "/opt/rudis 'quoted' $(whoami); echo pwned"
        cfg = RemoteConfig(
            ssh_host=DEFAULT_SSH_HOST,
            container=DEFAULT_CONTAINER,
            remote_dir=tricky_dir,
            base_url=DEFAULT_BASE_URL,
            dry_run=True,
        )
        plan = build_status_plan(cfg, skip_health=True)
        ssh_argv = plan[0]
        assert ssh_argv[:4] == ["ssh", "-o", "BatchMode=yes", "--"]
        remote_tokens = shlex.split(ssh_argv[5])
        assert remote_tokens[:5] == ["incus", "exec", DEFAULT_CONTAINER, "--", "bash"]
        assert remote_tokens[5] == "-lc"
        inner_script = remote_tokens[6]
        assert f"cd {shlex.quote(tricky_dir)}" in inner_script
        assert "$(whoami)" not in inner_script.replace(shlex.quote(tricky_dir), "")

    print("homesrv_deploy.py self-test: OK")
    return 0


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.self_test:
        return run_self_test()
    if not args.command:
        parser.print_help(sys.stderr)
        return 2
    try:
        return dispatch(args)
    except DeployError as exc:
        print(f"homesrv_deploy.py: ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
