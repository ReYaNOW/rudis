#!/usr/bin/env python3
"""Read-only stdio MCP server exposing Rudis homesrv ops tools."""

from __future__ import annotations

import json
import pathlib
import sys
import traceback
from typing import Any, TextIO

SCRIPT_DIR = str(pathlib.Path(__file__).resolve().parent)
if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

from homesrv_ops import (  # noqa: E402
    ALLOWED_LEVELS,
    ALLOWED_SERVICES,
    HomesrvOpsClient,
    OpsConfig,
    OpsError,
    OpsValidationError,
    sanitize_text,
)

SERVER_NAME = "rudis-ops"
SERVER_VERSION = "1.0.0"
DEFAULT_PROTOCOL_VERSION = "2024-11-05"
SUPPORTED_PROTOCOL_VERSIONS = (
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
)

READ_ONLY_ANNOTATIONS: dict[str, Any] = {
    "readOnlyHint": True,
    "destructiveHint": False,
}

TOOL_DEFINITIONS: list[dict[str, Any]] = [
    {
        "name": "rudis_health",
        "description": (
            "Read-only health check for Rudis on homesrv: /healthz, /readyz, "
            "docker compose containers, disk usage, and recent Postgres backups."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {},
            "additionalProperties": False,
        },
        "annotations": dict(READ_ONLY_ANNOTATIONS),
    },
    {
        "name": "rudis_logs",
        "description": (
            "Fetch, parse, sanitize, and filter container logs (rudis-server, livekit, "
            "openresty, postgres, or all) via read-only SSH."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "service": {
                    "type": "string",
                    "enum": sorted(ALLOWED_SERVICES),
                    "default": "rudis-server",
                    "description": "Target compose service or 'all'.",
                },
                "since": {
                    "type": "string",
                    "default": "1h",
                    "description": "Relative duration (<N><s|m|h|d>) or ISO8601 UTC timestamp.",
                },
                "tail": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 2000,
                    "default": 200,
                    "description": "Maximum number of raw log lines to fetch (clamped to 1..=2000).",
                },
                "level": {
                    "type": "string",
                    "enum": sorted(ALLOWED_LEVELS),
                    "description": "Optional minimum severity filter (debug, info, warn, error).",
                },
                "grep": {
                    "type": "string",
                    "description": "Optional case-insensitive substring filter applied in Python.",
                },
                "request_id": {
                    "type": "string",
                    "description": "Optional request_id filter applied in Python.",
                },
                "call_id": {
                    "type": "string",
                    "description": "Optional call_id / LiveKit room filter applied in Python.",
                },
            },
            "additionalProperties": False,
        },
        "annotations": dict(READ_ONLY_ANNOTATIONS),
    },
    {
        "name": "rudis_telemetry_summary",
        "description": "Fetch aggregated Rudis admin telemetry summary for the past N hours.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "hours": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 720,
                    "default": 24,
                    "description": "Lookback window in hours (1..=720).",
                },
            },
            "additionalProperties": False,
        },
        "annotations": dict(READ_ONLY_ANNOTATIONS),
    },
    {
        "name": "rudis_telemetry_events",
        "description": "Query paginated Rudis admin telemetry events with optional filters.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "hours": {"type": "integer", "minimum": 1, "maximum": 720, "default": 24},
                "kind": {"type": "string"},
                "username": {"type": "string"},
                "user_id": {"type": "string"},
                "call_id": {"type": "string"},
                "platform": {"type": "string"},
                "client_version": {"type": "string"},
                "error_only": {"type": "boolean"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000},
                "cursor": {"type": ["integer", "string"]},
            },
            "additionalProperties": False,
        },
        "annotations": dict(READ_ONLY_ANNOTATIONS),
    },
    {
        "name": "rudis_diagnostics_list",
        "description": "List Rudis admin diagnostic and crash reports with optional filters.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "hours": {"type": "integer", "minimum": 1, "maximum": 720, "default": 24},
                "kind": {"type": "string"},
                "username": {"type": "string"},
                "user_id": {"type": "string"},
                "call_id": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000},
                "cursor": {"type": ["integer", "string"]},
            },
            "additionalProperties": False,
        },
        "annotations": dict(READ_ONLY_ANNOTATIONS),
    },
    {
        "name": "rudis_diagnostics_get",
        "description": "Fetch full Rudis diagnostic report details (including sanitized log_excerpt) by ID.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "report_id": {
                    "type": ["integer", "string"],
                    "description": "Diagnostic report identifier.",
                },
            },
            "required": ["report_id"],
            "additionalProperties": False,
        },
        "annotations": dict(READ_ONLY_ANNOTATIONS),
    },
    {
        "name": "rudis_call_trace",
        "description": (
            "Correlate telemetry events, diagnostic reports, rudis-server logs, and livekit logs "
            "for a call_id or username into a single UTC timeline."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "call_id": {"type": "string"},
                "username": {"type": "string"},
                "hours": {"type": "integer", "minimum": 1, "maximum": 720, "default": 24},
                "since": {
                    "type": "string",
                    "description": "Optional log lookback (<N><s|m|h|d> or ISO8601); defaults to '<hours>h'.",
                },
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "default": 200},
                "tail": {"type": "integer", "minimum": 1, "maximum": 2000, "default": 500},
            },
            "additionalProperties": False,
        },
        "annotations": dict(READ_ONLY_ANNOTATIONS),
    },
]

