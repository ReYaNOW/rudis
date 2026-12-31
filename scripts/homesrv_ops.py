#!/usr/bin/env python3
"""Read-only operations CLI and client library for Rudis on homesrv."""

from __future__ import annotations

import argparse
import dataclasses
import datetime
import json
import os
import pathlib
import re
import shlex
import subprocess
import sys
import urllib.error
import urllib.parse
import urllib.request
from typing import Any, Callable

DEFAULT_ENV_FILE = pathlib.Path.home() / ".config" / "rudis-ops" / "homesrv.env"
DEFAULT_BASE_URL = "https://rudis.wexy-dev.ru"
DEFAULT_ADMIN_USERNAME = "admin"
DEFAULT_SSH_HOST = "reyan@192.168.0.231"
DEFAULT_INCUS_CONTAINER = "rudis"
DEFAULT_COMPOSE_DIR = "/opt/rudis/deploy/homesrv"
DEFAULT_HTTP_TIMEOUT = 15.0
DEFAULT_SSH_TIMEOUT = 20.0
USER_AGENT = "rudis-ops/1.0"

ALLOWED_SERVICES = frozenset({"rudis-server", "livekit", "openresty", "postgres", "all"})
ALLOWED_LEVELS = frozenset({"error", "warn", "info", "debug"})
LEVEL_ORDER: dict[str, int] = {"debug": 10, "info": 20, "warn": 30, "error": 40}

SINCE_RE = re.compile(r"^(?:[0-9]+[smhd]|[0-9][0-9T:.Z+-]{9,31})$")
REPORT_ID_RE = re.compile(r"^[A-Za-z0-9_-]{1,128}$")
SSH_HOST_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._@-]{0,127}$")
INCUS_CONTAINER_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$")
COMPOSE_DIR_RE = re.compile(r"^/[A-Za-z0-9._/-]{1,255}$")

COMPOSE_PREFIX_RE = re.compile(r"^(?P<container>[A-Za-z0-9_.-]+)\s*\|\s*(?P<rest>.*)$")
DOCKER_TS_RE = re.compile(
    r"^(?P<ts>\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2}))\s+(?P<payload>.*)$"
)
NGINX_ERROR_RE = re.compile(
    r"^(?P<ts>\d{4}/\d{2}/\d{2}\s+\d{2}:\d{2}:\d{2})\s+\[(?P<level>[a-z]+)\]\s+(?P<msg>.*)$"
)
NGINX_ACCESS_RE = re.compile(
    r'^(?P<ip>\S+)\s+\S+\s+\S+\s+\[(?P<ts>[^\]]+)\]\s+"(?P<method>[A-Z]+)\s+(?P<uri>\S+)[^"]*"\s+(?P<status>\d{3})\s+(?P<bytes>\d+|-)'
)
PLAIN_LEVEL_RE = re.compile(
    r"\b(?P<level>FATAL|CRIT|CRITICAL|PANIC|ERROR|ERR|WARN|WARNING|INFO|DEBUG|TRACE)\b"
)
KV_REQUEST_ID_RE = re.compile(r"\b(?:request_id|req_id)[=:]\s*[\"']?(?P<val>[A-Za-z0-9_.:-]+)[\"']?")
KV_CALL_ID_RE = re.compile(r"\b(?:call_id|room|room_name)[=:]\s*[\"']?(?P<val>[A-Za-z0-9_.:-]+)[\"']?")

# Secret sanitizer patterns
_SECRET_KEY_ALT = (
    "password|refresh_token|access_token|rudis_master_secret|"
    "livekit_api_secret|livekit_api_key|api_key|secret|ticket|authorization"
)
AUTH_SCHEME_ESCAPED_RE = re.compile(r'(?i)\b((?:Bearer|Basic)\s+)\\"(?:\\\\.|[^"\\])*\\"')
AUTH_SCHEME_QUOTED_RE = re.compile(r'(?i)\b((?:Bearer|Basic)\s+)(["\'])(?:\\.|[^"\'\\])*\2')
BEARER_RE = re.compile(r"(?i)\b((?:Bearer|Basic)\s+)[A-Za-z0-9._~+/=-]+")
JWT_RE = re.compile(r"\beyJ[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]*\b")
ESCAPED_JSON_SECRET_RE = re.compile(
    rf'(?i)(\\"(?:{_SECRET_KEY_ALT})\\"\s*:\s*)\\"(?:\\\\.|[^"\\])*\\"'
)
JSON_SECRET_RE = re.compile(
    rf'(?i)("(?:{_SECRET_KEY_ALT})"\s*:\s*)"(?:\\.|[^"\\])*"'
)
KV_SECRET_RE = re.compile(
    rf'(?i)\b({_SECRET_KEY_ALT})\b(\s*[=:]\s*)'
    r'(?!(?:Bearer|Basic)\s+\[REDACTED\]|\[REDACTED(?:_JWT)?\])'
    r'(?:Some\(\s*(?:\\"(?:\\\\.|[^"\\])*\\"|"(?:\\.|[^"\\])*"|\'(?:\\.|[^\'\\])*\'|[^)\s,;}\]]+)\s*\)'
    r'|\\"(?:\\\\.|[^"\\])*\\"'
    r'|"(?:\\.|[^"\\])*"'
    r'|\'(?:\\.|[^\'\\])*\''
    r'|[^\s,;}\]]+)'
)
SECRET_DICT_KEYS = frozenset(
    {
        "password",
        "refresh_token",
        "access_token",
        "rudis_master_secret",
        "livekit_api_secret",
        "livekit_api_key",
        "api_key",
        "secret",
        "ticket",
        "authorization",
    }
)

HttpTransport = Callable[
    [str, str, dict[str, str], bytes | None, float],
    tuple[int, dict[str, str], bytes],
]
SshRunner = Callable[[list[str], float], tuple[int, str, str]]


class OpsError(Exception):
    """Base error for Rudis ops operations."""


class OpsConfigError(OpsError):
    """Invalid or incomplete ops configuration."""


class OpsValidationError(OpsError):
    """Invalid user/tool argument."""


class OpsHttpError(OpsError):
    """HTTP transport or non-2xx API error."""

    def __init__(self, message: str, status_code: int | None = None, body: str = "") -> None:
        super().__init__(message)
        self.status_code = status_code
        self.body = body


