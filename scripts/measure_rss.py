#!/usr/bin/env python3
"""Measure Rudis desktop idle memory usage via Linux /proc.

Each run launches `rudis-desktop` (or a specified binary), waits an idle period,
samples /proc/<pid>/status (`VmRSS`) and /proc/<pid>/smaps_rollup (`Rss`, `Pss`,
`Private_Dirty`), terminates the process cleanly, and prints the median in kB.

    python3 scripts/measure_rss.py [BINARY] [--runs N] [--idle-seconds S]
"""

from __future__ import annotations

import argparse
import contextlib
import os
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from collections.abc import Mapping, Sequence
from pathlib import Path

try:
    from build_common import cargo_target_dir
except ModuleNotFoundError:  # pragma: no cover - package import fallback
    from scripts.build_common import cargo_target_dir

REPO_ROOT = Path(__file__).resolve().parent.parent
IDLE_SECONDS = 3.0
POLL_S = 0.1
STOP_TIMEOUT_S = 5.0
SMAPS_FIELDS = ("Rss", "Pss", "Private_Dirty")
METRICS = ("VmRSS", *SMAPS_FIELDS)


def default_binary(
    root: Path = REPO_ROOT,
    env: Mapping[str, str] | None = None,
) -> Path:
    return cargo_target_dir(root, env=env) / "release" / "rudis-desktop"


class RunFailure(Exception):
    """A measurement could not be completed; `status` is the exit code to return."""

    def __init__(self, message: str, status: int = 1) -> None:
        super().__init__(message)
        self.status = status


def spawn(
    binary: Path,
    extra_args: Sequence[str],
    *,
    strip_display: bool,
    env: Mapping[str, str] | None = None,
) -> subprocess.Popen[bytes]:
    child_env = dict(os.environ if env is None else env)
    if strip_display:
        child_env.pop("WAYLAND_DISPLAY", None)
        child_env.pop("DISPLAY", None)
    return subprocess.Popen(
        [str(binary), *extra_args],
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        env=child_env,
    )


def sample(pid: int) -> dict[str, int]:
    """VmRSS from /proc/<pid>/status and Rss, Pss, Private_Dirty from smaps_rollup, in kB."""
    values: dict[str, int] = {}
    try:
        for line in Path(f"/proc/{pid}/status").read_text(encoding="utf-8").splitlines():
            key, _, rest = line.partition(":")
            if key == "VmRSS":
                values[key] = int(rest.split()[0])
        for line in Path(f"/proc/{pid}/smaps_rollup").read_text(encoding="utf-8").splitlines():
            key, _, rest = line.partition(":")
            if key in SMAPS_FIELDS:
                values[key] = int(rest.split()[0])
    except OSError as error:
        raise RunFailure(f"cannot read /proc for pid {pid}: {error}") from error
    missing = [metric for metric in METRICS if metric not in values]
    if missing:
        raise RunFailure(f"no {', '.join(missing)} in /proc for pid {pid}")
    return values


def stop_process(proc: subprocess.Popen[bytes]) -> None:
    if proc.poll() is not None:
        return
    proc.send_signal(signal.SIGTERM)
    try:
        proc.wait(timeout=STOP_TIMEOUT_S)
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()


def run_once(
    binary: Path,
    extra_args: Sequence[str],
    *,
    idle_seconds: float,
    strip_display: bool,
    base_env: Mapping[str, str] | None = None,
) -> dict[str, int]:
    """Run one fresh process and return its idle /proc memory sample in kB."""
    env = dict(os.environ if base_env is None else base_env)
    with contextlib.ExitStack() as stack:
        if not env.get("RUDIS_APP_ROOT"):
            env["RUDIS_APP_ROOT"] = stack.enter_context(
                tempfile.TemporaryDirectory(prefix="rudis-rss-app-root-")
            )
        proc = spawn(binary, extra_args, strip_display=strip_display, env=env)
        try:
            deadline = time.monotonic() + idle_seconds
            while True:
                code = proc.poll()
                if code is not None:
                    raise RunFailure(
                        f"{binary.name} exited before idle sample (status {code})",
                        status=3 if code == 3 else 1,
                    )
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                time.sleep(min(POLL_S, remaining))
            return sample(proc.pid)
        finally:
            stop_process(proc)


