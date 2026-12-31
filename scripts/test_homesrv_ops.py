#!/usr/bin/env python3
"""Unit tests for homesrv_ops.py and rudis_ops_mcp.py (no network, no real SSH)."""

from __future__ import annotations

import io
import json
import pathlib
import shlex
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
import urllib.parse
from typing import Any

SCRIPT_DIR = str(pathlib.Path(__file__).resolve().parent)
if SCRIPT_DIR not in sys.path:
    sys.path.insert(0, SCRIPT_DIR)

import homesrv_ops  # noqa: E402
import rudis_ops_mcp  # noqa: E402


def _json_bytes(obj: Any) -> bytes:
    return json.dumps(obj).encode("utf-8")


class MockHttpTransport:
    """In-memory programmable HTTP transport recording every call."""

    def __init__(self, handler: Any) -> None:
        self.handler = handler
        self.calls: list[dict[str, Any]] = []

    def __call__(
        self,
        method: str,
        url: str,
        headers: dict[str, str],
        body: bytes | None,
        timeout: float,
    ) -> tuple[int, dict[str, str], bytes]:
        self.calls.append(
            {
                "method": method,
                "url": url,
                "headers": dict(headers),
                "body": body,
                "timeout": timeout,
            }
        )
        return self.handler(method, url, headers, body, timeout)


class MockSshRunner:
    """In-memory programmable SSH runner recording every argv invocation."""

    def __init__(self, handler: Any) -> None:
        self.handler = handler
        self.calls: list[dict[str, Any]] = []

    def __call__(self, argv: list[str], timeout: float) -> tuple[int, str, str]:
        self.calls.append({"argv": list(argv), "timeout": timeout})
        return self.handler(argv, timeout)