class OpsSshError(OpsError):
    """SSH transport or remote command error."""

    def __init__(self, message: str, returncode: int | None = None, stderr: str = "") -> None:
        super().__init__(message)
        self.returncode = returncode
        self.stderr = stderr


def sanitize_text(text: str) -> str:
    """Mask Bearer/Basic tokens, JWTs, passwords, API keys, tickets, and secrets."""
    if not text:
        return text
    cleaned = AUTH_SCHEME_ESCAPED_RE.sub(r"\1[REDACTED]", text)
    cleaned = AUTH_SCHEME_QUOTED_RE.sub(r"\1[REDACTED]", cleaned)
    cleaned = BEARER_RE.sub(r"\1[REDACTED]", cleaned)
    cleaned = JWT_RE.sub("[REDACTED_JWT]", cleaned)
    cleaned = ESCAPED_JSON_SECRET_RE.sub(r'\1\"[REDACTED]\"', cleaned)
    cleaned = JSON_SECRET_RE.sub(r'\1"[REDACTED]"', cleaned)
    cleaned = KV_SECRET_RE.sub(r"\1\2[REDACTED]", cleaned)
    return cleaned


def sanitize_value(value: Any) -> Any:
    """Recursively sanitize dicts, lists, and strings."""
    if isinstance(value, str):
        return sanitize_text(value)
    if isinstance(value, list):
        return [sanitize_value(item) for item in value]
    if isinstance(value, dict):
        result: dict[str, Any] = {}
        for k, v in value.items():
            key_lower = str(k).lower()
            if key_lower in SECRET_DICT_KEYS and v is not None and v != "":
                result[k] = "[REDACTED]"
            else:
                result[k] = sanitize_value(v)
        return result
    return value


def parse_env_file(path: pathlib.Path) -> dict[str, str]:
    """Parse a simple KEY=VALUE env file."""
    if not path.is_file():
        return {}
    parsed: dict[str, str] = {}
    for raw_line in path.read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        if line.startswith("export "):
            line = line[len("export ") :].strip()
        if "=" not in line:
            continue
        key, val = line.split("=", 1)
        key = key.strip()
        val = val.strip()
        if len(val) >= 2 and val[0] == val[-1] and val[0] in ("'", '"'):
            val = val[1:-1]
        if key:
            parsed[key] = val
    return parsed


def _parse_positive_float(raw: str, name: str) -> float:
    try:
        val = float(raw)
    except ValueError as exc:
        raise OpsConfigError(f"{name} must be a positive number, got {raw!r}") from exc
    if val <= 0:
        raise OpsConfigError(f"{name} must be > 0, got {val}")
    return val


@dataclasses.dataclass(frozen=True)
class OpsConfig:
    base_url: str = DEFAULT_BASE_URL
    admin_username: str = DEFAULT_ADMIN_USERNAME
    admin_password: str | None = None
    ssh_host: str = DEFAULT_SSH_HOST
    incus_container: str = DEFAULT_INCUS_CONTAINER
    compose_dir: str = DEFAULT_COMPOSE_DIR
    http_timeout: float = DEFAULT_HTTP_TIMEOUT
    ssh_timeout: float = DEFAULT_SSH_TIMEOUT

    def __post_init__(self) -> None:
        if not (self.base_url.startswith("http://") or self.base_url.startswith("https://")):
            raise OpsConfigError(
                f"RUDIS_OPS_BASE_URL must start with http:// or https://, got {self.base_url!r}"
            )
        if not SSH_HOST_RE.fullmatch(self.ssh_host):
            raise OpsConfigError(f"Invalid RUDIS_OPS_SSH_HOST: {self.ssh_host!r}")
        if not INCUS_CONTAINER_RE.fullmatch(self.incus_container):
            raise OpsConfigError(f"Invalid RUDIS_OPS_INCUS_CONTAINER: {self.incus_container!r}")
        if not COMPOSE_DIR_RE.fullmatch(self.compose_dir) or ".." in self.compose_dir.split("/"):
            raise OpsConfigError(f"Invalid RUDIS_OPS_COMPOSE_DIR: {self.compose_dir!r}")
        if self.http_timeout <= 0:
            raise OpsConfigError(f"RUDIS_OPS_HTTP_TIMEOUT must be > 0, got {self.http_timeout}")
        if self.ssh_timeout <= 0:
            raise OpsConfigError(f"RUDIS_OPS_SSH_TIMEOUT must be > 0, got {self.ssh_timeout}")

    @classmethod
    def load(
        cls,
        environ: dict[str, str] | None = None,
        env_file: pathlib.Path | str | None = None,
    ) -> OpsConfig:
        env = dict(os.environ) if environ is None else dict(environ)
        if env_file is not None:
            file_path = pathlib.Path(env_file).expanduser()
        else:
            override = env.get("RUDIS_OPS_ENV_FILE")
            file_path = pathlib.Path(override).expanduser() if override else DEFAULT_ENV_FILE

        file_vals = parse_env_file(file_path)

        def get_val(key: str, default: str | None) -> str | None:
            if key in env and env[key] != "":
                return env[key]
            if key in file_vals and file_vals[key] != "":
                return file_vals[key]
            return default

        base_url = (get_val("RUDIS_OPS_BASE_URL", DEFAULT_BASE_URL) or DEFAULT_BASE_URL).rstrip("/")
        admin_username = get_val("RUDIS_OPS_ADMIN_USERNAME", DEFAULT_ADMIN_USERNAME) or DEFAULT_ADMIN_USERNAME
        admin_password = get_val("RUDIS_OPS_ADMIN_PASSWORD", None)
        ssh_host = get_val("RUDIS_OPS_SSH_HOST", DEFAULT_SSH_HOST) or DEFAULT_SSH_HOST
        incus_container = (
            get_val("RUDIS_OPS_INCUS_CONTAINER", DEFAULT_INCUS_CONTAINER) or DEFAULT_INCUS_CONTAINER
        )
        compose_dir = (
            get_val("RUDIS_OPS_COMPOSE_DIR", DEFAULT_COMPOSE_DIR) or DEFAULT_COMPOSE_DIR
        ).rstrip("/")
        http_timeout = _parse_positive_float(
            get_val("RUDIS_OPS_HTTP_TIMEOUT", str(DEFAULT_HTTP_TIMEOUT)) or str(DEFAULT_HTTP_TIMEOUT),
            "RUDIS_OPS_HTTP_TIMEOUT",
        )
        ssh_timeout = _parse_positive_float(
            get_val("RUDIS_OPS_SSH_TIMEOUT", str(DEFAULT_SSH_TIMEOUT)) or str(DEFAULT_SSH_TIMEOUT),
            "RUDIS_OPS_SSH_TIMEOUT",
        )

        return cls(
            base_url=base_url,
            admin_username=admin_username,
            admin_password=admin_password,
            ssh_host=ssh_host,
            incus_container=incus_container,
            compose_dir=compose_dir,
            http_timeout=http_timeout,
            ssh_timeout=ssh_timeout,
        )


