#!/usr/bin/env python3
"""Shared, dependency-free planning and interactive menu helpers for Rudis builds."""

from __future__ import annotations

import os
import re
import sys
from dataclasses import dataclass
from io import StringIO
from pathlib import Path
from typing import Callable, Iterable, Mapping, Sequence, TextIO

ROOT = Path(__file__).resolve().parents[1]

try:
    import tomllib
except ImportError:  # pragma: no cover - Python < 3.11 fallback
    tomllib = None  # type: ignore[assignment]


class PlanError(ValueError):
    """Raised when a requested build plan contains incompatible choices."""


@dataclass(frozen=True)
class BuildPlan:
    """Platform-neutral work requested from a Windows or macOS build script."""

    run_tests: bool
    build: bool
    release: bool = True
    package: bool = True
    installer: bool = False
    run_after_build: bool = False

    def validate(self) -> "BuildPlan":
        if not self.run_tests and not self.build:
            raise PlanError("the plan must run tests, build Rudis, or both")
        if not self.build:
            if self.package or self.installer or self.run_after_build:
                raise PlanError("tests-only mode cannot package, install, or run a binary")
        if self.installer and not self.package:
            raise PlanError("an installer requires packaging to be enabled")
        return self

    @property
    def profile_name(self) -> str:
        return "release" if self.release else "debug"

    @property
    def action_name(self) -> str:
        if self.run_tests and self.build:
            return "tests + build"
        if self.run_tests:
            return "tests only"
        return "build only"

    def phases(self) -> tuple[str, ...]:
        phases: list[str] = []
        if self.run_tests:
            phases.append("tests")
        if self.build:
            phases.append("build")
        if self.package:
            phases.append("package")
        if self.installer:
            phases.append("installer")
        if self.run_after_build:
            phases.append("run")
        return tuple(phases)

    def summary_lines(self) -> tuple[str, ...]:
        return (
            f"Action:       {self.action_name}",
            f"Profile:      {self.profile_name if self.build else 'n/a'}",
            f"Package:      {'yes' if self.package else 'no'}",
            f"Installer:    {'yes' if self.installer else 'no'}",
            f"Run after:    {'yes' if self.run_after_build else 'no'}",
            f"Phases:       {' -> '.join(self.phases())}",
        )


@dataclass(frozen=True)
class MenuChoice:
    label: str
    value: object
    detail: str = ""


def parse_cargo_version(manifest_text: str) -> str | None:
    """Extract a concrete package or workspace.package version string from Cargo.toml text."""
    if tomllib is not None:
        data = tomllib.loads(manifest_text)
        package = data.get("package")
        if isinstance(package, dict) and isinstance(package.get("version"), str):
            return package["version"]
        workspace = data.get("workspace")
        if isinstance(workspace, dict):
            ws_package = workspace.get("package")
            if isinstance(ws_package, dict) and isinstance(ws_package.get("version"), str):
                return ws_package["version"]
        return None
    header = manifest_text.split("[dependencies]", 1)[0]
    match = re.search(r'^version\s*=\s*"([^"]+)"', header, re.MULTILINE)
    return match.group(1) if match else None


def cargo_target_dir(
    root: Path = ROOT,
    env: Mapping[str, str] | None = None,
) -> Path:
    """Resolve Cargo's target directory from CARGO_TARGET_DIR with fallback to root/target."""
    source = os.environ if env is None else env
    raw = source.get("CARGO_TARGET_DIR")
    if raw is not None:
        stripped = raw.strip()
        if stripped:
            path = Path(stripped)
            return path if path.is_absolute() else root / path
    return root / "target"


def read_cargo_version(root: Path, package_manifest: Path | None = None) -> str:
    """Read Rudis version from package Cargo.toml or workspace Cargo.toml."""
    candidates: list[Path] = []
    if package_manifest is not None:
        candidates.append(package_manifest)
    candidates.append(root / "Cargo.toml")
    for manifest in candidates:
        if not manifest.is_file():
            continue
        version = parse_cargo_version(manifest.read_text(encoding="utf-8"))
        if version:
            return version
    raise PlanError("Cargo.toml package or workspace.package version not found")


def is_interactive(
    stdin: TextIO | None = None,
    stdout: TextIO | None = None,
) -> bool:
    source = sys.stdin if stdin is None else stdin
    destination = sys.stdout if stdout is None else stdout
    return bool(getattr(source, "isatty", lambda: False)()) and bool(
        getattr(destination, "isatty", lambda: False)()
    )