TOOL_NAMES = frozenset(tool["name"] for tool in TOOL_DEFINITIONS)


def _check_allowed_keys(args: dict[str, Any], allowed: set[str], tool_name: str) -> None:
    extra = sorted(set(args.keys()) - allowed)
    if extra:
        raise OpsValidationError(
            f"Unknown argument(s) for {tool_name}: {', '.join(extra)}"
        )


def _opt_str(args: dict[str, Any], key: str) -> str | None:
    val = args.get(key)
    if val is None:
        return None
    if not isinstance(val, str):
        raise OpsValidationError(f"Argument {key!r} must be a string")
    return val


def _opt_id_str(args: dict[str, Any], key: str) -> str | None:
    if key not in args or args[key] is None:
        return None
    val = args[key]
    if isinstance(val, bool):
        raise OpsValidationError(f"Argument {key!r} must be an integer or non-empty string")
    if isinstance(val, int):
        if val < 0:
            raise OpsValidationError(f"Argument {key!r} must be a non-negative integer")
        return str(val)
    if isinstance(val, str):
        stripped = val.strip()
        if not stripped:
            raise OpsValidationError(f"Argument {key!r} must be a non-empty string")
        return stripped
    raise OpsValidationError(f"Argument {key!r} must be an integer or non-empty string")


def _opt_int(args: dict[str, Any], key: str, default: int | None = None) -> int | None:
    if key not in args or args[key] is None:
        return default
    val = args[key]
    if isinstance(val, bool) or not isinstance(val, int):
        raise OpsValidationError(f"Argument {key!r} must be an integer")
    return val


def _opt_bool(args: dict[str, Any], key: str) -> bool | None:
    val = args.get(key)
    if val is None:
        return None
    if not isinstance(val, bool):
        raise OpsValidationError(f"Argument {key!r} must be a boolean")
    return val


def _jsonrpc_result(req_id: Any, result: Any) -> dict[str, Any]:
    return {"jsonrpc": "2.0", "id": req_id, "result": result}


def _jsonrpc_error(req_id: Any, code: int, message: str, data: Any = None) -> dict[str, Any]:
    err: dict[str, Any] = {"code": code, "message": message}
    if data is not None:
        err["data"] = data
    return {"jsonrpc": "2.0", "id": req_id, "error": err}