def validate_service(service: str) -> str:
    if not isinstance(service, str) or service not in ALLOWED_SERVICES:
        allowed = ", ".join(sorted(ALLOWED_SERVICES))
        raise OpsValidationError(f"Invalid service {service!r}; allowed: {allowed}")
    return service


def validate_since(since: str) -> str:
    if not isinstance(since, str) or not SINCE_RE.fullmatch(since):
        raise OpsValidationError(
            f"Invalid since {since!r}; expected <N><s|m|h|d> or ISO8601 timestamp"
        )
    return since


def validate_tail(tail: int | None, default: int = 200) -> int:
    if tail is None:
        return default
    if isinstance(tail, bool) or not isinstance(tail, int):
        raise OpsValidationError(f"tail must be an integer, got {tail!r}")
    return max(1, min(2000, tail))


def validate_level(level: str | None) -> str | None:
    if level is None or level == "":
        return None
    if not isinstance(level, str):
        raise OpsValidationError(f"level must be a string, got {level!r}")
    norm = level.strip().lower()
    if norm not in ALLOWED_LEVELS:
        allowed = ", ".join(sorted(ALLOWED_LEVELS))
        raise OpsValidationError(f"Invalid level {level!r}; allowed: {allowed}")
    return norm


def validate_hours(hours: int | None, default: int = 24) -> int:
    if hours is None:
        return default
    if isinstance(hours, bool) or not isinstance(hours, int) or hours < 1 or hours > 720:
        raise OpsValidationError(f"hours must be an integer in 1..=720, got {hours!r}")
    return hours


def validate_limit(limit: int | None) -> int | None:
    if limit is None:
        return None
    if isinstance(limit, bool) or not isinstance(limit, int) or limit < 1 or limit > 1000:
        raise OpsValidationError(f"limit must be an integer in 1..=1000, got {limit!r}")
    return limit


def validate_report_id(report_id: str) -> str:
    if not isinstance(report_id, str) or not REPORT_ID_RE.fullmatch(report_id):
        raise OpsValidationError(f"Invalid report_id {report_id!r}")
    return report_id


def normalize_level(raw: Any) -> str | None:
    if not isinstance(raw, str):
        return None
    low = raw.strip().lower()
    if low in ("error", "err", "fatal", "crit", "critical", "panic", "emerg", "alert"):
        return "error"
    if low in ("warn", "warning"):
        return "warn"
    if low in ("info", "notice", "log"):
        return "info"
    if low in ("debug", "trace"):
        return "debug"
    return None


def normalize_timestamp(raw: Any) -> str | None:
    """Convert ISO8601 string, nginx timestamp, or epoch seconds to UTC ISO8601 string."""
    if raw is None or raw == "":
        return None
    if isinstance(raw, (int, float)) and not isinstance(raw, bool):
        try:
            dt = datetime.datetime.fromtimestamp(float(raw), tz=datetime.timezone.utc)
            return dt.isoformat(timespec="milliseconds").replace("+00:00", "Z")
        except (OverflowError, OSError, ValueError):
            return None
    if not isinstance(raw, str):
        return None
    s = raw.strip()
    if not s:
        return None
    # Try ISO8601 (handling trailing Z and nanosecond fractional seconds)
    iso_candidate = s
    if iso_candidate.endswith("Z"):
        iso_candidate = iso_candidate[:-1] + "+00:00"
    # Python 3.11 fromisoformat handles up to 6 fractional digits; trim nanoseconds if needed
    iso_candidate = re.sub(r"(\.\d{6})\d+", r"\1", iso_candidate)
    try:
        dt = datetime.datetime.fromisoformat(iso_candidate)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=datetime.timezone.utc)
        else:
            dt = dt.astimezone(datetime.timezone.utc)
        return dt.isoformat(timespec="milliseconds").replace("+00:00", "Z")
    except ValueError:
        pass
    # Nginx error log: 2026/04/01 12:00:01
    for fmt in ("%Y/%m/%d %H:%M:%S", "%d/%b/%Y:%H:%M:%S %z", "%Y-%m-%d %H:%M:%S"):
        try:
            dt = datetime.datetime.strptime(s, fmt)
            if dt.tzinfo is None:
                dt = dt.replace(tzinfo=datetime.timezone.utc)
            else:
                dt = dt.astimezone(datetime.timezone.utc)
            return dt.isoformat(timespec="milliseconds").replace("+00:00", "Z")
        except ValueError:
            continue
    return None


def _parse_utc_dt(ts: str | None) -> datetime.datetime | None:
    if not ts:
        return None
    norm = normalize_timestamp(ts)
    if not norm:
        return None
    return datetime.datetime.fromisoformat(norm.replace("Z", "+00:00"))


def _infer_service_from_container(container: str, default_service: str) -> str:
    low = container.lower()
    for candidate in ("rudis-server", "livekit", "openresty", "postgres"):
        if candidate in low:
            return candidate
    return default_service if default_service != "all" else container


def _extract_first_str(mapping: dict[str, Any], *keys: str) -> str | None:
    for key in keys:
        val = mapping.get(key)
        if isinstance(val, str) and val != "":
            return val
    return None


def parse_log_line(raw_line: str, default_service: str = "rudis-server") -> dict[str, Any] | None:
    """Parse a single docker compose log line (JSON or plain text) into a normalized dict."""
    line = raw_line.rstrip("\r\n")
    if not line.strip():
        return None

    service = default_service
    rest = line
    prefix_match = COMPOSE_PREFIX_RE.match(rest)
    if prefix_match:
        service = _infer_service_from_container(prefix_match.group("container"), default_service)
        rest = prefix_match.group("rest")

    docker_ts: str | None = None
    ts_match = DOCKER_TS_RE.match(rest)
    if ts_match:
        docker_ts = normalize_timestamp(ts_match.group("ts"))
        payload = ts_match.group("payload").strip()
    else:
        payload = rest.strip()

    if payload.startswith("{"):
        try:
            obj = json.loads(payload)
        except json.JSONDecodeError:
            obj = None
        if isinstance(obj, dict):
            return _parse_json_log_object(obj, service=service, docker_ts=docker_ts)

    return _parse_plain_log_line(payload, service=service, docker_ts=docker_ts)