def format_table(runs: int, idle_seconds: float, samples: dict[str, list[int]]) -> str:
    header = f"{'median of ' + str(runs) + ' runs, kB':<24}" + "".join(
        f"{metric:>16}" for metric in METRICS
    )
    medians = [round(statistics.median(samples[metric])) for metric in METRICS]
    label = f"idle ({idle_seconds:g} s)"
    row = f"{label:<24}" + "".join(f"{median:>16}" for median in medians)
    return f"{header}\n{row}"


def _self_test_app_root_isolation() -> None:
    """Verify auto-created temp RUDIS_APP_ROOT cleanup and external preservation."""
    probe_script = (
        "import os, pathlib, sys, time; "
        "root = os.environ.get('RUDIS_APP_ROOT', ''); "
        "is_empty = os.path.isdir(root) and not os.listdir(root); "
        "pathlib.Path(sys.argv[1]).write_text(f'{root}\\n{int(is_empty)}\\n', encoding='utf-8'); "
        "time.sleep(30)"
    )
    python_bin = Path(sys.executable)
    with tempfile.TemporaryDirectory(prefix="rudis-rss-selftest-") as work:
        work_path = Path(work)

        # Case 1: unset and empty RUDIS_APP_ROOT -> fresh empty temp dir, deleted after run.
        for label, override in (("unset", None), ("empty", "")):
            marker = work_path / f"marker-{label}.txt"
            base_env = {k: v for k, v in os.environ.items() if k != "RUDIS_APP_ROOT"}
            if override is not None:
                base_env["RUDIS_APP_ROOT"] = override
            run_once(
                python_bin,
                ["-c", probe_script, str(marker)],
                idle_seconds=0.25,
                strip_display=True,
                base_env=base_env,
            )
            lines = marker.read_text(encoding="utf-8").splitlines()
            if len(lines) != 2 or not lines[0] or lines[1] != "1":
                raise RunFailure(f"self-test ({label}) expected empty temp RUDIS_APP_ROOT, got {lines!r}")
            if Path(lines[0]).exists():
                raise RunFailure(f"self-test ({label}) temp RUDIS_APP_ROOT was not cleaned up: {lines[0]}")

        # Case 2: explicitly set RUDIS_APP_ROOT -> preserved and NOT deleted after run.
        explicit_root = work_path / "explicit-root"
        explicit_root.mkdir()
        sentinel = explicit_root / "keep.txt"
        sentinel.write_text("keep", encoding="utf-8")
        marker = work_path / "marker-explicit.txt"
        base_env = dict(os.environ)
        base_env["RUDIS_APP_ROOT"] = str(explicit_root)
        run_once(
            python_bin,
            ["-c", probe_script, str(marker)],
            idle_seconds=0.25,
            strip_display=True,
            base_env=base_env,
        )
        lines = marker.read_text(encoding="utf-8").splitlines()
        if not lines or lines[0] != str(explicit_root):
            raise RunFailure(
                f"self-test (explicit) expected RUDIS_APP_ROOT={explicit_root}, got {lines!r}"
            )
        if not explicit_root.is_dir() or not sentinel.is_file():
            raise RunFailure("self-test (explicit) external RUDIS_APP_ROOT was unexpectedly removed")