class TestOpsConfig(unittest.TestCase):
    def test_defaults_when_no_env_or_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            missing = pathlib.Path(tmpdir) / "nonexistent.env"
            cfg = homesrv_ops.OpsConfig.load(environ={}, env_file=missing)
            self.assertEqual(cfg.base_url, "https://rudis.wexy-dev.ru")
            self.assertEqual(cfg.admin_username, "admin")
            self.assertIsNone(cfg.admin_password)
            self.assertEqual(cfg.ssh_host, "reyan@192.168.0.231")
            self.assertEqual(cfg.incus_container, "rudis")
            self.assertEqual(cfg.compose_dir, "/opt/rudis/deploy/homesrv")
            self.assertEqual(cfg.http_timeout, 15.0)
            self.assertEqual(cfg.ssh_timeout, 20.0)

    def test_env_file_loading_and_env_precedence(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            env_path = pathlib.Path(tmpdir) / "homesrv.env"
            env_path.write_text(
                "\n".join(
                    [
                        "# comment line",
                        "",
                        "RUDIS_OPS_BASE_URL='https://file.example.com/'",
                        'export RUDIS_OPS_ADMIN_USERNAME="file_admin"',
                        "RUDIS_OPS_ADMIN_PASSWORD=file_secret",
                        "RUDIS_OPS_SSH_HOST=ops@10.0.0.5",
                        "RUDIS_OPS_INCUS_CONTAINER=rudis-stg",
                        "RUDIS_OPS_COMPOSE_DIR=/srv/rudis/",
                        "RUDIS_OPS_HTTP_TIMEOUT=7",
                        "RUDIS_OPS_SSH_TIMEOUT=12",
                    ]
                ),
                encoding="utf-8",
            )
            env = {
                "RUDIS_OPS_ENV_FILE": str(env_path),
                "RUDIS_OPS_ADMIN_USERNAME": "env_admin",
                "RUDIS_OPS_ADMIN_PASSWORD": "env_secret",
                "RUDIS_OPS_HTTP_TIMEOUT": "30",
            }
            cfg = homesrv_ops.OpsConfig.load(environ=env)
            self.assertEqual(cfg.base_url, "https://file.example.com")
            self.assertEqual(cfg.admin_username, "env_admin")
            self.assertEqual(cfg.admin_password, "env_secret")
            self.assertEqual(cfg.ssh_host, "ops@10.0.0.5")
            self.assertEqual(cfg.incus_container, "rudis-stg")
            self.assertEqual(cfg.compose_dir, "/srv/rudis")
            self.assertEqual(cfg.http_timeout, 30.0)
            self.assertEqual(cfg.ssh_timeout, 12.0)

    def test_missing_password_raises_clear_error_on_admin_call(self) -> None:
        cfg = homesrv_ops.OpsConfig(admin_password=None)
        http = MockHttpTransport(lambda *a: (200, {}, b"{}"))
        client = homesrv_ops.HomesrvOpsClient(cfg, http_transport=http)
        with self.assertRaises(homesrv_ops.OpsConfigError) as ctx:
            client.telemetry_summary(hours=24)
        self.assertIn("RUDIS_OPS_ADMIN_PASSWORD", str(ctx.exception))
        self.assertEqual(len(http.calls), 0)

    def test_invalid_config_values_rejected(self) -> None:
        with self.assertRaises(homesrv_ops.OpsConfigError):
            homesrv_ops.OpsConfig(base_url="ftp://bad.host")
        with self.assertRaises(homesrv_ops.OpsConfigError):
            homesrv_ops.OpsConfig(ssh_host="user@host; rm -rf /")
        with self.assertRaises(homesrv_ops.OpsConfigError):
            homesrv_ops.OpsConfig(incus_container="rudis; id")
        with self.assertRaises(homesrv_ops.OpsConfigError):
            homesrv_ops.OpsConfig(compose_dir="/opt/rudis/../etc")


class TestLogParsingAndFiltering(unittest.TestCase):
    def test_parse_rudis_server_json_log(self) -> None:
        line = (
            'rudis-server-1  | 2026-04-01T12:00:01.123456789Z '
            '{"ts":"2026-04-01T12:00:01.123Z","level":"WARN","target":"rudis_server::calls",'
            '"request_id":"req-42","call_id":"call-99","message":"ice restart triggered","peer":"alice"}'
        )
        entry = homesrv_ops.parse_log_line(line)
        assert entry is not None
        self.assertEqual(entry["service"], "rudis-server")
        self.assertEqual(entry["ts"], "2026-04-01T12:00:01.123Z")
        self.assertEqual(entry["level"], "warn")
        self.assertEqual(entry["target"], "rudis_server::calls")
        self.assertEqual(entry["request_id"], "req-42")
        self.assertEqual(entry["call_id"], "call-99")
        self.assertEqual(entry["message"], "ice restart triggered")
        self.assertEqual(entry["fields"]["peer"], "alice")
        self.assertEqual(entry["raw_format"], "json")

    def test_parse_livekit_json_log_with_epoch_ts(self) -> None:
        line = (
            'livekit-1  | 2026-04-01T12:00:02.000Z '
            '{"level":"info","ts":1775044802.5,"logger":"livekit.room",'
            '"msg":"participant joined","room":"call-99","participant":"bob"}'
        )
        entry = homesrv_ops.parse_log_line(line, default_service="livekit")
        assert entry is not None
        self.assertEqual(entry["service"], "livekit")
        self.assertEqual(entry["ts"], "2026-04-01T12:00:02.500Z")
        self.assertEqual(entry["level"], "info")
        self.assertEqual(entry["target"], "livekit.room")
        self.assertEqual(entry["call_id"], "call-99")
        self.assertEqual(entry["message"], "participant joined")
        self.assertEqual(entry["fields"]["participant"], "bob")

    def test_parse_openresty_json_and_plain_logs(self) -> None:
        # Exact rudis_json format from deploy/homesrv/openresty/rudis.conf (method/uri)
        rudis_json_line = (
            'openresty-1 | 2026-04-01T12:00:03.000Z '
            '{"ts":"2026-04-01T12:00:03+00:00","request_id":"req-502",'
            '"remote_addr":"10.0.0.5","method":"GET","uri":"/api/v1/ws",'
            '"status":502,"bytes":128,"request_time":0.42,'
            '"upstream_time":"0.41","upstream_addr":"172.28.0.3:3000"}'
        )
        rudis_entry = homesrv_ops.parse_log_line(rudis_json_line, default_service="openresty")
        assert rudis_entry is not None
        self.assertEqual(rudis_entry["service"], "openresty")
        self.assertEqual(rudis_entry["ts"], "2026-04-01T12:00:03.000Z")
        self.assertEqual(rudis_entry["level"], "error")
        self.assertEqual(rudis_entry["request_id"], "req-502")
        self.assertEqual(rudis_entry["message"], "GET /api/v1/ws -> 502 (0.42s)")

        # Legacy fallback with request_method/request_uri
        json_line = (
            'openresty-1 | 2026-04-01T12:00:03.000Z '
            '{"time_iso8601":"2026-04-01T12:00:03+00:00","status":502,'
            '"request_method":"GET","request_uri":"/api/v1/ws","request_id":"req-502","request_time":0.42}'
        )
        entry = homesrv_ops.parse_log_line(json_line, default_service="openresty")
        assert entry is not None
        self.assertEqual(entry["service"], "openresty")
        self.assertEqual(entry["level"], "error")
        self.assertEqual(entry["request_id"], "req-502")
        self.assertIn("GET /api/v1/ws -> 502", entry["message"])

        err_line = (
            "openresty-1 | 2026-04-01T12:00:04.000Z "
            "2026/04/01 12:00:04 [error] 12#12: *99 upstream timed out"
        )
        err_entry = homesrv_ops.parse_log_line(err_line, default_service="openresty")
        assert err_entry is not None
        self.assertEqual(err_entry["level"], "error")
        self.assertEqual(err_entry["raw_format"], "text")
        self.assertIn("upstream timed out", err_entry["message"])

        plain_line = "rudis-server-1 | 2026-04-01T12:00:05.000Z INFO booting rudis-server request_id=boot-1"
        plain_entry = homesrv_ops.parse_log_line(plain_line)
        assert plain_entry is not None
        self.assertEqual(plain_entry["level"], "info")
        self.assertEqual(plain_entry["request_id"], "boot-1")
        self.assertEqual(plain_entry["raw_format"], "text")

    def test_log_filtering_and_injection_defense(self) -> None:
        raw_stdout = "\n".join(
            [
                'rudis-server-1 | 2026-04-01T12:00:01Z {"ts":"2026-04-01T12:00:01Z","level":"DEBUG","request_id":"r1","call_id":"c1","message":"debug tick"}',
                'rudis-server-1 | 2026-04-01T12:00:02Z {"ts":"2026-04-01T12:00:02Z","level":"INFO","request_id":"r2","call_id":"c1","message":"call started"}',
                'rudis-server-1 | 2026-04-01T12:00:03Z {"ts":"2026-04-01T12:00:03Z","level":"WARN","request_id":"r2","call_id":"c1","message":"jitter spike"}',
                'rudis-server-1 | 2026-04-01T12:00:04Z {"ts":"2026-04-01T12:00:04Z","level":"ERROR","request_id":"r3","call_id":"c2","message":"token Bearer secret_abc_123"}',
            ]
        )
        ssh = MockSshRunner(lambda argv, timeout: (0, raw_stdout, ""))
        client = homesrv_ops.HomesrvOpsClient(homesrv_ops.OpsConfig(), ssh_runner=ssh)

        # Injection attempts must fail validation before touching SSH
        with self.assertRaises(homesrv_ops.OpsValidationError):
            client.logs(service="; rm -rf /")
        with self.assertRaises(homesrv_ops.OpsValidationError):
            client.logs(since="1h; id")
        with self.assertRaises(homesrv_ops.OpsValidationError):
            client.logs(since="-f")
        with self.assertRaises(homesrv_ops.OpsValidationError):
            client.logs(tail="10; id")  # type: ignore[arg-type]
        with self.assertRaises(homesrv_ops.OpsValidationError):
            client.logs(level="error; id")
        self.assertEqual(len(ssh.calls), 0)

        # tail=999999 is clamped to 2000; grep/request_id/call_id stay in Python, never in argv
        res = client.logs(
            service="rudis-server",
            since="2h",
            tail=999999,
            level="warn",
            grep="SPIKE; $(id)",
            request_id="r2",
            call_id="c1",
        )
        self.assertEqual(res["tail"], 2000)
        self.assertEqual(res["matched"], 0)
        argv = ssh.calls[-1]["argv"]
        self.assertEqual(
            argv[:7],
            [
                "ssh",
                "-n",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "--",
            ],
        )
        self.assertEqual(argv[7], "reyan@192.168.0.231")
        self.assertEqual(len(argv), 9)
        remote_tokens = shlex.split(argv[8])
        self.assertIn("2000", remote_tokens)
        self.assertNotIn("999999", remote_tokens)
        self.assertNotIn("SPIKE; $(id)", argv[8])
        self.assertNotIn("r2", remote_tokens)
        self.assertNotIn("c1", remote_tokens)
        self.assertEqual(
            remote_tokens,
            [
                "incus",
                "exec",
                "rudis",
                "--",
                "docker",
                "compose",
                "-f",
                "/opt/rudis/deploy/homesrv/docker-compose.yml",
                "logs",
                "--no-color",
                "--timestamps",
                "--since",
                "2h",
                "--tail",
                "2000",
                "rudis-server",
            ],
        )

        # Positive filtering: level=warn + call_id=c1 + grep=spike + request_id=r2
        res2 = client.logs(
            service="rudis-server",
            since="2026-04-01T12:00:00Z",
            tail=0,
            level="warn",
            grep="SPIKE",
            request_id="r2",
            call_id="c1",
        )
        self.assertEqual(res2["tail"], 1)
        self.assertEqual(res2["matched"], 1)
        self.assertEqual(res2["entries"][0]["message"], "jitter spike")

        # Secret inside log line is redacted
        res_err = client.logs(service="rudis-server", level="error")
        self.assertEqual(res_err["matched"], 1)
        self.assertNotIn("secret_abc_123", res_err["entries"][0]["message"])
        self.assertIn("Bearer [REDACTED]", res_err["entries"][0]["message"])


class TestSanitizer(unittest.TestCase):
    def test_sanitize_text_and_nested_values(self) -> None:
        jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTYifQ.sig_part_here"
        raw = (
            f"Authorization: Bearer tok_live_12345 jwt={jwt} "
            '{"password": "p1", "refresh_token": "rt_1", "access_token": "at_1"} '
            "RUDIS_MASTER_SECRET=super_master_key password=plain_pass"
        )
        cleaned = homesrv_ops.sanitize_text(raw)
        for secret in ("tok_live_12345", jwt, "p1", "rt_1", "at_1", "super_master_key", "plain_pass"):
            self.assertNotIn(secret, cleaned)
        self.assertIn("Bearer [REDACTED]", cleaned)
        self.assertIn("[REDACTED_JWT]", cleaned)

        nested = homesrv_ops.sanitize_value(
            {
                "username": "alice",
                "password": "secret-password",
                "tokens": {"refresh_token": "ref-xyz", "access_token": "acc-xyz"},
                "RUDIS_MASTER_SECRET": "master-xyz",
                "log_excerpt": f"header Bearer abc.def and {jwt}",
            }
        )
        self.assertEqual(nested["username"], "alice")
        self.assertEqual(nested["password"], "[REDACTED]")
        self.assertEqual(nested["tokens"]["refresh_token"], "[REDACTED]")
        self.assertEqual(nested["tokens"]["access_token"], "[REDACTED]")
        self.assertEqual(nested["RUDIS_MASTER_SECRET"], "[REDACTED]")
        self.assertNotIn("abc.def", nested["log_excerpt"])
        self.assertNotIn(jwt, nested["log_excerpt"])

    def test_sanitize_extended_secrets_and_escaping(self) -> None:
        raw = (
            'livekit_api_secret=lk_sec_999 api_key=ak_live_111 '
            'ticket="tkt_secret_222" secret=top_sec_333 '
            'Authorization: Basic dXNlcjpwYXNz '
            'Authorization: Bearer "tok_quoted_444" '
            r'Bearer \"tok_escaped_555\" '
            'refresh_token: Some("rt_some_dbl_666") '
            "api_key=Some('ak_some_sgl_777') "
            r'{\"refresh_token\":\"rt_escaped_888\",\"livekit_api_secret\":\"lk_escaped_999\"} '
            'authorization=raw_auth_000'
        )
        cleaned = homesrv_ops.sanitize_text(raw)
        for secret in (
            "lk_sec_999",
            "ak_live_111",
            "tkt_secret_222",
            "top_sec_333",
            "dXNlcjpwYXNz",
            "tok_quoted_444",
            "tok_escaped_555",
            "rt_some_dbl_666",
            "ak_some_sgl_777",
            "rt_escaped_888",
            "lk_escaped_999",
            "raw_auth_000",
        ):
            self.assertNotIn(secret, cleaned, f"leaked {secret!r} in {cleaned!r}")
        self.assertIn("Basic [REDACTED]", cleaned)
        self.assertIn("Bearer [REDACTED]", cleaned)
        # Sanitization must be idempotent
        self.assertEqual(homesrv_ops.sanitize_text(cleaned), cleaned)

        nested = homesrv_ops.sanitize_value(
            {
                "livekit_api_secret": "lk_s",
                "api_key": "ak_s",
                "secret": "sec_s",
                "ticket": "tkt_s",
                "authorization": "Basic dXNlcjpwYXNz",
                "safe": "visible",
            }
        )
        for key in ("livekit_api_secret", "api_key", "secret", "ticket", "authorization"):
            self.assertEqual(nested[key], "[REDACTED]")
        self.assertEqual(nested["safe"], "visible")

    def test_default_ssh_runner_passes_devnull_stdin(self) -> None:
        completed = subprocess.CompletedProcess(args=["ssh"], returncode=0, stdout="ok", stderr="")
        with mock.patch("homesrv_ops.subprocess.run", return_value=completed) as m_run:
            rc, out, err = homesrv_ops._default_ssh_runner(["ssh", "-n", "--", "h", "cmd"], 5.0)
            self.assertEqual((rc, out, err), (0, "ok", ""))
            m_run.assert_called_once()
            _, kwargs = m_run.call_args
            self.assertIs(kwargs["stdin"], subprocess.DEVNULL)


class TestHttpAuthAndEndpoints(unittest.TestCase):
    def test_auto_login_cache_and_401_retry(self) -> None:
        login_count = 0
        telemetry_attempts = 0

        def handler(method: str, url: str, headers: dict[str, str], body: bytes | None, timeout: float):
            nonlocal login_count, telemetry_attempts
            self.assertEqual(headers.get("User-Agent"), "rudis-ops/1.0")
            if url.endswith("/api/v1/auth/login"):
                login_count += 1
                parsed = json.loads(body.decode("utf-8")) if body else {}
                self.assertEqual(parsed["username"], "admin")
                self.assertEqual(parsed["password"], "pw123")
                self.assertEqual(parsed["device_label"], "rudis-ops")
                return (
                    200,
                    {},
                    _json_bytes({"tokens": {"access_token": f"tok-{login_count}", "refresh_token": "ref"}}),
                )
            if "/api/v1/admin/telemetry?" in url:
                telemetry_attempts += 1
                if telemetry_attempts == 2:
                    # Simulate expired token on 2nd telemetry call
                    return (401, {}, _json_bytes({"error": "expired"}))
                expected_tok = "tok-1" if telemetry_attempts == 1 else "tok-2"
                self.assertEqual(headers.get("Authorization"), f"Bearer {expected_tok}")
                return (200, {}, _json_bytes({"window_hours": 24, "total_events": 10}))
            return (404, {}, b"not found")

        http = MockHttpTransport(handler)
        cfg = homesrv_ops.OpsConfig(base_url="https://rudis.test", admin_password="pw123")
        client = homesrv_ops.HomesrvOpsClient(cfg, http_transport=http)

        # 1st call logs in and caches tok-1
        res1 = client.telemetry_summary(hours=24)
        self.assertEqual(res1["total_events"], 10)
        self.assertEqual(login_count, 1)

        # 2nd call hits 401 -> re-logs in once -> retries with tok-2 -> succeeds
        res2 = client.telemetry_summary(hours=24)
        self.assertEqual(res2["total_events"], 10)
        self.assertEqual(login_count, 2)
        self.assertEqual(telemetry_attempts, 3)

        # 3rd call reuses cached tok-2 without another login
        res3 = client.telemetry_summary(hours=24)
        self.assertEqual(res3["total_events"], 10)
        self.assertEqual(login_count, 2)

    def test_top_level_access_token_fallback_and_admin_queries(self) -> None:
        def handler(method: str, url: str, headers: dict[str, str], body: bytes | None, timeout: float):
            if url.endswith("/api/v1/auth/login"):
                return (200, {}, _json_bytes({"access_token": "flat-tok"}))
            parsed = urllib.parse.urlsplit(url)
            qs = urllib.parse.parse_qs(parsed.query)
            if parsed.path == "/api/v1/admin/telemetry/events":
                self.assertEqual(qs["error_only"], ["true"])
                self.assertEqual(qs["username"], ["alice"])
                self.assertEqual(qs["limit"], ["50"])
                return (200, {}, _json_bytes({"events": [{"kind": "rtc_error"}], "next_cursor": "c2"}))
            if parsed.path == "/api/v1/admin/diagnostics":
                self.assertEqual(qs["call_id"], ["call-1"])
                return (200, {}, _json_bytes({"reports": [{"id": "rep-1"}], "next_cursor": None}))
            if parsed.path == "/api/v1/admin/diagnostics/rep-1":
                return (
                    200,
                    {},
                    _json_bytes({"id": "rep-1", "log_excerpt": "Authorization: Bearer leak_token"}),
                )
            return (404, {}, b"not found")

        http = MockHttpTransport(handler)
        cfg = homesrv_ops.OpsConfig(base_url="https://rudis.test", admin_password="pw")
        client = homesrv_ops.HomesrvOpsClient(cfg, http_transport=http)

        ev = client.telemetry_events(hours=12, username="alice", error_only=True, limit=50)
        self.assertEqual(ev["next_cursor"], "c2")

        dl = client.diagnostics_list(hours=12, call_id="call-1")
        self.assertEqual(dl["reports"][0]["id"], "rep-1")

        dg = client.diagnostics_get("rep-1")
        self.assertNotIn("leak_token", dg["log_excerpt"])
        self.assertIn("Bearer [REDACTED]", dg["log_excerpt"])

        with self.assertRaises(homesrv_ops.OpsValidationError):
            client.diagnostics_get("../../etc/passwd")

    def test_health_combines_http_and_ssh(self) -> None:
        def http_handler(method: str, url: str, headers: dict[str, str], body: bytes | None, timeout: float):
            if url.endswith("/healthz"):
                return (200, {}, _json_bytes({"status": "ok"}))
            if url.endswith("/readyz"):
                return (200, {}, _json_bytes({"status": "ready"}))
            return (404, {}, b"")

        def ssh_handler(argv: list[str], timeout: float):
            cmd = " ".join(argv)
            if " ps --format json" in cmd:
                return (
                    0,
                    '{"Name":"rudis-server-1","State":"running"}\n{"Name":"livekit-1","State":"running"}\n',
                    "",
                )
            if " df -h " in cmd:
                return (
                    0,
                    "Filesystem      Size  Used Avail Use% Mounted on\n/dev/sda1       100G   20G   80G  20% /\n",
                    "",
                )
            if " ls -lt " in cmd:
                return (
                    0,
                    "total 12\n-rw-r--r-- 1 root root 4096 2026-04-01 03:00 rudis_20260401.sql.gz\n",
                    "",
                )
            return (1, "", "unexpected command")

        ssh = MockSshRunner(ssh_handler)
        client = homesrv_ops.HomesrvOpsClient(
            homesrv_ops.OpsConfig(base_url="https://rudis.test"),
            http_transport=MockHttpTransport(http_handler),
            ssh_runner=ssh,
        )
        res = client.health()
        self.assertTrue(res["ok"])
        self.assertEqual(len(res["containers"]), 2)
        self.assertEqual(res["disk"][0]["mount"], "/")
        self.assertEqual(res["postgres_backups"][0]["name"], "rudis_20260401.sql.gz")
        self.assertEqual(res["warnings"], [])

        # F11 + F12/C6: every SSH health command uses -n, --, single shlex.join arg,
        # and runs inside incus exec <container> -- ... (including df and ls backups).
        self.assertEqual(len(ssh.calls), 3)
        remote_cmds = []
        for call in ssh.calls:
            argv = call["argv"]
            self.assertEqual(
                argv[:8],
                [
                    "ssh",
                    "-n",
                    "-o",
                    "BatchMode=yes",
                    "-o",
                    "ConnectTimeout=10",
                    "--",
                    "reyan@192.168.0.231",
                ],
            )
            self.assertEqual(len(argv), 9)
            tokens = shlex.split(argv[8])
            self.assertEqual(tokens[:4], ["incus", "exec", "rudis", "--"])
            remote_cmds.append(tokens[4:])
        self.assertEqual(remote_cmds[1], ["df", "-h", "/", "/var/backups/rudis"])
        self.assertEqual(
            remote_cmds[2],
            ["ls", "-lt", "--time-style=long-iso", "/var/backups/rudis/postgres"],
        )


class TestCallTrace(unittest.TestCase):
    def test_chronological_merge_all_sources(self) -> None:
        def http_handler(method: str, url: str, headers: dict[str, str], body: bytes | None, timeout: float):
            if url.endswith("/api/v1/auth/login"):
                return (200, {}, _json_bytes({"tokens": {"access_token": "tok"}}))
            if "/api/v1/admin/telemetry/events" in url:
                return (
                    200,
                    {},
                    _json_bytes(
                        {
                            "events": [
                                {
                                    "occurred_at": "2026-04-01T12:00:05.000Z",
                                    "kind": "rtc_error",
                                    "username": "alice",
                                    "error_code": "ice_failed",
                                }
                            ]
                        }
                    ),
                )
            if "/api/v1/admin/diagnostics" in url:
                return (
                    200,
                    {},
                    _json_bytes(
                        {
                            "reports": [
                                {
                                    "id": "diag-7",
                                    "created_at": "2026-04-01T12:00:08.000Z",
                                    "kind": "crash",
                                    "username": "alice",
                                    "summary": "audio thread panic",
                                }
                            ]
                        }
                    ),
                )
            return (404, {}, b"")

        def ssh_handler(argv: list[str], timeout: float):
            remote_tokens = shlex.split(argv[-1])
            if remote_tokens[-1] == "rudis-server":
                return (
                    0,
                    'rudis-server-1 | 2026-04-01T12:00:01Z {"ts":"2026-04-01T12:00:01.000Z","level":"INFO","call_id":"call-77","message":"call created"}\n',
                    "",
                )
            if remote_tokens[-1] == "livekit":
                return (
                    0,
                    'livekit-1 | 2026-04-01T12:00:03Z {"ts":"2026-04-01T12:00:03.000Z","level":"info","room":"call-77","msg":"room active"}\n',
                    "",
                )
            return (1, "", "bad service")

        cfg = homesrv_ops.OpsConfig(base_url="https://rudis.test", admin_password="pw")
        client = homesrv_ops.HomesrvOpsClient(
            cfg,
            http_transport=MockHttpTransport(http_handler),
            ssh_runner=MockSshRunner(ssh_handler),
        )
        trace = client.call_trace(call_id="call-77", hours=6)
        self.assertEqual(trace["warnings"], [])
        self.assertEqual(trace["counts"]["total"], 4)
        sources_in_order = [item["source"] for item in trace["timeline"]]
        self.assertEqual(
            sources_in_order,
            ["rudis-server", "livekit", "telemetry", "diagnostics"],
        )

    def test_partial_degradation_when_ssh_fails(self) -> None:
        def http_handler(method: str, url: str, headers: dict[str, str], body: bytes | None, timeout: float):
            if url.endswith("/api/v1/auth/login"):
                return (200, {}, _json_bytes({"tokens": {"access_token": "tok"}}))
            if "/api/v1/admin/telemetry/events" in url:
                return (
                    200,
                    {},
                    _json_bytes(
                        {
                            "events": [
                                {
                                    "occurred_at": "2026-04-01T12:00:05.000Z",
                                    "kind": "call_started",
                                    "username": "bob",
                                }
                            ]
                        }
                    ),
                )
            if "/api/v1/admin/diagnostics" in url:
                return (200, {}, _json_bytes({"reports": []}))
            return (404, {}, b"")

        def failing_ssh(argv: list[str], timeout: float):
            raise homesrv_ops.OpsSshError("Connection refused")

        cfg = homesrv_ops.OpsConfig(base_url="https://rudis.test", admin_password="pw")
        client = homesrv_ops.HomesrvOpsClient(
            cfg,
            http_transport=MockHttpTransport(http_handler),
            ssh_runner=MockSshRunner(failing_ssh),
        )
        trace = client.call_trace(username="bob", hours=2)
        self.assertEqual(trace["counts"]["telemetry"], 1)
        self.assertEqual(trace["counts"]["rudis-server"], 0)
        self.assertEqual(trace["counts"]["livekit"], 0)
        self.assertEqual(len(trace["warnings"]), 2)
        self.assertTrue(any("rudis-server logs unavailable" in w for w in trace["warnings"]))
        self.assertTrue(any("livekit logs unavailable" in w for w in trace["warnings"]))

    def test_call_trace_requires_call_id_or_username(self) -> None:
        client = homesrv_ops.HomesrvOpsClient(homesrv_ops.OpsConfig())
        with self.assertRaises(homesrv_ops.OpsValidationError):
            client.call_trace()


class TestMcpProtocol(unittest.TestCase):
    def _make_server(self) -> rudis_ops_mcp.RudisOpsMcpServer:
        def http_handler(method: str, url: str, headers: dict[str, str], body: bytes | None, timeout: float):
            if url.endswith("/healthz") or url.endswith("/readyz"):
                return (200, {}, _json_bytes({"status": "ok"}))
            if url.endswith("/api/v1/auth/login"):
                return (200, {}, _json_bytes({"tokens": {"access_token": "tok"}}))
            if "/api/v1/admin/telemetry/events" in url:
                return (200, {}, _json_bytes({"events": [{"occurred_at": "2026-04-01T12:00:00Z", "kind": "ws_error"}], "next_cursor": None}))
            if "/api/v1/admin/telemetry" in url:
                return (200, {}, _json_bytes({"window_hours": 24, "total_events": 42}))
            if "/api/v1/admin/diagnostics/rep-9" in url:
                return (200, {}, _json_bytes({"id": "rep-9", "log_excerpt": "ok"}))
            if "/api/v1/admin/diagnostics/17" in url:
                return (200, {}, _json_bytes({"id": 17, "log_excerpt": "ok"}))
            if "/api/v1/admin/diagnostics" in url:
                return (200, {}, _json_bytes({"reports": [{"id": "rep-9", "created_at": "2026-04-01T12:00:01Z"}], "next_cursor": None}))
            return (404, {}, b"not found")

        def ssh_handler(argv: list[str], timeout: float):
            cmd = " ".join(argv)
            if " logs " in cmd:
                return (
                    0,
                    'rudis-server-1 | 2026-04-01T12:00:02Z {"ts":"2026-04-01T12:00:02Z","level":"INFO","call_id":"call-1","message":"hello"}\n',
                    "",
                )
            if " ps --format json" in cmd:
                return (0, '[{"Name":"rudis-server-1","State":"running"}]', "")
            if " df -h " in cmd:
                return (0, "Filesystem Size Used Avail Use% Mounted on\n/dev/sda1 50G 10G 40G 20% /\n", "")
            if " ls -lt " in cmd:
                return (0, "total 0\n", "")
            return (1, "", "unknown")

        client = homesrv_ops.HomesrvOpsClient(
            homesrv_ops.OpsConfig(base_url="https://rudis.test", admin_password="pw"),
            http_transport=MockHttpTransport(http_handler),
            ssh_runner=MockSshRunner(ssh_handler),
        )
        return rudis_ops_mcp.RudisOpsMcpServer(client=client)

    def test_full_mcp_lifecycle_and_all_tools(self) -> None:
        server = self._make_server()

        # initialize
        init_resp = server.handle_message(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": "2024-11-05"},
            }
        )
        assert init_resp is not None
        self.assertEqual(init_resp["result"]["protocolVersion"], "2024-11-05")
        self.assertEqual(init_resp["result"]["serverInfo"]["name"], "rudis-ops")

        # notifications/initialized -> no response
        notif_resp = server.handle_message(
            {"jsonrpc": "2.0", "method": "notifications/initialized"}
        )
        self.assertIsNone(notif_resp)

        # ping
        ping_resp = server.handle_message({"jsonrpc": "2.0", "id": 2, "method": "ping"})
        assert ping_resp is not None
        self.assertEqual(ping_resp["result"], {})

        # tools/list
        list_resp = server.handle_message({"jsonrpc": "2.0", "id": 3, "method": "tools/list"})
        assert list_resp is not None
        tools = list_resp["result"]["tools"]
        names = [t["name"] for t in tools]
        self.assertEqual(
            names,
            [
                "rudis_health",
                "rudis_logs",
                "rudis_telemetry_summary",
                "rudis_telemetry_events",
                "rudis_diagnostics_list",
                "rudis_diagnostics_get",
                "rudis_call_trace",
            ],
        )
        for t in tools:
            self.assertIn("inputSchema", t)
            self.assertTrue(t["annotations"]["readOnlyHint"])
            self.assertFalse(t["annotations"]["destructiveHint"])

        # tools/call for all 7 tools
        tool_calls = [
            ("rudis_health", {}),
            ("rudis_logs", {"service": "rudis-server", "since": "1h", "tail": 50}),
            ("rudis_telemetry_summary", {"hours": 24}),
            ("rudis_telemetry_events", {"hours": 24, "error_only": True}),
            ("rudis_diagnostics_list", {"hours": 24}),
            ("rudis_diagnostics_get", {"report_id": "rep-9"}),
            ("rudis_call_trace", {"call_id": "call-1", "hours": 6}),
        ]
        for idx, (tool_name, tool_args) in enumerate(tool_calls, start=10):
            resp = server.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": idx,
                    "method": "tools/call",
                    "params": {"name": tool_name, "arguments": tool_args},
                }
            )
            assert resp is not None
            self.assertIn("result", resp, f"tool {tool_name} failed: {resp}")
            self.assertFalse(resp["result"]["isError"], f"tool {tool_name} returned isError")
            payload = json.loads(resp["result"]["content"][0]["text"])
            self.assertIsInstance(payload, dict)

    def test_mcp_negative_cases_and_stdio_loop(self) -> None:
        server = self._make_server()
        requests = [
            "{broken json",
            json.dumps({"jsonrpc": "2.0", "id": 1, "method": "unknown/method"}),
            json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {"name": "rudis_delete_everything", "arguments": {}},
                }
            ),
            json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {"name": "rudis_logs", "arguments": "not-an-object"},
                }
            ),
            json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "tools/call",
                    "params": {"name": "rudis_logs", "arguments": {"service": "; rm -rf /"}},
                }
            ),
            json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "tools/call",
                    "params": {"name": "rudis_diagnostics_get", "arguments": {}},
                }
            ),
            json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": 6,
                    "method": "tools/call",
                    "params": {"name": "rudis_health", "arguments": {"unexpected": 1}},
                }
            ),
            json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json.dumps({"jsonrpc": "2.0", "id": 7, "method": "ping"}),
        ]
        stdin = io.StringIO("\n".join(requests) + "\n")
        stdout = io.StringIO()
        rc = server.serve_stdio(stdin=stdin, stdout=stdout)
        self.assertEqual(rc, 0)

        lines = [line for line in stdout.getvalue().splitlines() if line.strip()]
        # 8 responses (notification emits nothing)
        self.assertEqual(len(lines), 8)
        responses = [json.loads(line) for line in lines]

        # 0: parse error -32700
        self.assertEqual(responses[0]["error"]["code"], -32700)
        # 1: unknown method -32601
        self.assertEqual(responses[1]["error"]["code"], -32601)
        # 2: unknown tool -32602
        self.assertEqual(responses[2]["error"]["code"], -32602)
        # 3: non-dict arguments -32602
        self.assertEqual(responses[3]["error"]["code"], -32602)
        # 4: invalid service -> MCP tool error isError=True
        self.assertTrue(responses[4]["result"]["isError"])
        # 5: missing required report_id -> MCP tool error isError=True
        self.assertTrue(responses[5]["result"]["isError"])
        # 6: unknown extra arg -> MCP tool error isError=True
        self.assertTrue(responses[6]["result"]["isError"])
        # 7: server stayed alive and answered ping
        self.assertEqual(responses[7]["id"], 7)
        self.assertEqual(responses[7]["result"], {})

    def test_mcp_integer_and_string_cursor_and_report_id(self) -> None:
        server = self._make_server()
        tools_by_name = {t["name"]: t for t in rudis_ops_mcp.TOOL_DEFINITIONS}
        self.assertEqual(
            tools_by_name["rudis_telemetry_events"]["inputSchema"]["properties"]["cursor"]["type"],
            ["integer", "string"],
        )
        self.assertEqual(
            tools_by_name["rudis_diagnostics_list"]["inputSchema"]["properties"]["cursor"]["type"],
            ["integer", "string"],
        )
        self.assertEqual(
            tools_by_name["rudis_diagnostics_get"]["inputSchema"]["properties"]["report_id"]["type"],
            ["integer", "string"],
        )

        # Accept JSON integers for report_id and cursor
        for idx, (tool_name, tool_args) in enumerate(
            [
                ("rudis_diagnostics_get", {"report_id": 17}),
                ("rudis_telemetry_events", {"cursor": 42}),
                ("rudis_diagnostics_list", {"cursor": 99}),
            ],
            start=1,
        ):
            resp = server.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": idx,
                    "method": "tools/call",
                    "params": {"name": tool_name, "arguments": tool_args},
                }
            )
            assert resp is not None
            self.assertFalse(resp["result"]["isError"], f"{tool_name}({tool_args}) failed: {resp}")

        # Reject bool and empty string for report_id and cursor
        for idx, (tool_name, tool_args) in enumerate(
            [
                ("rudis_diagnostics_get", {"report_id": True}),
                ("rudis_diagnostics_get", {"report_id": False}),
                ("rudis_diagnostics_get", {"report_id": ""}),
                ("rudis_diagnostics_get", {"report_id": -1}),
                ("rudis_telemetry_events", {"cursor": True}),
                ("rudis_telemetry_events", {"cursor": ""}),
                ("rudis_diagnostics_list", {"cursor": False}),
            ],
            start=10,
        ):
            resp = server.handle_message(
                {
                    "jsonrpc": "2.0",
                    "id": idx,
                    "method": "tools/call",
                    "params": {"name": tool_name, "arguments": tool_args},
                }
            )
            assert resp is not None
            self.assertTrue(
                resp["result"]["isError"],
                f"expected isError=True for {tool_name}({tool_args}): {resp}",
            )