def _parse_json_log_object(
    obj: dict[str, Any],
    *,
    service: str,
    docker_ts: str | None,
) -> dict[str, Any]:
    nested_fields = obj.get("fields") if isinstance(obj.get("fields"), dict) else {}

    ts = (
        normalize_timestamp(obj.get("ts"))
        or normalize_timestamp(obj.get("timestamp"))
        or normalize_timestamp(obj.get("time_iso8601"))
        or normalize_timestamp(obj.get("time"))
        or docker_ts
    )

    level = normalize_level(obj.get("level") or nested_fields.get("level"))
    status_val = obj.get("status")
    if level is None and status_val is not None:
        try:
            code = int(status_val)
            if code >= 500:
                level = "error"
            elif code >= 400:
                level = "warn"
            else:
                level = "info"
        except (TypeError, ValueError):
            pass

    target = _extract_first_str(obj, "target", "logger", "component")
    request_id = _extract_first_str(obj, "request_id", "req_id") or _extract_first_str(
        nested_fields, "request_id", "req_id"
    )
    call_id = _extract_first_str(obj, "call_id", "room", "room_name") or _extract_first_str(
        nested_fields, "call_id", "room", "room_name"
    )

    message = _extract_first_str(obj, "message", "msg") or _extract_first_str(
        nested_fields, "message", "msg"
    )
    if message is None and any(
        key in obj for key in ("method", "uri", "request_method", "request_uri", "status")
    ):
        method = obj.get("method") or obj.get("request_method") or "-"
        uri = obj.get("uri") or obj.get("request_uri") or "-"
        status_str = obj.get("status", "-")
        req_time = obj.get("request_time")
        suffix = f" ({req_time}s)" if req_time is not None else ""
        message = f"{method} {uri} -> {status_str}{suffix}"
    if message is None:
        message = json.dumps(sanitize_value(obj), ensure_ascii=False, sort_keys=True)

    hoisted = {
        "ts",
        "timestamp",
        "time_iso8601",
        "time",
        "level",
        "target",
        "logger",
        "message",
        "msg",
        "request_id",
        "req_id",
        "call_id",
        "fields",
    }
    extra: dict[str, Any] = {}
    for k, v in obj.items():
        if k not in hoisted:
            extra[k] = v
    for k, v in nested_fields.items():
        if k not in hoisted and k not in extra:
            extra[k] = v

    return {
        "ts": ts,
        "service": service,
        "level": level,
        "target": sanitize_text(target) if target else None,
        "request_id": sanitize_text(request_id) if request_id else None,
        "call_id": sanitize_text(call_id) if call_id else None,
        "message": sanitize_text(message),
        "fields": sanitize_value(extra),
        "raw_format": "json",
    }


def _parse_plain_log_line(
    payload: str,
    *,
    service: str,
    docker_ts: str | None,
) -> dict[str, Any]:
    ts = docker_ts
    level: str | None = None
    message = payload
    extra: dict[str, Any] = {}

    nginx_err = NGINX_ERROR_RE.match(payload)
    if nginx_err:
        ts = normalize_timestamp(nginx_err.group("ts")) or ts
        level = normalize_level(nginx_err.group("level"))
        message = nginx_err.group("msg")
    else:
        nginx_acc = NGINX_ACCESS_RE.match(payload)
        if nginx_acc:
            ts = normalize_timestamp(nginx_acc.group("ts")) or ts
            status_code = int(nginx_acc.group("status"))
            level = "error" if status_code >= 500 else ("warn" if status_code >= 400 else "info")
            message = f'{nginx_acc.group("method")} {nginx_acc.group("uri")} -> {status_code}'
            extra = {"ip": nginx_acc.group("ip"), "status": status_code, "bytes": nginx_acc.group("bytes")}
        else:
            lvl_match = PLAIN_LEVEL_RE.search(payload)
            if lvl_match:
                level = normalize_level(lvl_match.group("level"))

    req_match = KV_REQUEST_ID_RE.search(payload)
    request_id = req_match.group("val") if req_match else None
    call_match = KV_CALL_ID_RE.search(payload)
    call_id = call_match.group("val") if call_match else None

    return {
        "ts": ts,
        "service": service,
        "level": level,
        "target": None,
        "request_id": sanitize_text(request_id) if request_id else None,
        "call_id": sanitize_text(call_id) if call_id else None,
        "message": sanitize_text(message),
        "fields": sanitize_value(extra),
        "raw_format": "text",
    }


def format_log_entry_compact(entry: dict[str, Any]) -> str:
    """Format a parsed log entry as a single compact line."""
    ts = entry.get("ts") or "-"
    lvl = (entry.get("level") or "?").upper()
    svc = entry.get("service") or "-"
    parts = [f"{ts} [{lvl}] {svc}"]
    if entry.get("target"):
        parts.append(str(entry["target"]))
    if entry.get("request_id"):
        parts.append(f"req={entry['request_id']}")
    if entry.get("call_id"):
        parts.append(f"call={entry['call_id']}")
    parts.append(str(entry.get("message") or ""))
    return " ".join(parts)


def filter_log_entries(
    entries: list[dict[str, Any]],
    *,
    level: str | None = None,
    grep: str | None = None,
    request_id: str | None = None,
    call_id: str | None = None,
) -> list[dict[str, Any]]:
    """Filter parsed log entries strictly in Python."""
    min_rank = LEVEL_ORDER[level] if level else None
    grep_low = grep.lower() if grep else None

    matched: list[dict[str, Any]] = []
    for entry in entries:
        if min_rank is not None:
            entry_level = entry.get("level")
            if entry_level not in LEVEL_ORDER or LEVEL_ORDER[entry_level] < min_rank:
                continue

        searchable: str | None = None

        def get_searchable() -> str:
            nonlocal searchable
            if searchable is None:
                searchable = json.dumps(entry, ensure_ascii=False, sort_keys=True)
            return searchable

        if request_id is not None and request_id != "":
            if entry.get("request_id") != request_id and request_id not in get_searchable():
                continue

        if call_id is not None and call_id != "":
            if entry.get("call_id") != call_id and call_id not in get_searchable():
                continue

        if grep_low is not None and grep_low != "":
            if grep_low not in get_searchable().lower():
                continue

        matched.append(entry)
    return matched