class RudisOpsMcpServer:
    """Newline-delimited JSON-RPC 2.0 MCP server for Rudis read-only operations."""

    def __init__(self, client: HomesrvOpsClient | None = None) -> None:
        self._client = client

    def _get_client(self) -> HomesrvOpsClient:
        if self._client is None:
            self._client = HomesrvOpsClient(OpsConfig.load())
        return self._client

    def _dispatch_tool(self, name: str, arguments: dict[str, Any]) -> Any:
        client = self._get_client()

        if name == "rudis_health":
            _check_allowed_keys(arguments, set(), name)
            return client.health()

        if name == "rudis_logs":
            _check_allowed_keys(
                arguments,
                {"service", "since", "tail", "level", "grep", "request_id", "call_id"},
                name,
            )
            service = _opt_str(arguments, "service") or "rudis-server"
            since = _opt_str(arguments, "since") or "1h"
            tail = _opt_int(arguments, "tail", 200)
            return client.logs(
                service=service,
                since=since,
                tail=tail,
                level=_opt_str(arguments, "level"),
                grep=_opt_str(arguments, "grep"),
                request_id=_opt_str(arguments, "request_id"),
                call_id=_opt_str(arguments, "call_id"),
            )

        if name == "rudis_telemetry_summary":
            _check_allowed_keys(arguments, {"hours"}, name)
            return client.telemetry_summary(hours=_opt_int(arguments, "hours", 24))

        if name == "rudis_telemetry_events":
            _check_allowed_keys(
                arguments,
                {
                    "hours",
                    "kind",
                    "username",
                    "user_id",
                    "call_id",
                    "platform",
                    "client_version",
                    "error_only",
                    "limit",
                    "cursor",
                },
                name,
            )
            return client.telemetry_events(
                hours=_opt_int(arguments, "hours", 24),
                kind=_opt_str(arguments, "kind"),
                username=_opt_str(arguments, "username"),
                user_id=_opt_str(arguments, "user_id"),
                call_id=_opt_str(arguments, "call_id"),
                platform=_opt_str(arguments, "platform"),
                client_version=_opt_str(arguments, "client_version"),
                error_only=_opt_bool(arguments, "error_only"),
                limit=_opt_int(arguments, "limit"),
                cursor=_opt_id_str(arguments, "cursor"),
            )

        if name == "rudis_diagnostics_list":
            _check_allowed_keys(
                arguments,
                {"hours", "kind", "username", "user_id", "call_id", "limit", "cursor"},
                name,
            )
            return client.diagnostics_list(
                hours=_opt_int(arguments, "hours", 24),
                kind=_opt_str(arguments, "kind"),
                username=_opt_str(arguments, "username"),
                user_id=_opt_str(arguments, "user_id"),
                call_id=_opt_str(arguments, "call_id"),
                limit=_opt_int(arguments, "limit"),
                cursor=_opt_id_str(arguments, "cursor"),
            )

        if name == "rudis_diagnostics_get":
            _check_allowed_keys(arguments, {"report_id"}, name)
            report_id = _opt_id_str(arguments, "report_id")
            if not report_id:
                raise OpsValidationError("Argument 'report_id' is required")
            return client.diagnostics_get(report_id)

        if name == "rudis_call_trace":
            _check_allowed_keys(
                arguments,
                {"call_id", "username", "hours", "since", "limit", "tail"},
                name,
            )
            return client.call_trace(
                call_id=_opt_str(arguments, "call_id"),
                username=_opt_str(arguments, "username"),
                hours=_opt_int(arguments, "hours", 24),
                since=_opt_str(arguments, "since"),
                limit=_opt_int(arguments, "limit", 200),
                tail=_opt_int(arguments, "tail", 500),
            )

        raise OpsValidationError(f"Unknown tool: {name}")

    def handle_message(self, message: Any) -> dict[str, Any] | None:
        if not isinstance(message, dict):
            return _jsonrpc_error(None, -32600, "Invalid Request: expected JSON object")

        req_id = message.get("id")
        is_notification = "id" not in message

        if message.get("jsonrpc") != "2.0" or not isinstance(message.get("method"), str):
            if is_notification:
                return None
            return _jsonrpc_error(req_id, -32600, "Invalid Request")

        method: str = message["method"]
        params = message.get("params")

        if method == "notifications/initialized":
            return None

        if is_notification:
            # Ignore other JSON-RPC notifications without sending a response
            return None

        if method == "initialize":
            client_version = None
            if isinstance(params, dict) and isinstance(params.get("protocolVersion"), str):
                client_version = params["protocolVersion"]
            protocol_version = (
                client_version
                if client_version in SUPPORTED_PROTOCOL_VERSIONS
                else DEFAULT_PROTOCOL_VERSION
            )
            return _jsonrpc_result(
                req_id,
                {
                    "protocolVersion": protocol_version,
                    "capabilities": {
                        "tools": {"listChanged": False},
                    },
                    "serverInfo": {
                        "name": SERVER_NAME,
                        "version": SERVER_VERSION,
                    },
                },
            )

        if method == "ping":
            return _jsonrpc_result(req_id, {})

        if method == "tools/list":
            return _jsonrpc_result(req_id, {"tools": TOOL_DEFINITIONS})

        if method == "tools/call":
            if not isinstance(params, dict):
                return _jsonrpc_error(req_id, -32602, "Invalid params: expected object")
            tool_name = params.get("name")
            if not isinstance(tool_name, str) or not tool_name:
                return _jsonrpc_error(req_id, -32602, "Invalid params: 'name' must be a non-empty string")
            if tool_name not in TOOL_NAMES:
                return _jsonrpc_error(req_id, -32602, f"Unknown tool: {tool_name}")

            raw_args = params.get("arguments", {})
            if raw_args is None:
                raw_args = {}
            if not isinstance(raw_args, dict):
                return _jsonrpc_error(req_id, -32602, "Invalid params: 'arguments' must be an object")

            try:
                payload = self._dispatch_tool(tool_name, raw_args)
                return _jsonrpc_result(
                    req_id,
                    {
                        "content": [
                            {
                                "type": "text",
                                "text": json.dumps(payload, ensure_ascii=False, indent=2),
                            }
                        ],
                        "isError": False,
                    },
                )
            except OpsError as exc:
                err_text = sanitize_text(str(exc))
                return _jsonrpc_result(
                    req_id,
                    {
                        "content": [
                            {
                                "type": "text",
                                "text": json.dumps({"error": err_text}, ensure_ascii=False),
                            }
                        ],
                        "isError": True,
                    },
                )
            except Exception as exc:  # noqa: BLE001
                print(
                    f"[rudis-ops-mcp] unexpected error in {tool_name}: {exc}\n"
                    f"{traceback.format_exc()}",
                    file=sys.stderr,
                    flush=True,
                )
                return _jsonrpc_result(
                    req_id,
                    {
                        "content": [
                            {
                                "type": "text",
                                "text": json.dumps(
                                    {"error": f"Internal error: {sanitize_text(str(exc))}"},
                                    ensure_ascii=False,
                                ),
                            }
                        ],
                        "isError": True,
                    },
                )

        return _jsonrpc_error(req_id, -32601, f"Method not found: {method}")

    def handle_line(self, raw_line: str) -> dict[str, Any] | None:
        line = raw_line.strip()
        if not line:
            return None
        try:
            parsed = json.loads(line)
        except json.JSONDecodeError as exc:
            return _jsonrpc_error(None, -32700, f"Parse error: {exc.msg}")
        return self.handle_message(parsed)

    def serve_stdio(
        self,
        stdin: TextIO | None = None,
        stdout: TextIO | None = None,
    ) -> int:
        in_stream = stdin if stdin is not None else sys.stdin
        out_stream = stdout if stdout is not None else sys.stdout
        for raw_line in in_stream:
            response = self.handle_line(raw_line)
            if response is not None:
                out_stream.write(json.dumps(response, ensure_ascii=False) + "\n")
                out_stream.flush()
        return 0


def main() -> int:
    server = RudisOpsMcpServer()
    return server.serve_stdio()


if __name__ == "__main__":
    raise SystemExit(main())