def should_open_menu(
    argv: Sequence[str],
    *,
    force: bool = False,
    stdin: TextIO | None = None,
    stdout: TextIO | None = None,
) -> bool:
    return force or (not argv and is_interactive(stdin, stdout))


def _supports_color(stream: TextIO) -> bool:
    return (
        os.environ.get("NO_COLOR") is None
        and bool(getattr(stream, "isatty", lambda: False)())
        and os.environ.get("TERM", "") != "dumb"
    )


def _style(text: str, code: str, stream: TextIO) -> str:
    if not _supports_color(stream):
        return text
    return f"\x1b[{code}m{text}\x1b[0m"


def print_header(
    title: str,
    subtitle: str,
    *,
    output: TextIO | None = None,
) -> None:
    stream = sys.stdout if output is None else output
    width = max(56, len(title) + 8, len(subtitle) + 8)
    border = "=" * width
    print(_style(border, "36", stream), file=stream)
    print(_style(f"  {title}", "1;36", stream), file=stream)
    print(f"  {subtitle}", file=stream)
    print(_style(border, "36", stream), file=stream)


def choose(
    prompt: str,
    choices: Sequence[MenuChoice],
    *,
    default: int = 0,
    input_fn: Callable[[str], str] = input,
    output: TextIO | None = None,
) -> object:
    if not choices:
        raise PlanError("menu choice list cannot be empty")
    if default < 0 or default >= len(choices):
        raise PlanError("menu default index is out of range")
    stream = sys.stdout if output is None else output
    print(file=stream)
    print(_style(prompt, "1", stream), file=stream)
    for index, choice in enumerate(choices, start=1):
        marker = "*" if index - 1 == default else " "
        detail = f" - {choice.detail}" if choice.detail else ""
        print(f"  {marker} {index}. {choice.label}{detail}", file=stream)
    while True:
        answer = input_fn(f"Select [default {default + 1}]: ").strip()
        if not answer:
            return choices[default].value
        try:
            selected = int(answer) - 1
        except ValueError:
            print("Enter the number of an option.", file=stream)
            continue
        if 0 <= selected < len(choices):
            return choices[selected].value
        print(f"Choose a number from 1 to {len(choices)}.", file=stream)


def confirm(
    prompt: str,
    *,
    default: bool,
    input_fn: Callable[[str], str] = input,
    output: TextIO | None = None,
) -> bool:
    stream = sys.stdout if output is None else output
    suffix = "[Y/n]" if default else "[y/N]"
    while True:
        answer = input_fn(f"{prompt} {suffix}: ").strip().lower()
        if not answer:
            return default
        if answer in {"y", "yes", "1", "true"}:
            return True
        if answer in {"n", "no", "0", "false"}:
            return False
        print("Enter y or n.", file=stream)


def interactive_build_plan(
    platform_name: str,
    *,
    supports_installer: bool,
    input_fn: Callable[[str], str] = input,
    output: TextIO | None = None,
) -> BuildPlan:
    stream = sys.stdout if output is None else output
    print_header(
        "Rudis build menu",
        f"Tests, builds, and packaging for {platform_name}",
        output=stream,
    )
    action = choose(
        "What should be done?",
        (
            MenuChoice("Tests only", "tests", "do not build or package"),
            MenuChoice("Build only", "build"),
            MenuChoice("Tests, then build", "tests-build"),
        ),
        default=2,
        input_fn=input_fn,
        output=stream,
    )
    build = action != "tests"
    run_tests = action != "build"
    if not build:
        return BuildPlan(
            run_tests=True,
            build=False,
            package=False,
            installer=False,
            run_after_build=False,
        ).validate()

    release = bool(
        choose(
            "Build profile",
            (
                MenuChoice("Release", True, "optimized build"),
                MenuChoice("Debug", False, "faster compile"),
            ),
            default=0,
            input_fn=input_fn,
            output=stream,
        )
    )
    package = confirm(
        f"Create the standard {platform_name} package?",
        default=True,
        input_fn=input_fn,
        output=stream,
    )
    installer = False
    if supports_installer and package:
        installer = confirm(
            "Also create the installer?",
            default=False,
            input_fn=input_fn,
            output=stream,
        )
    run_after = confirm(
        "Run Rudis after a successful build?",
        default=False,
        input_fn=input_fn,
        output=stream,
    )
    return BuildPlan(
        run_tests=run_tests,
        build=True,
        release=release,
        package=package,
        installer=installer,
        run_after_build=run_after,
    ).validate()