def _default_http_transport(
    method: str,
    url: str,
    headers: dict[str, str],
    body: bytes | None,
    timeout: float,
) -> tuple[int, dict[str, str], bytes]:
    req = urllib.request.Request(url=url, data=body, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            return resp.status, dict(resp.headers.items()), resp.read()
    except urllib.error.HTTPError as exc:
        err_body = exc.read() if exc.fp is not None else b""
        err_headers = dict(exc.headers.items()) if exc.headers is not None else {}
        return exc.code, err_headers, err_body
    except (urllib.error.URLError, TimeoutError, OSError) as exc:
        raise OpsHttpError(f"HTTP request to {url} failed: {exc}") from exc


def _default_ssh_runner(argv: list[str], timeout: float) -> tuple[int, str, str]:
    try:
        proc = subprocess.run(
            argv,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
        return proc.returncode, proc.stdout, proc.stderr
    except subprocess.TimeoutExpired as exc:
        raise OpsSshError(f"SSH command timed out after {timeout}s") from exc
    except OSError as exc:
        raise OpsSshError(f"Failed to execute ssh: {exc}") from exc


def _parse_compose_ps(output: str) -> list[dict[str, Any]]:
    text = output.strip()
    if not text:
        return []
    # Docker compose ps --format json outputs either a JSON array or NDJSON objects
    if text.startswith("["):
        try:
            arr = json.loads(text)
            if isinstance(arr, list):
                return [sanitize_value(item) for item in arr if isinstance(item, dict)]
        except json.JSONDecodeError:
            pass
    ndjson_items: list[dict[str, Any]] = []
    all_json = True
    for line in text.splitlines():
        s = line.strip()
        if not s:
            continue
        if s.startswith("{"):
            try:
                obj = json.loads(s)
                if isinstance(obj, dict):
                    ndjson_items.append(sanitize_value(obj))
                    continue
            except json.JSONDecodeError:
                pass
        all_json = False
        break
    if all_json and ndjson_items:
        return ndjson_items
    # Plain-text fallback
    return [{"raw": sanitize_text(line)} for line in text.splitlines() if line.strip()]


def _parse_df_output(output: str) -> list[dict[str, str]]:
    lines = [line.strip() for line in output.splitlines() if line.strip()]
    if not lines:
        return []
    rows: list[dict[str, str]] = []
    for line in lines[1:]:
        parts = line.split(None, 5)
        if len(parts) == 6:
            rows.append(
                {
                    "filesystem": parts[0],
                    "size": parts[1],
                    "used": parts[2],
                    "avail": parts[3],
                    "use_pct": parts[4],
                    "mount": parts[5],
                }
            )
        else:
            rows.append({"raw": sanitize_text(line)})
    return rows


def _parse_backup_listing(output: str, limit: int = 10) -> list[dict[str, str]]:
    entries: list[dict[str, str]] = []
    for raw_line in output.splitlines():
        line = raw_line.strip()
        if not line or line.startswith("total "):
            continue
        parts = line.split(None, 7)
        if len(parts) >= 8:
            entries.append(
                {
                    "permissions": parts[0],
                    "size": parts[4],
                    "modified": f"{parts[5]} {parts[6]}",
                    "name": sanitize_text(parts[7]),
                }
            )
        else:
            entries.append({"raw": sanitize_text(line)})
        if len(entries) >= limit:
            break
    return entries


class HomesrvOpsClient:
    """Strictly read-only client for Rudis admin API and homesrv SSH diagnostics."""

    def __init__(
        self,
        config: OpsConfig | None = None,
        *,
        http_transport: HttpTransport | None = None,
        ssh_runner: SshRunner | None = None,
    ) -> None:
        self.config = config or OpsConfig.load()
        self._http = http_transport or _default_http_transport
        self._ssh = ssh_runner or _default_ssh_runner
        self._access_token: str | None = None

    def _base_headers(self, *, auth: bool = False, json_body: bool = False) -> dict[str, str]:
        headers = {
            "User-Agent": USER_AGENT,
            "Accept": "application/json",
        }
        if json_body:
            headers["Content-Type"] = "application/json"
        if auth and self._access_token:
            headers["Authorization"] = f"Bearer {self._access_token}"
        return headers

    def _login(self) -> str:
        if not self.config.admin_password:
            raise OpsConfigError(
                "RUDIS_OPS_ADMIN_PASSWORD is not set; configure it via environment or "
                f"{DEFAULT_ENV_FILE}"
            )
        url = f"{self.config.base_url}/api/v1/auth/login"
        payload = json.dumps(
            {
                "username": self.config.admin_username,
                "password": self.config.admin_password,
                "device_label": "rudis-ops",
            }
        ).encode("utf-8")
        status, _, raw_body = self._http(
            "POST",
            url,
            self._base_headers(auth=False, json_body=True),
            payload,
            self.config.http_timeout,
        )
        body_text = raw_body.decode("utf-8", errors="replace")
        if status < 200 or status >= 300:
            raise OpsHttpError(
                f"Admin login failed with HTTP {status}: {sanitize_text(body_text)[:300]}",
                status_code=status,
                body=sanitize_text(body_text),
            )
        try:
            data = json.loads(body_text)
        except json.JSONDecodeError as exc:
            raise OpsHttpError("Admin login returned invalid JSON", status_code=status) from exc

        token: str | None = None
        if isinstance(data, dict):
            tokens_obj = data.get("tokens")
            if isinstance(tokens_obj, dict) and isinstance(tokens_obj.get("access_token"), str):
                token = tokens_obj["access_token"]
            elif isinstance(data.get("access_token"), str):
                token = data["access_token"]
        if not token:
            raise OpsHttpError("Admin login response missing access_token", status_code=status)
        self._access_token = token
        return token

    def _get_public(self, path: str) -> dict[str, Any]:
        url = f"{self.config.base_url}{path}"
        try:
            status, _, raw_body = self._http(
                "GET",
                url,
                self._base_headers(auth=False),
                None,
                self.config.http_timeout,
            )
        except OpsHttpError as exc:
            return {"ok": False, "status": exc.status_code, "error": sanitize_text(str(exc))}

        body_text = sanitize_text(raw_body.decode("utf-8", errors="replace")).strip()
        parsed_body: Any = body_text
        if body_text.startswith("{") or body_text.startswith("["):
            try:
                parsed_body = sanitize_value(json.loads(body_text))
            except json.JSONDecodeError:
                pass
        return {
            "ok": 200 <= status < 300,
            "status": status,
            "body": parsed_body,
        }

    def _get_admin_json(self, path: str, query: dict[str, Any] | None = None) -> Any:
        if self._access_token is None:
            self._login()

        url = f"{self.config.base_url}{path}"
        if query:
            encoded = urllib.parse.urlencode(
                [(k, str(v)) for k, v in query.items() if v is not None]
            )
            if encoded:
                url = f"{url}?{encoded}"

        status, _, raw_body = self._http(
            "GET",
            url,
            self._base_headers(auth=True),
            None,
            self.config.http_timeout,
        )
        if status == 401:
            self._access_token = None
            self._login()
            status, _, raw_body = self._http(
                "GET",
                url,
                self._base_headers(auth=True),
                None,
                self.config.http_timeout,
            )

        body_text = raw_body.decode("utf-8", errors="replace")
        if status < 200 or status >= 300:
            safe_body = sanitize_text(body_text)
            raise OpsHttpError(
                f"GET {path} failed with HTTP {status}: {safe_body[:300]}",
                status_code=status,
                body=safe_body,
            )
        try:
            data = json.loads(body_text)
        except json.JSONDecodeError as exc:
            raise OpsHttpError(
                f"GET {path} returned invalid JSON",
                status_code=status,
                body=sanitize_text(body_text),
            ) from exc
        return sanitize_value(data)

    def _ssh_base_argv(self) -> list[str]:
        return [
            "ssh",
            "-n",
            "-o",
            "BatchMode=yes",
            "-o",
            "ConnectTimeout=10",
            "--",
            self.config.ssh_host,
        ]

    def _compose_file(self) -> str:
        return f"{self.config.compose_dir}/docker-compose.yml"

    def _incus_exec(self, inner_args: list[str]) -> list[str]:
        return ["incus", "exec", self.config.incus_container, "--", *inner_args]

    def _run_ssh(self, remote_args: list[str]) -> tuple[int, str, str]:
        argv = [*self._ssh_base_argv(), shlex.join(remote_args)]
        return self._ssh(argv, self.config.ssh_timeout)

    def health(self) -> dict[str, Any]:
        """Collect HTTP healthz/readyz plus read-only container, disk, and backup status."""
        checked_at = (
            datetime.datetime.now(datetime.timezone.utc)
            .isoformat(timespec="seconds")
            .replace("+00:00", "Z")
        )
        warnings: list[str] = []

        healthz = self._get_public("/healthz")
        readyz = self._get_public("/readyz")
        if not healthz.get("ok"):
            warnings.append(f"/healthz unhealthy: {healthz.get('status') or healthz.get('error')}")
        if not readyz.get("ok"):
            warnings.append(f"/readyz unhealthy: {readyz.get('status') or readyz.get('error')}")

        containers: list[dict[str, Any]] = []
        try:
            rc, out, err = self._run_ssh(
                self._incus_exec(
                    [
                        "docker",
                        "compose",
                        "-f",
                        self._compose_file(),
                        "ps",
                        "--format",
                        "json",
                    ]
                )
            )
            if rc == 0:
                containers = _parse_compose_ps(out)
            else:
                rc2, out2, err2 = self._run_ssh(
                    self._incus_exec(
                        [
                            "docker",
                            "compose",
                            "-f",
                            self._compose_file(),
                            "ps",
                        ]
                    )
                )
                if rc2 == 0:
                    containers = _parse_compose_ps(out2)
                else:
                    warnings.append(
                        f"docker compose ps failed (rc={rc2}): {sanitize_text((err2 or err).strip())[:200]}"
                    )
        except OpsSshError as exc:
            warnings.append(f"docker compose ps ssh error: {sanitize_text(str(exc))}")

        disk: list[dict[str, str]] = []
        try:
            rc, out, err = self._run_ssh(self._incus_exec(["df", "-h", "/", "/var/backups/rudis"]))
            if out.strip():
                disk = _parse_df_output(out)
            if rc != 0:
                warnings.append(
                    f"df exited rc={rc}: {sanitize_text(err.strip())[:200]}"
                )
        except OpsSshError as exc:
            warnings.append(f"df ssh error: {sanitize_text(str(exc))}")

        backups: list[dict[str, str]] = []
        try:
            rc, out, err = self._run_ssh(
                self._incus_exec(
                    ["ls", "-lt", "--time-style=long-iso", "/var/backups/rudis/postgres"]
                )
            )
            if rc == 0:
                backups = _parse_backup_listing(out, limit=10)
            else:
                warnings.append(
                    f"postgres backups listing failed (rc={rc}): {sanitize_text(err.strip())[:200]}"
                )
        except OpsSshError as exc:
            warnings.append(f"postgres backups ssh error: {sanitize_text(str(exc))}")

        return {
            "ok": bool(healthz.get("ok") and readyz.get("ok") and not warnings),
            "checked_at": checked_at,
            "base_url": self.config.base_url,
            "http": {
                "healthz": healthz,
                "readyz": readyz,
            },
            "containers": containers,
            "disk": disk,
            "postgres_backups": backups,
            "warnings": warnings,
        }

    def logs(
        self,
        *,
        service: str = "rudis-server",
        since: str = "1h",
        tail: int | None = 200,
        level: str | None = None,
        grep: str | None = None,
        request_id: str | None = None,
        call_id: str | None = None,
    ) -> dict[str, Any]:
        """Fetch, parse, sanitize, and filter container logs via read-only SSH."""
        valid_service = validate_service(service)
        valid_since = validate_since(since)
        valid_tail = validate_tail(tail, default=200)
        valid_level = validate_level(level)

        if grep is not None and not isinstance(grep, str):
            raise OpsValidationError("grep must be a string")
        if request_id is not None and not isinstance(request_id, str):
            raise OpsValidationError("request_id must be a string")
        if call_id is not None and not isinstance(call_id, str):
            raise OpsValidationError("call_id must be a string")

        remote_args = self._incus_exec(
            [
                "docker",
                "compose",
                "-f",
                self._compose_file(),
                "logs",
                "--no-color",
                "--timestamps",
                "--since",
                valid_since,
                "--tail",
                str(valid_tail),
            ]
        )
        if valid_service != "all":
            remote_args.append(valid_service)

        rc, stdout, stderr = self._run_ssh(remote_args)
        if rc != 0:
            raise OpsSshError(
                f"Failed to fetch logs for {valid_service} (rc={rc}): {sanitize_text(stderr.strip())[:300]}",
                returncode=rc,
                stderr=sanitize_text(stderr),
            )

        raw_lines = [line for line in stdout.splitlines() if line.strip()]
        parsed: list[dict[str, Any]] = []
        for raw_line in raw_lines:
            entry = parse_log_line(raw_line, default_service=valid_service)
            if entry is not None:
                parsed.append(entry)

        filtered = filter_log_entries(
            parsed,
            level=valid_level,
            grep=grep,
            request_id=request_id,
            call_id=call_id,
        )

        return {
            "service": valid_service,
            "since": valid_since,
            "tail": valid_tail,
            "filters": {
                "level": valid_level,
                "grep": grep,
                "request_id": request_id,
                "call_id": call_id,
            },
            "total_lines": len(raw_lines),
            "matched": len(filtered),
            "entries": filtered,
            "compact": [format_log_entry_compact(e) for e in filtered],
        }

    def telemetry_summary(self, *, hours: int | None = 24) -> dict[str, Any]:
        valid_hours = validate_hours(hours, default=24)
        return self._get_admin_json("/api/v1/admin/telemetry", {"hours": valid_hours})

    def telemetry_events(
        self,
        *,
        hours: int | None = 24,
        kind: str | None = None,
        username: str | None = None,
        user_id: str | None = None,
        call_id: str | None = None,
        platform: str | None = None,
        client_version: str | None = None,
        error_only: bool | None = None,
        limit: int | None = None,
        cursor: str | None = None,
    ) -> dict[str, Any]:
        valid_hours = validate_hours(hours, default=24) if hours is not None else None
        valid_limit = validate_limit(limit)
        if error_only is not None and not isinstance(error_only, bool):
            raise OpsValidationError("error_only must be a boolean")

        query: dict[str, Any] = {
            "hours": valid_hours,
            "kind": kind,
            "username": username,
            "user_id": user_id,
            "call_id": call_id,
            "platform": platform,
            "client_version": client_version,
            "error_only": ("true" if error_only else "false") if error_only is not None else None,
            "limit": valid_limit,
            "cursor": cursor,
        }
        return self._get_admin_json("/api/v1/admin/telemetry/events", query)

    def diagnostics_list(
        self,
        *,
        hours: int | None = 24,
        kind: str | None = None,
        username: str | None = None,
        user_id: str | None = None,
        call_id: str | None = None,
        limit: int | None = None,
        cursor: str | None = None,
    ) -> dict[str, Any]:
        valid_hours = validate_hours(hours, default=24) if hours is not None else None
        valid_limit = validate_limit(limit)
        query: dict[str, Any] = {
            "hours": valid_hours,
            "kind": kind,
            "username": username,
            "user_id": user_id,
            "call_id": call_id,
            "limit": valid_limit,
            "cursor": cursor,
        }
        return self._get_admin_json("/api/v1/admin/diagnostics", query)

    def diagnostics_get(self, report_id: str) -> dict[str, Any]:
        valid_id = validate_report_id(report_id)
        return self._get_admin_json(f"/api/v1/admin/diagnostics/{valid_id}")

    def call_trace(
        self,
        *,
        call_id: str | None = None,
        username: str | None = None,
        hours: int | None = 24,
        since: str | None = None,
        limit: int | None = 200,
        tail: int | None = 500,
    ) -> dict[str, Any]:
        """Correlate telemetry events, diagnostics, rudis-server and livekit logs into one UTC timeline."""
        if not call_id and not username:
            raise OpsValidationError("call_trace requires at least one of call_id or username")
        valid_hours = validate_hours(hours, default=24)
        effective_since = validate_since(since if since is not None else f"{valid_hours}h")
        valid_limit = validate_limit(limit)
        valid_tail = validate_tail(tail, default=500)

        warnings: list[str] = []
        timeline: list[dict[str, Any]] = []
        counts = {"telemetry": 0, "diagnostics": 0, "rudis-server": 0, "livekit": 0}

        # 1. Telemetry events
        try:
            tele = self.telemetry_events(
                hours=valid_hours,
                call_id=call_id,
                username=username,
                limit=valid_limit,
            )
            events = tele.get("events", []) if isinstance(tele, dict) else []
            for ev in events:
                if not isinstance(ev, dict):
                    continue
                ts = normalize_timestamp(
                    ev.get("occurred_at") or ev.get("created_at") or ev.get("ts")
                )
                kind = ev.get("kind", "event")
                user = ev.get("username") or ev.get("user_id") or "-"
                err_part = f" err={ev['error_code']}" if ev.get("error_code") else ""
                rtt_part = f" rtt={ev['rtt_ms']}ms" if ev.get("rtt_ms") is not None else ""
                timeline.append(
                    {
                        "ts": ts,
                        "source": "telemetry",
                        "summary": f"{kind} user={user}{rtt_part}{err_part}",
                        "details": ev,
                    }
                )
                counts["telemetry"] += 1
        except OpsError as exc:
            warnings.append(f"telemetry_events unavailable: {sanitize_text(str(exc))}")

        # 2. Diagnostics reports
        try:
            diags = self.diagnostics_list(
                hours=valid_hours,
                call_id=call_id,
                username=username,
                limit=valid_limit,
            )
            reports = diags.get("reports", []) if isinstance(diags, dict) else []
            for rep in reports:
                if not isinstance(rep, dict):
                    continue
                ts = normalize_timestamp(
                    rep.get("created_at")
                    or rep.get("occurred_at")
                    or rep.get("submitted_at")
                    or rep.get("ts")
                )
                kind = rep.get("kind", "diagnostic")
                rep_id = rep.get("id", "-")
                user = rep.get("username") or rep.get("user_id") or "-"
                note = rep.get("summary") or rep.get("title") or rep.get("error_message") or ""
                note_part = f" {note}" if note else ""
                timeline.append(
                    {
                        "ts": ts,
                        "source": "diagnostics",
                        "summary": f"{kind} id={rep_id} user={user}{note_part}".strip(),
                        "details": rep,
                    }
                )
                counts["diagnostics"] += 1
        except OpsError as exc:
            warnings.append(f"diagnostics_list unavailable: {sanitize_text(str(exc))}")

        # 3 & 4. rudis-server and livekit logs
        log_grep = username if not call_id else None
        for svc in ("rudis-server", "livekit"):
            try:
                log_res = self.logs(
                    service=svc,
                    since=effective_since,
                    tail=valid_tail,
                    call_id=call_id,
                    grep=log_grep,
                )
                for entry in log_res.get("entries", []):
                    timeline.append(
                        {
                            "ts": entry.get("ts"),
                            "source": svc,
                            "summary": format_log_entry_compact(entry),
                            "details": entry,
                        }
                    )
                    counts[svc] += 1
            except OpsError as exc:
                warnings.append(f"{svc} logs unavailable: {sanitize_text(str(exc))}")

        def sort_key(item: dict[str, Any]) -> tuple[int, float]:
            dt = _parse_utc_dt(item.get("ts"))
            if dt is None:
                return (1, 0.0)
            return (0, dt.timestamp())

        timeline.sort(key=sort_key)

        return {
            "call_id": call_id,
            "username": username,
            "hours": valid_hours,
            "since": effective_since,
            "counts": {**counts, "total": len(timeline)},
            "timeline": timeline,
            "warnings": warnings,
        }


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="homesrv_ops.py",
        description="Read-only operations CLI for Rudis on homesrv.",
    )
    parser.add_argument(
        "--env-file",
        default=None,
        help=f"Optional path to env file (default: {DEFAULT_ENV_FILE})",
    )
    parser.add_argument(
        "--compact-json",
        action="store_true",
        help="Emit single-line JSON instead of indented JSON.",
    )

    sub = parser.add_subparsers(dest="command", required=True)

    sub.add_parser("health", help="Check /healthz, /readyz, containers, disk, and postgres backups.")

    p_logs = sub.add_parser("logs", help="Fetch and filter service logs via read-only SSH.")
    p_logs.add_argument("--service", default="rudis-server", choices=sorted(ALLOWED_SERVICES))
    p_logs.add_argument("--since", default="1h")
    p_logs.add_argument("--tail", type=int, default=200)
    p_logs.add_argument("--level", default=None, choices=sorted(ALLOWED_LEVELS))
    p_logs.add_argument("--grep", default=None)
    p_logs.add_argument("--request-id", default=None)
    p_logs.add_argument("--call-id", default=None)

    p_tsum = sub.add_parser("telemetry-summary", help="Fetch admin telemetry summary.")
    p_tsum.add_argument("--hours", type=int, default=24)

    p_tev = sub.add_parser("telemetry-events", help="Fetch admin telemetry events.")
    p_tev.add_argument("--hours", type=int, default=24)
    p_tev.add_argument("--kind", default=None)
    p_tev.add_argument("--username", default=None)
    p_tev.add_argument("--user-id", default=None)
    p_tev.add_argument("--call-id", default=None)
    p_tev.add_argument("--platform", default=None)
    p_tev.add_argument("--client-version", default=None)
    p_tev.add_argument("--error-only", action="store_true", default=None)
    p_tev.add_argument("--limit", type=int, default=None)
    p_tev.add_argument("--cursor", default=None)

    p_dlist = sub.add_parser("diagnostics-list", help="List admin diagnostic reports.")
    p_dlist.add_argument("--hours", type=int, default=24)
    p_dlist.add_argument("--kind", default=None)
    p_dlist.add_argument("--username", default=None)
    p_dlist.add_argument("--user-id", default=None)
    p_dlist.add_argument("--call-id", default=None)
    p_dlist.add_argument("--limit", type=int, default=None)
    p_dlist.add_argument("--cursor", default=None)

    p_dget = sub.add_parser("diagnostics-get", help="Fetch full diagnostic report by id.")
    p_dget.add_argument("report_id")

    p_trace = sub.add_parser(
        "call-trace",
        help="Correlate telemetry, diagnostics, rudis-server and livekit logs into a UTC timeline.",
    )
    p_trace.add_argument("--call-id", default=None)
    p_trace.add_argument("--username", default=None)
    p_trace.add_argument("--hours", type=int, default=24)
    p_trace.add_argument("--since", default=None)
    p_trace.add_argument("--limit", type=int, default=200)
    p_trace.add_argument("--tail", type=int, default=500)

    return parser


def dispatch_cli(args: argparse.Namespace, client: HomesrvOpsClient) -> Any:
    cmd = args.command
    if cmd == "health":
        return client.health()
    if cmd == "logs":
        return client.logs(
            service=args.service,
            since=args.since,
            tail=args.tail,
            level=args.level,
            grep=args.grep,
            request_id=args.request_id,
            call_id=args.call_id,
        )
    if cmd == "telemetry-summary":
        return client.telemetry_summary(hours=args.hours)
    if cmd == "telemetry-events":
        return client.telemetry_events(
            hours=args.hours,
            kind=args.kind,
            username=args.username,
            user_id=args.user_id,
            call_id=args.call_id,
            platform=args.platform,
            client_version=args.client_version,
            error_only=args.error_only,
            limit=args.limit,
            cursor=args.cursor,
        )
    if cmd == "diagnostics-list":
        return client.diagnostics_list(
            hours=args.hours,
            kind=args.kind,
            username=args.username,
            user_id=args.user_id,
            call_id=args.call_id,
            limit=args.limit,
            cursor=args.cursor,
        )
    if cmd == "diagnostics-get":
        return client.diagnostics_get(args.report_id)
    if cmd == "call-trace":
        return client.call_trace(
            call_id=args.call_id,
            username=args.username,
            hours=args.hours,
            since=args.since,
            limit=args.limit,
            tail=args.tail,
        )
    raise OpsValidationError(f"Unknown command: {cmd}")


def main(
    argv: list[str] | None = None,
    *,
    client: HomesrvOpsClient | None = None,
) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)
    try:
        active_client = client or HomesrvOpsClient(OpsConfig.load(env_file=args.env_file))
        result = dispatch_cli(args, active_client)
    except OpsError as exc:
        print(f"error: {sanitize_text(str(exc))}", file=sys.stderr)
        return 1

    indent = None if args.compact_json else 2
    print(json.dumps(result, ensure_ascii=False, indent=indent))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