class TestCliDispatch(unittest.TestCase):
    def test_cli_telemetry_summary_and_error_exit(self) -> None:
        def http_handler(method: str, url: str, headers: dict[str, str], body: bytes | None, timeout: float):
            if url.endswith("/api/v1/auth/login"):
                return (200, {}, _json_bytes({"tokens": {"access_token": "tok"}}))
            if "/api/v1/admin/telemetry" in url:
                return (200, {}, _json_bytes({"window_hours": 6, "total_events": 3}))
            return (404, {}, b"")

        client = homesrv_ops.HomesrvOpsClient(
            homesrv_ops.OpsConfig(base_url="https://rudis.test", admin_password="pw"),
            http_transport=MockHttpTransport(http_handler),
        )
        out_buf = io.StringIO()
        err_buf = io.StringIO()
        old_out, old_err = sys.stdout, sys.stderr
        try:
            sys.stdout, sys.stderr = out_buf, err_buf
            rc = homesrv_ops.main(["--compact-json", "telemetry-summary", "--hours", "6"], client=client)
            self.assertEqual(rc, 0)
            self.assertEqual(json.loads(out_buf.getvalue())["total_events"], 3)

            rc_bad = homesrv_ops.main(["diagnostics-get", "../bad"], client=client)
            self.assertEqual(rc_bad, 1)
            self.assertIn("Invalid report_id", err_buf.getvalue())
        finally:
            sys.stdout, sys.stderr = old_out, old_err


if __name__ == "__main__":
    unittest.main()