def _self_test_cargo_target_dir() -> None:
    abs_target = (REPO_ROOT / "custom-abs-target").resolve()
    cases = (
        ("unset", {}, REPO_ROOT / "target"),
        ("empty", {"CARGO_TARGET_DIR": ""}, REPO_ROOT / "target"),
        ("whitespace", {"CARGO_TARGET_DIR": "  \t\n "}, REPO_ROOT / "target"),
        ("relative", {"CARGO_TARGET_DIR": "custom/target"}, REPO_ROOT / "custom" / "target"),
        ("absolute", {"CARGO_TARGET_DIR": str(abs_target)}, abs_target),
    )
    for label, env_case, expected_base in cases:
        expected = expected_base / "release" / "rudis-desktop"
        actual = default_binary(REPO_ROOT, env=env_case)
        if actual != expected:
            raise RunFailure(
                f"self-test CARGO_TARGET_DIR ({label}) expected {expected}, got {actual}"
            )
    previous = os.environ.get("CARGO_TARGET_DIR")
    try:
        os.environ["CARGO_TARGET_DIR"] = str(abs_target)
        if default_binary() != abs_target / "release" / "rudis-desktop":
            raise RunFailure("self-test dynamic CARGO_TARGET_DIR lookup failed")
        os.environ["CARGO_TARGET_DIR"] = "   "
        if default_binary() != REPO_ROOT / "target" / "release" / "rudis-desktop":
            raise RunFailure("self-test dynamic whitespace CARGO_TARGET_DIR fallback failed")
    finally:
        if previous is None:
            os.environ.pop("CARGO_TARGET_DIR", None)
        else:
            os.environ["CARGO_TARGET_DIR"] = previous


def self_test() -> None:
    _self_test_cargo_target_dir()
    if sys.platform.startswith("linux"):
        current = sample(os.getpid())
        for metric in METRICS:
            if current[metric] <= 0:
                raise RunFailure(f"self-test expected positive {metric}, got {current[metric]}")
        _self_test_app_root_isolation()
    table = format_table(
        3,
        IDLE_SECONDS,
        {
            "VmRSS": [10000, 12000, 11000],
            "Rss": [10000, 12000, 11000],
            "Pss": [8000, 9000, 8500],
            "Private_Dirty": [4000, 4500, 4200],
        },
    )
    if "median of 3 runs, kB" not in table or "11000" not in table or "8500" not in table:
        raise RunFailure("table formatting self-test failed")
    print("[rudis-rss] self-test passed", flush=True)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument(
        "binary",
        nargs="?",
        default=None,
        help="rudis-desktop binary (default: release build in CARGO_TARGET_DIR or target/)",
    )
    parser.add_argument(
        "--runs",
        type=int,
        default=3,
        help="fresh processes to measure; median is printed (default: 3)",
    )
    parser.add_argument(
        "--idle-seconds",
        type=float,
        default=IDLE_SECONDS,
        help="seconds to wait before sampling /proc (default: 3.0)",
    )
    parser.add_argument(
        "--strip-display",
        action="store_true",
        help="remove WAYLAND_DISPLAY and DISPLAY from child environment",
    )
    parser.add_argument(
        "--arg",
        action="append",
        default=[],
        help="extra argument forwarded to the binary (repeatable)",
    )
    parser.add_argument("--self-test", action="store_true", help="verify script logic and exit")
    args = parser.parse_args(argv)

    if args.self_test:
        self_test()
        return 0
    if args.runs < 1:
        parser.error("--runs must be at least 1")
    if args.idle_seconds < 0:
        parser.error("--idle-seconds must be non-negative")
    if not sys.platform.startswith("linux"):
        print("measure_rss: Linux /proc is required", file=sys.stderr)
        return 1

    binary = Path(args.binary) if args.binary is not None else default_binary()
    if not binary.is_file():
        print(
            f"rudis-desktop binary not found at {binary}; build it first with `make build-desktop`",
            file=sys.stderr,
        )
        return 2

    idle: dict[str, list[int]] = {metric: [] for metric in METRICS}
    try:
        for run_index in range(1, args.runs + 1):
            print(f"run {run_index}/{args.runs}", file=sys.stderr)
            idle_sample = run_once(
                binary,
                args.arg,
                idle_seconds=args.idle_seconds,
                strip_display=args.strip_display,
            )
            for metric in METRICS:
                idle[metric].append(idle_sample[metric])
    except RunFailure as failure:
        print(f"measure_rss: {failure}", file=sys.stderr)
        return failure.status

    non_positive = [
        f"idle {metric}={value}"
        for metric, values in idle.items()
        for value in values
        if value <= 0
    ]
    if non_positive:
        print(f"measure_rss: non-positive samples: {', '.join(non_positive)}", file=sys.stderr)
        return 1
    print(format_table(args.runs, args.idle_seconds, idle))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
