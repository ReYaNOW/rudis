#!/usr/bin/env python3
"""Build, package, and run Rudis on Linux (x86_64).

No third-party Python modules are required. The script builds `rudis-desktop`
and `rudis-media-worker` via Cargo and packages both binaries into a portable
ZIP archive under `dist/linux/` with POSIX executable permissions preserved.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import platform
import shutil
import stat
import subprocess
import sys
import tempfile
import zipfile
from dataclasses import dataclass
from pathlib import Path
from typing import Mapping, Sequence

from build_common import (
    PlanError,
    cargo_target_dir,
    confirm,
    default_build_plan,
    interactive_build_plan,
    is_interactive,
    print_plan,
    read_cargo_version,
    self_test as build_plan_self_test,
    should_open_menu,
)

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_TARGET = "x86_64-unknown-linux-gnu"
APP_NAME = "Rudis"
PACKAGE_NAME = "rudis-desktop"
BIN_NAME = "rudis-desktop"
MEDIA_WORKER_PACKAGE_NAME = "rudis-rtc"
MEDIA_WORKER_BIN_NAME = "rudis-media-worker"
DIST_DIR = ROOT / "dist" / "linux"


class BuildError(RuntimeError):
    pass


@dataclass(frozen=True)
class BuildArtifacts:
    executable: Path
    media_worker: Path
    archive: Path | None


def log(message: str) -> None:
    print(f"[rudis-linux] {message}", flush=True)


def shell_quote(value: str) -> str:
    if value and all(character.isalnum() or character in "-._/:=" for character in value):
        return value
    return "'" + value.replace("'", "'\\''") + "'"


def run(
    command: Sequence[str | os.PathLike[str]],
    *,
    cwd: Path = ROOT,
    env: Mapping[str, str] | None = None,
    capture: bool = False,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    printable = " ".join(shell_quote(os.fspath(part)) for part in command)
    log(f"$ {printable}")
    return subprocess.run(
        [os.fspath(part) for part in command],
        cwd=cwd,
        env=dict(env) if env is not None else None,
        check=check,
        text=True,
        stdout=subprocess.PIPE if capture else None,
        stderr=subprocess.PIPE if capture else None,
    )


def cargo_version() -> str:
    try:
        return read_cargo_version(ROOT, ROOT / "crates" / PACKAGE_NAME / "Cargo.toml")
    except PlanError as error:
        raise BuildError(str(error)) from error


def require_commands(names: Sequence[str]) -> None:
    missing = [name for name in names if shutil.which(name) is None]
    if missing:
        raise BuildError("missing required commands: " + ", ".join(missing))


def linux_test_command(target: str | None = None) -> list[str]:
    command = ["cargo", "test", "--workspace", "--locked"]
    if target:
        command.extend(["--target", target])
    return command


def linux_build_command(*, release: bool, target: str | None = None) -> list[str]:
    command = ["cargo", "build", "--locked", "-p", PACKAGE_NAME]
    if target:
        command.extend(["--target", target])
    if release:
        command.append("--release")
    return command


def linux_media_worker_build_command(
    *, release: bool, target: str | None = None
) -> list[str]:
    command = [
        "cargo",
        "build",
        "--locked",
        "-p",
        MEDIA_WORKER_PACKAGE_NAME,
        "--bin",
        MEDIA_WORKER_BIN_NAME,
    ]
    if target:
        command.extend(["--target", target])
    if release:
        command.append("--release")
    return command


def _binary_output_path(
    bin_name: str,
    *,
    release: bool,
    target: str | None = None,
    env: Mapping[str, str] | None = None,
) -> Path:
    profile = "release" if release else "debug"
    target_dir = cargo_target_dir(ROOT, env=env)
    if target:
        return target_dir / target / profile / bin_name
    return target_dir / profile / bin_name


def build_binaries(
    *,
    release: bool,
    run_tests: bool,
    target: str | None = None,
) -> tuple[Path, Path]:
    if run_tests:
        run(linux_test_command(target))
    run(linux_build_command(release=release, target=target))
    executable = _binary_output_path(BIN_NAME, release=release, target=target)
    if not executable.is_file():
        raise BuildError(f"built executable not found: {executable}")
    run(linux_media_worker_build_command(release=release, target=target))
    media_worker = _binary_output_path(
        MEDIA_WORKER_BIN_NAME, release=release, target=target
    )
    if not media_worker.is_file():
        raise BuildError(f"built media worker not found: {media_worker}")
    return executable, media_worker


def linux_arch_label(target: str | None = None) -> str:
    if target is not None:
        parts = target.split("-")
        if len(parts) < 3 or parts[2] != "linux":
            raise BuildError(f"unsupported non-Linux target triple: {target}")
        if parts[0] == "x86_64":
            return "linux-x86_64"
        if parts[0] == "aarch64":
            return "linux-aarch64"
        raise BuildError(f"unsupported Linux target architecture: {target}")
    machine = platform.machine().lower()
    if machine in ("x86_64", "amd64"):
        return "linux-x86_64"
    if machine in ("aarch64", "arm64"):
        return "linux-aarch64"
    raise BuildError(f"unsupported Linux host architecture: {machine or 'unknown'}")


def package_archive(
    executable: Path,
    media_worker: Path,
    version: str,
    *,
    target: str | None = None,
    output_dir: Path = DIST_DIR,
) -> Path:
    if not executable.is_file():
        raise BuildError(f"executable not found: {executable}")
    if not media_worker.is_file():
        raise BuildError(f"media worker executable not found: {media_worker}")
    arch_label = linux_arch_label(target)
    root_name = f"{APP_NAME}-{version}-{arch_label}"
    archive = output_dir / f"{root_name}.zip"
    archive.parent.mkdir(parents=True, exist_ok=True)
    if archive.exists():
        archive.unlink()
    with zipfile.ZipFile(
        archive, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9
    ) as output:
        for source, entry_name in (
            (executable, f"{root_name}/{BIN_NAME}"),
            (media_worker, f"{root_name}/{MEDIA_WORKER_BIN_NAME}"),
        ):
            info = zipfile.ZipInfo(entry_name)
            info.compress_type = zipfile.ZIP_DEFLATED
            info.external_attr = (stat.S_IFREG | 0o755) << 16
            output.writestr(info, source.read_bytes())
    if os.name == "posix":
        os.chmod(archive, 0o644)
    return archive


def artifact_digest(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def self_test() -> None:
    version = cargo_version() if (ROOT / "Cargo.toml").is_file() else "0.1.0"
    if linux_test_command(DEFAULT_TARGET) != [
        "cargo",
        "test",
        "--workspace",
        "--locked",
        "--target",
        DEFAULT_TARGET,
    ]:
        raise BuildError("Linux test command self-test failed")
    if linux_build_command(release=True, target=DEFAULT_TARGET) != [
        "cargo",
        "build",
        "--locked",
        "-p",
        PACKAGE_NAME,
        "--target",
        DEFAULT_TARGET,
        "--release",
    ]:
        raise BuildError("Linux build command self-test failed")
    if linux_media_worker_build_command(release=True, target=DEFAULT_TARGET) != [
        "cargo",
        "build",
        "--locked",
        "-p",
        MEDIA_WORKER_PACKAGE_NAME,
        "--bin",
        MEDIA_WORKER_BIN_NAME,
        "--target",
        DEFAULT_TARGET,
        "--release",
    ]:
        raise BuildError("Linux media worker build command self-test failed")

    with tempfile.TemporaryDirectory(prefix="rudis-linux-selftest-") as directory:
        root = Path(directory)
        fake_exe = root / BIN_NAME
        fake_worker = root / MEDIA_WORKER_BIN_NAME
        fake_exe.write_bytes(b"\x7fELFdesktop")
        fake_worker.write_bytes(b"\x7fELFworker")
        dist_root = root / "dist"

        archive = package_archive(
            fake_exe,
            fake_worker,
            version,
            target=DEFAULT_TARGET,
            output_dir=dist_root,
        )
        root_name = f"{APP_NAME}-{version}-linux-x86_64"
        expected_name = f"{root_name}.zip"
        if archive.name != expected_name or not archive.is_file():
            raise BuildError(f"unexpected Linux archive path: {archive}")

        expected_entries = {
            f"{root_name}/{BIN_NAME}",
            f"{root_name}/{MEDIA_WORKER_BIN_NAME}",
        }
        with zipfile.ZipFile(archive, "r") as zf:
            names = set(zf.namelist())
            if names != expected_entries:
                raise BuildError(
                    f"Linux archive entries mismatch: got {names!r}, expected {expected_entries!r}"
                )
            for entry in expected_entries:
                mode = (zf.getinfo(entry).external_attr >> 16) & 0o777
                if mode != 0o755:
                    raise BuildError(
                        f"Linux archive entry {entry} mode expected 0o755, got {oct(mode)}"
                    )
        if os.name == "posix":
            zip_mode = stat.S_IMODE(archive.stat().st_mode)
            if zip_mode != 0o644:
                raise BuildError(
                    f"Linux archive permissions expected 0o644, got {oct(zip_mode)}"
                )

        # Explicit aarch64 target must label the archive as linux-aarch64.
        aarch64_archive = package_archive(
            fake_exe,
            fake_worker,
            version,
            target="aarch64-unknown-linux-gnu",
            output_dir=dist_root,
        )
        aarch64_root = f"{APP_NAME}-{version}-linux-aarch64"
        if (
            aarch64_archive.name != f"{aarch64_root}.zip"
            or not aarch64_archive.is_file()
        ):
            raise BuildError(
                f"unexpected aarch64 Linux archive path: {aarch64_archive}"
            )
        with zipfile.ZipFile(aarch64_archive, "r") as zf:
            aarch64_names = set(zf.namelist())
            expected_aarch64_entries = {
                f"{aarch64_root}/{BIN_NAME}",
                f"{aarch64_root}/{MEDIA_WORKER_BIN_NAME}",
            }
            if aarch64_names != expected_aarch64_entries:
                raise BuildError(
                    f"aarch64 Linux archive entries mismatch: got {aarch64_names!r}, "
                    f"expected {expected_aarch64_entries!r}"
                )

        # Unsupported architectures and non-Linux OS targets must fail explicitly.
        for bad_target in (
            "riscv64gc-unknown-linux-gnu",
            "aarch64-apple-darwin",
            "x86_64-unknown-freebsd",
        ):
            try:
                package_archive(
                    fake_exe,
                    fake_worker,
                    version,
                    target=bad_target,
                    output_dir=dist_root,
                )
            except BuildError:
                pass
            else:
                raise BuildError(f"expected BuildError for unsupported target: {bad_target}")

        # Negative cases: missing main executable or missing media worker must fail.
        for bad_exe, bad_worker in (
            (root / "missing-desktop", fake_worker),
            (fake_exe, root / "missing-worker"),
        ):
            try:
                package_archive(bad_exe, bad_worker, version, output_dir=dist_root)
            except BuildError:
                pass
            else:
                raise BuildError(
                    f"expected BuildError for missing binary ({bad_exe}, {bad_worker})"
                )

        abs_target = (root / "custom-target").resolve()
        target_dir_cases = (
            ("unset", {}, ROOT / "target"),
            ("empty", {"CARGO_TARGET_DIR": ""}, ROOT / "target"),
            ("whitespace", {"CARGO_TARGET_DIR": "   \t "}, ROOT / "target"),
            ("relative", {"CARGO_TARGET_DIR": "custom-target"}, ROOT / "custom-target"),
            ("absolute", {"CARGO_TARGET_DIR": str(abs_target)}, abs_target),
        )
        for label, env_case, expected_base in target_dir_cases:
            if (
                _binary_output_path(BIN_NAME, release=True, env=env_case)
                != expected_base / "release" / BIN_NAME
            ):
                raise BuildError(
                    f"_binary_output_path (default target) self-test failed for {label}"
                )
            if (
                _binary_output_path(
                    MEDIA_WORKER_BIN_NAME,
                    release=True,
                    target=DEFAULT_TARGET,
                    env=env_case,
                )
                != expected_base / DEFAULT_TARGET / "release" / MEDIA_WORKER_BIN_NAME
            ):
                raise BuildError(
                    f"_binary_output_path (explicit target) self-test failed for {label}"
                )

    build_plan_self_test()
    log("self-test passed")


def parse_args(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", default=None, help="Optional explicit Rust target triple")
    parser.add_argument("--debug", action="store_true", help="Build debug profile")
    parser.add_argument("--test", action="store_true", help="Run workspace tests before build")
    parser.add_argument("--tests-only", action="store_true", help="Run tests and stop")
    parser.add_argument("--build-only", action="store_true", help="Build without tests")
    parser.add_argument("--run", action="store_true", help="Launch built executable")
    parser.add_argument("--no-package", action="store_true", help="Skip portable ZIP")
    parser.add_argument("--menu", action="store_true", help="Force the interactive menu")
    parser.add_argument("--yes", action="store_true", help="Do not ask for final confirmation")
    parser.add_argument("--print-plan", action="store_true", help="Print the plan and exit")
    parser.add_argument("--self-test", action="store_true", help="Run script self-tests")
    return parser.parse_args(argv)


def requested_plan(args: argparse.Namespace, raw_argv: Sequence[str]):
    if args.menu and not is_interactive():
        raise BuildError("--menu requires an interactive terminal")
    menu = should_open_menu(raw_argv, force=args.menu)
    if menu:
        plan = interactive_build_plan("Linux", supports_installer=False)
        if not args.yes:
            print_plan(
                plan,
                platform_lines=(f"Target: {args.target or DEFAULT_TARGET}",),
            )
            if not confirm("Start this plan?", default=True):
                raise BuildError("build cancelled")
        return plan
    if args.tests_only and args.build_only:
        raise BuildError("--tests-only and --build-only cannot be combined")
    if args.build_only and args.test:
        raise BuildError("--build-only and --test cannot be combined")
    return default_build_plan(
        run_tests=args.test and not args.build_only,
        tests_only=args.tests_only,
        debug=args.debug,
        package=not args.no_package,
        installer=False,
        run_after_build=args.run,
    )


def main(argv: Sequence[str] | None = None) -> int:
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    if not raw_argv and not is_interactive():
        print(
            "[rudis-linux] No interactive terminal detected. "
            "Run with --help or pass explicit build flags.",
            file=sys.stderr,
        )
        return 2
    args = parse_args(raw_argv)
    if args.self_test:
        self_test()
        return 0
    plan = requested_plan(args, raw_argv)
    print_plan(
        plan,
        platform_lines=(f"Target: {args.target or DEFAULT_TARGET}",),
    )
    if args.print_plan:
        return 0
    if sys.platform != "linux":
        raise BuildError("Linux build must run on Linux; use --self-test elsewhere")

    require_commands(["cargo"])
    if not plan.build:
        run(linux_test_command(args.target))
        log("tests completed; no build requested")
        return 0

    version = cargo_version()
    executable, media_worker = build_binaries(
        release=plan.release,
        run_tests=plan.run_tests,
        target=args.target,
    )
    archive = None
    if plan.package:
        archive = package_archive(
            executable, media_worker, version, target=args.target
        )
        log(f"Linux archive SHA-256: {artifact_digest(archive)}")
    artifacts = BuildArtifacts(
        executable=executable,
        media_worker=media_worker,
        archive=archive,
    )
    log(f"executable: {artifacts.executable}")
    log(f"media worker: {artifacts.media_worker}")
    if artifacts.archive is not None:
        log(f"portable archive: {artifacts.archive}")
    if plan.run_after_build:
        run([artifacts.executable])
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (BuildError, PlanError, subprocess.CalledProcessError, OSError) as error:
        print(f"[rudis-linux] ERROR: {error}", file=sys.stderr)
        raise SystemExit(1)