def print_plan(
    plan: BuildPlan,
    *,
    platform_lines: Iterable[str] = (),
    output: TextIO | None = None,
) -> None:
    stream = sys.stdout if output is None else output
    print(file=stream)
    print(_style("Selected plan", "1;36", stream), file=stream)
    for line in (*plan.summary_lines(), *tuple(platform_lines)):
        print(f"  {line}", file=stream)


def default_build_plan(
    *,
    run_tests: bool,
    tests_only: bool,
    debug: bool,
    package: bool,
    installer: bool,
    run_after_build: bool,
) -> BuildPlan:
    build = not tests_only
    return BuildPlan(
        run_tests=run_tests or tests_only,
        build=build,
        release=not debug,
        package=package if build else False,
        installer=installer if build else False,
        run_after_build=run_after_build if build else False,
    ).validate()


def self_test() -> None:
    release = BuildPlan(True, True).validate()
    if release.phases() != ("tests", "build", "package"):
        raise PlanError("release phase order self-test failed")
    tests = BuildPlan(True, False, package=False).validate()
    if tests.action_name != "tests only":
        raise PlanError("tests-only plan self-test failed")
    try:
        BuildPlan(False, True, package=False, installer=True).validate()
    except PlanError:
        pass
    else:
        raise PlanError("installer without package must be rejected")

    if parse_cargo_version('[package]\nname = "rudis-desktop"\nversion = "0.2.0"\n') != "0.2.0":
        raise PlanError("package version parser self-test failed")
    if (
        parse_cargo_version('[workspace.package]\nversion = "0.1.0"\nedition = "2024"\n')
        != "0.1.0"
    ):
        raise PlanError("workspace.package version parser self-test failed")
    if (
        parse_cargo_version('[package]\nname = "rudis-desktop"\nversion.workspace = true\n')
        is not None
    ):
        raise PlanError("workspace-inherited version should return None")

    class TtyBuffer(StringIO):
        def isatty(self) -> bool:
            return True

    terminal = TtyBuffer()
    if not should_open_menu([], stdin=terminal, stdout=terminal):
        raise PlanError("no-argument interactive menu self-test failed")
    if should_open_menu([], stdin=StringIO(), stdout=StringIO()):
        raise PlanError("non-interactive menu guard self-test failed")

    answers = iter(("3", "1", "n", "n"))
    menu_plan = interactive_build_plan(
        "self-test",
        supports_installer=False,
        input_fn=lambda _prompt: next(answers),
        output=StringIO(),
    )
    if not menu_plan.run_tests or not menu_plan.release:
        raise PlanError("interactive plan selection self-test failed")
    if menu_plan.package or menu_plan.run_after_build:
        raise PlanError("interactive plan confirmation self-test failed")

    abs_target = (ROOT / "custom-abs-target").resolve()
    if cargo_target_dir(ROOT, env={}) != ROOT / "target":
        raise PlanError("unset CARGO_TARGET_DIR fallback self-test failed")
    if cargo_target_dir(ROOT, env={"CARGO_TARGET_DIR": ""}) != ROOT / "target":
        raise PlanError("empty CARGO_TARGET_DIR fallback self-test failed")
    if cargo_target_dir(ROOT, env={"CARGO_TARGET_DIR": "  \t\n "}) != ROOT / "target":
        raise PlanError("whitespace CARGO_TARGET_DIR fallback self-test failed")
    if (
        cargo_target_dir(ROOT, env={"CARGO_TARGET_DIR": "custom-target"})
        != ROOT / "custom-target"
    ):
        raise PlanError("relative CARGO_TARGET_DIR resolution self-test failed")
    if cargo_target_dir(ROOT, env={"CARGO_TARGET_DIR": str(abs_target)}) != abs_target:
        raise PlanError("absolute CARGO_TARGET_DIR resolution self-test failed")


__all__ = [
    "BuildPlan",
    "MenuChoice",
    "PlanError",
    "ROOT",
    "cargo_target_dir",
    "choose",
    "confirm",
    "default_build_plan",
    "interactive_build_plan",
    "is_interactive",
    "parse_cargo_version",
    "print_header",
    "print_plan",
    "read_cargo_version",
    "self_test",
    "should_open_menu",
]
