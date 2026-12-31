#!/usr/bin/env python3
"""Build, bundle, sign, notarize, package, and run Rudis on macOS.

Script uses only Python standard library plus command-line tools shipped with
Xcode Command Line Tools. It can build arm64, x86_64, or Universal 2 bundles,
creates a native .app with Retina metadata, signs it, creates a compressed DMG,
and optionally submits artifacts to Apple notarytool.
"""

from __future__ import annotations

import argparse
import hashlib
import os
import plistlib
import re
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
    MenuChoice,
    PlanError,
    cargo_target_dir,
    choose,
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
APP_NAME = "Rudis"
PACKAGE_NAME = "rudis-desktop"
BIN_NAME = "rudis-desktop"
MEDIA_WORKER_PACKAGE_NAME = "rudis-rtc"
MEDIA_WORKER_BIN_NAME = "rudis-media-worker"
BUNDLE_ID = "com.rudis.Rudis"
ICON_PNG = ROOT / "assets" / "icon.png"
DIST_DIR = ROOT / "dist" / "macos"
TARGET_ARM64 = "aarch64-apple-darwin"
TARGET_X86_64 = "x86_64-apple-darwin"
DEFAULT_MINIMUM_SYSTEM = "12.3"
MACOS_MANIFEST_TARGET_MAP: dict[str, str] = {
    TARGET_ARM64: "macos-aarch64",
    TARGET_X86_64: "macos-x86_64",
    "universal2": "macos-universal",
}


def build_support_dir(env: Mapping[str, str] | None = None) -> Path:
    return cargo_target_dir(ROOT, env=env) / "rudis-macos-resources"


def target_binary_path(
    target: str,
    profile: str,
    binary_name: str,
    *,
    env: Mapping[str, str] | None = None,
) -> Path:
    return cargo_target_dir(ROOT, env=env) / target / profile / binary_name


class BuildError(RuntimeError):
    pass


@dataclass(frozen=True)
class BundleArtifacts:
    app: Path
    dmg: Path | None
    notarization_upload: Path | None
    update_zip: Path | None = None


def log(message: str) -> None:
    print(f"[rudis-macos] {message}", flush=True)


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


def shell_quote(value: str) -> str:
    if value and all(character.isalnum() or character in "-._/:=" for character in value):
        return value
    return "'" + value.replace("'", "'\\''") + "'"


def cargo_version() -> str:
    try:
        return read_cargo_version(ROOT, ROOT / "crates" / PACKAGE_NAME / "Cargo.toml")
    except PlanError as error:
        raise BuildError(str(error)) from error


def command_exists(name: str) -> bool:
    return shutil.which(name) is not None


def require_commands(names: Sequence[str]) -> None:
    missing = [name for name in names if not command_exists(name)]
    if missing:
        raise BuildError("missing required commands: " + ", ".join(missing))


def rust_target_installed(target: str) -> bool:
    result = run(["rustup", "target", "list", "--installed"], capture=True)
    return target in result.stdout.split()


def ensure_rust_target(target: str, install: bool) -> None:
    if rust_target_installed(target):
        return
    if not install:
        raise BuildError(
            f"Rust target {target} is missing. Run: rustup target add {target}"
        )
    run(["rustup", "target", "add", target])


def native_target(machine: str | None = None) -> str:
    machine = machine or os.uname().machine
    if machine == "arm64":
        return TARGET_ARM64
    if machine == "x86_64":
        return TARGET_X86_64
    raise BuildError(f"unsupported native macOS architecture: {machine}")


def targets_for_architecture(
    architecture: str,
    *,
    machine: str | None = None,
) -> list[str]:
    if architecture == "arm64":
        return [TARGET_ARM64]
    if architecture == "x86_64":
        return [TARGET_X86_64]
    if architecture == "universal":
        return [TARGET_ARM64, TARGET_X86_64]
    if architecture == "native":
        return [native_target(machine)]
    raise BuildError(f"unsupported architecture mode: {architecture}")


def validate_minimum_system(value: str) -> str:
    if not re.fullmatch(r"\d+\.\d+(?:\.\d+)?", value):
        raise BuildError(
            "--minimum-system must be a numeric macOS version such as 12.3 or 14.5"
        )
    return value


def _parse_macos_version(value: str) -> tuple[int, int, int]:
    parts = [int(part) for part in validate_minimum_system(value).split(".")]
    while len(parts) < 3:
        parts.append(0)
    return (parts[0], parts[1], parts[2])


def verify_macos_macho_links(
    desktop_otool_l: str,
    worker_otool_l_load_cmds: str,
    *,
    minimum_system: str = DEFAULT_MINIMUM_SYSTEM,
) -> None:
    linked_dylibs = [
        line.strip()
        for line in desktop_otool_l.splitlines()
        if line[:1] in ("\t", " ") and line.strip()
    ]
    if not linked_dylibs:
        raise BuildError("rudis-desktop otool -L output contained no linked libraries")
    for dylib_line in linked_dylibs:
        if "screencapturekit" in dylib_line.lower():
            raise BuildError("rudis-desktop must not link against ScreenCaptureKit")

    required = _parse_macos_version(minimum_system)
    found_versions: list[str] = []
    current_cmd = ""
    for line in worker_otool_l_load_cmds.splitlines():
        cmd_match = re.match(r"^\s*cmd\s+(\S+)\s*$", line)
        if cmd_match:
            current_cmd = cmd_match.group(1)
            continue
        minos_match = re.match(r"^\s*minos\s+(\d+\.\d+(?:\.\d+)?)\s*$", line)
        if minos_match:
            found_versions.append(minos_match.group(1))
            continue
        if current_cmd == "LC_VERSION_MIN_MACOSX":
            ver_match = re.match(r"^\s*version\s+(\d+\.\d+(?:\.\d+)?)\s*$", line)
            if ver_match:
                found_versions.append(ver_match.group(1))

    if not found_versions:
        raise BuildError(
            "rudis-media-worker Mach-O load commands missing minos version"
        )
    for found in found_versions:
        if _parse_macos_version(found) < required:
            raise BuildError(
                f"rudis-media-worker minos {found} is below required {minimum_system}"
            )


def verify_bundle_macho_links(
    executable: Path,
    media_worker: Path,
    *,
    minimum_system: str = DEFAULT_MINIMUM_SYSTEM,
) -> None:
    require_commands(["otool"])
    desktop_links = run(["otool", "-arch", "all", "-L", executable], capture=True).stdout
    worker_load_cmds = run(["otool", "-arch", "all", "-l", media_worker], capture=True).stdout
    verify_macos_macho_links(
        desktop_links,
        worker_load_cmds,
        minimum_system=minimum_system,
    )


def cargo_environment(minimum_system: str) -> dict[str, str]:
    environment = os.environ.copy()
    environment["MACOSX_DEPLOYMENT_TARGET"] = validate_minimum_system(minimum_system)
    return environment


def cargo_test_command(target: str) -> list[str]:
    return [
        "cargo",
        "test",
        "--workspace",
        "--locked",
        "--target",
        target,
    ]


def cargo_build_command(target: str, *, release: bool) -> list[str]:
    command = ["cargo", "build", "--locked", "-p", PACKAGE_NAME, "--target", target]
    if release:
        command.append("--release")
    return command


def cargo_media_worker_build_command(target: str, *, release: bool) -> list[str]:
    command = [
        "cargo",
        "build",
        "--locked",
        "-p",
        MEDIA_WORKER_PACKAGE_NAME,
        "--bin",
        MEDIA_WORKER_BIN_NAME,
        "--target",
        target,
    ]
    if release:
        command.append("--release")
    return command


def run_macos_tests(*, install_targets: bool, minimum_system: str) -> None:
    test_target = native_target()
    ensure_rust_target(test_target, install_targets)
    run(cargo_test_command(test_target), env=cargo_environment(minimum_system))


def build_target(
    target: str,
    *,
    release: bool,
    install_target: bool,
    minimum_system: str,
) -> Path:
    ensure_rust_target(target, install_target)
    environment = cargo_environment(minimum_system)
    command = cargo_build_command(target, release=release)
    profile = "release" if release else "debug"
    run(command, env=environment)
    executable = target_binary_path(target, profile, BIN_NAME, env=environment)
    if not executable.is_file():
        raise BuildError(f"built executable not found: {executable}")
    return executable


def build_media_worker_target(
    target: str,
    *,
    release: bool,
    install_target: bool,
    minimum_system: str,
) -> Path:
    ensure_rust_target(target, install_target)
    environment = cargo_environment(minimum_system)
    command = cargo_media_worker_build_command(target, release=release)
    profile = "release" if release else "debug"
    run(command, env=environment)
    worker = target_binary_path(target, profile, MEDIA_WORKER_BIN_NAME, env=environment)
    if not worker.is_file():
        raise BuildError(f"built media worker not found: {worker}")
    return worker


def _combine_universal_binary(binaries: Sequence[Path], output_name: str) -> Path:
    require_commands(["lipo"])
    output = build_support_dir() / "universal" / output_name
    output.parent.mkdir(parents=True, exist_ok=True)
    run(["lipo", "-create", binaries[0], binaries[1], "-output", output])
    result = run(["lipo", "-archs", output], capture=True)
    architectures = set(result.stdout.split())
    if not {"arm64", "x86_64"}.issubset(architectures):
        raise BuildError(f"Universal 2 verification failed: {result.stdout.strip()}")
    return output


def build_executable(
    architecture: str,
    *,
    release: bool,
    run_tests: bool,
    install_targets: bool,
    minimum_system: str,
) -> tuple[Path, str]:
    targets = targets_for_architecture(architecture)
    if run_tests:
        run_macos_tests(
            install_targets=install_targets, minimum_system=minimum_system
        )
    binaries = [
        build_target(
            target,
            release=release,
            install_target=install_targets,
            minimum_system=minimum_system,
        )
        for target in targets
    ]
    if len(binaries) == 1:
        return binaries[0], targets[0]
    return _combine_universal_binary(binaries, BIN_NAME), "universal2"


def build_media_worker(
    architecture: str,
    *,
    release: bool,
    install_targets: bool,
    minimum_system: str,
) -> Path:
    targets = targets_for_architecture(architecture)
    binaries = [
        build_media_worker_target(
            target,
            release=release,
            install_target=install_targets,
            minimum_system=minimum_system,
        )
        for target in targets
    ]
    if len(binaries) == 1:
        return binaries[0]
    return _combine_universal_binary(binaries, MEDIA_WORKER_BIN_NAME)


def info_plist(version: str, minimum_system: str) -> dict[str, object]:
    return {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleDisplayName": APP_NAME,
        "CFBundleExecutable": APP_NAME,
        "CFBundleIconFile": APP_NAME,
        "CFBundleIdentifier": BUNDLE_ID,
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": APP_NAME,
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": version,
        "LSApplicationCategoryType": "public.app-category.social-networking",
        "LSMinimumSystemVersion": minimum_system,
        "LSMultipleInstancesProhibited": True,
        "NSCameraUsageDescription": "Rudis uses the camera for video calls.",
        "NSHighResolutionCapable": True,
        "NSHumanReadableCopyright": "Copyright Rudis contributors",
        "NSMicrophoneUsageDescription": "Rudis uses the microphone for voice and video calls.",
        "NSPrincipalClass": "NSApplication",
        "NSScreenCaptureUsageDescription": "Rudis uses screen recording to share your screen or windows in calls.",
    }


def write_info_plist(path: Path, version: str, minimum_system: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("wb") as output:
        plistlib.dump(info_plist(version, minimum_system), output, sort_keys=True)


def generate_icns(output: Path) -> None:
    require_commands(["sips", "iconutil"])
    iconset = build_support_dir() / f"{APP_NAME}.iconset"
    if iconset.exists():
        shutil.rmtree(iconset)
    iconset.mkdir(parents=True)
    sizes = [16, 32, 128, 256, 512]
    for size in sizes:
        destination = iconset / f"icon_{size}x{size}.png"
        run(["sips", "-z", str(size), str(size), ICON_PNG, "--out", destination])
        retina = iconset / f"icon_{size}x{size}@2x.png"
        run(["sips", "-z", str(size * 2), str(size * 2), ICON_PNG, "--out", retina])
    output.parent.mkdir(parents=True, exist_ok=True)
    run(["iconutil", "-c", "icns", iconset, "-o", output])
    if not output.is_file():
        raise BuildError(f"iconutil did not create {APP_NAME}.icns")


def bundle_layout(app: Path) -> tuple[Path, Path, Path]:
    contents = app / "Contents"
    macos = contents / "MacOS"
    resources = contents / "Resources"
    return contents, macos, resources


def install_bundle_binaries(
    macos: Path,
    executable: Path,
    media_worker: Path | None = None,
) -> tuple[Path, Path | None]:
    destination = macos / APP_NAME
    shutil.copy2(executable, destination)
    destination.chmod(0o755)
    worker_destination: Path | None = None
    if media_worker is not None:
        if not media_worker.is_file():
            raise BuildError(f"media worker executable not found: {media_worker}")
        worker_destination = macos / MEDIA_WORKER_BIN_NAME
        shutil.copy2(media_worker, worker_destination)
        worker_destination.chmod(0o755)
    return destination, worker_destination


def create_bundle(
    executable: Path,
    *,
    version: str,
    architecture_label: str,
    minimum_system: str,
    media_worker: Path | None = None,
) -> Path:
    app = DIST_DIR / f"{APP_NAME}-{version}-{architecture_label}.app"
    if app.exists():
        shutil.rmtree(app)
    contents, macos, resources = bundle_layout(app)
    macos.mkdir(parents=True)
    resources.mkdir(parents=True)
    install_bundle_binaries(macos, executable, media_worker)
    write_info_plist(contents / "Info.plist", version, minimum_system)
    (contents / "PkgInfo").write_bytes(b"APPL????")
    generate_icns(resources / f"{APP_NAME}.icns")
    return app


def entitlements_plist() -> dict[str, object]:
    # Rudis is not sandboxed and uses only public APIs. Under hardened runtime,
    # grant only microphone and camera entitlements required for voice/video calls.
    return {
        "com.apple.security.device.audio-input": True,
        "com.apple.security.device.camera": True,
    }


def write_entitlements(path: Path) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("wb") as output:
        plistlib.dump(entitlements_plist(), output, sort_keys=True)


def codesign_commands(
    app: Path,
    *,
    identity: str,
    timestamp: bool,
    hardened_runtime: bool,
    entitlements: Path,
) -> list[list[str | os.PathLike[str]]]:
    macos = app / "Contents" / "MacOS"
    executable = macos / APP_NAME
    media_worker = macos / MEDIA_WORKER_BIN_NAME
    common: list[str | os.PathLike[str]] = [
        "codesign",
        "--force",
        "--sign",
        identity,
        "--entitlements",
        entitlements,
    ]
    if hardened_runtime:
        common.extend(["--options", "runtime"])
    if timestamp and identity != "-":
        common.append("--timestamp")

    # Sign nested helper binaries first, main executable next, and bundle last (avoid --deep).
    commands: list[list[str | os.PathLike[str]]] = []
    if media_worker.is_file():
        commands.append([*common, media_worker])
    commands.append([*common, executable])
    commands.append([*common, app])
    return commands


def sign_bundle(
    app: Path,
    *,
    identity: str,
    timestamp: bool,
    hardened_runtime: bool,
    entitlements: Path | None = None,
) -> None:
    require_commands(["codesign"])
    if entitlements is None:
        entitlements = build_support_dir() / "entitlements.plist"
        write_entitlements(entitlements)
    for command in codesign_commands(
        app,
        identity=identity,
        timestamp=timestamp,
        hardened_runtime=hardened_runtime,
        entitlements=entitlements,
    ):
        run(command)
    run(["codesign", "--verify", "--deep", "--strict", "--verbose=2", app])
    run(["codesign", "--display", "--verbose=4", app], check=False)


def create_dmg(app: Path, version: str, architecture_label: str) -> Path:
    require_commands(["hdiutil"])
    dmg = DIST_DIR / f"{APP_NAME}-{version}-{architecture_label}.dmg"
    if dmg.exists():
        dmg.unlink()
    with tempfile.TemporaryDirectory(prefix="rudis-dmg-") as directory:
        staging = Path(directory)
        shutil.copytree(app, staging / f"{APP_NAME}.app", symlinks=True)
        applications = staging / "Applications"
        applications.symlink_to("/Applications")
        run(
            [
                "hdiutil",
                "create",
                "-volname",
                APP_NAME,
                "-srcfolder",
                staging,
                "-ov",
                "-format",
                "UDZO",
                dmg,
            ]
        )
    if not dmg.is_file():
        raise BuildError("hdiutil did not create DMG")
    return dmg


def create_notarization_zip(app: Path, version: str, architecture_label: str) -> Path:
    require_commands(["ditto"])
    archive = DIST_DIR / f"{APP_NAME}-{version}-{architecture_label}-notarization.zip"
    if archive.exists():
        archive.unlink()
    run(["ditto", "-c", "-k", "--keepParent", app, archive])
    return archive


def create_update_zip(
    app: Path,
    version: str,
    architecture_label: str,
    *,
    output_dir: Path = DIST_DIR,
) -> Path:
    archive = output_dir / f"{APP_NAME}-{version}-{architecture_label}.zip"
    archive.parent.mkdir(parents=True, exist_ok=True)
    if archive.exists():
        archive.unlink()
    if sys.platform == "darwin":
        require_commands(["ditto"])
        with tempfile.TemporaryDirectory(prefix="rudis-update-zip-") as directory:
            staged_app = Path(directory) / f"{APP_NAME}.app"
            shutil.copytree(app, staged_app, symlinks=True)
            run(["ditto", "-c", "-k", "--keepParent", "--norsrc", staged_app, archive])
    else:
        with zipfile.ZipFile(
            archive, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9
        ) as output:
            for path in sorted(app.rglob("*")):
                if not path.is_file():
                    continue
                rel = path.relative_to(app)
                arcname = f"{APP_NAME}.app/{rel.as_posix()}"
                info = zipfile.ZipInfo(arcname)
                info.compress_type = zipfile.ZIP_DEFLATED
                if rel.parts[:2] == ("Contents", "MacOS") or os.access(path, os.X_OK):
                    mode = 0o755
                else:
                    mode = 0o644
                info.external_attr = (stat.S_IFREG | mode) << 16
                output.writestr(info, path.read_bytes())
    if not archive.is_file():
        raise BuildError(f"failed to create update archive: {archive}")
    if os.name == "posix":
        os.chmod(archive, 0o644)
    return archive


def notarize(
    artifact: Path,
    *,
    profile: str,
    staple_target: Path,
) -> None:
    require_commands(["xcrun"])
    run(
        [
            "xcrun",
            "notarytool",
            "submit",
            artifact,
            "--keychain-profile",
            profile,
            "--wait",
        ]
    )
    run(["xcrun", "stapler", "staple", staple_target])
    run(["xcrun", "stapler", "validate", staple_target])


def verify_gatekeeper(app: Path, *, required: bool) -> None:
    require_commands(["spctl"])
    result = run(
        ["spctl", "--assess", "--type", "execute", "--verbose=4", app],
        check=False,
    )
    if required and result.returncode != 0:
        raise BuildError("Gatekeeper rejected the signed and notarized app bundle")


def artifact_digest(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def package_bundle(
    app: Path,
    *,
    version: str,
    architecture_label: str,
    create_disk_image: bool,
    notary_profile: str | None,
) -> BundleArtifacts:
    upload = None
    dmg = None
    if notary_profile:
        upload = create_notarization_zip(app, version, architecture_label)
        notarize(upload, profile=notary_profile, staple_target=app)
    update_zip = create_update_zip(app, version, architecture_label)
    log(f"Update ZIP SHA-256: {artifact_digest(update_zip)}")
    if create_disk_image:
        dmg = create_dmg(app, version, architecture_label)
        if notary_profile:
            notarize(dmg, profile=notary_profile, staple_target=dmg)
        log(f"DMG SHA-256: {artifact_digest(dmg)}")
    verify_gatekeeper(app, required=notary_profile is not None)
    return BundleArtifacts(
        app=app,
        dmg=dmg,
        notarization_upload=upload,
        update_zip=update_zip,
    )


def self_test() -> None:
    version = cargo_version() if (ROOT / "Cargo.toml").is_file() else "0.1.0"
    if parse_args([]).minimum_system != DEFAULT_MINIMUM_SYSTEM:
        raise BuildError(
            f"default --minimum-system expected {DEFAULT_MINIMUM_SYSTEM}, got {parse_args([]).minimum_system!r}"
        )
    value = info_plist(version, DEFAULT_MINIMUM_SYSTEM)
    required = {
        "CFBundleIdentifier": BUNDLE_ID,
        "CFBundleExecutable": APP_NAME,
        "LSMinimumSystemVersion": DEFAULT_MINIMUM_SYSTEM,
        "NSHighResolutionCapable": True,
        "NSPrincipalClass": "NSApplication",
    }
    for key, expected in required.items():
        if value.get(key) != expected:
            raise BuildError(f"Info.plist self-test failed for {key}")
    for tcc_key in (
        "NSMicrophoneUsageDescription",
        "NSCameraUsageDescription",
        "NSScreenCaptureUsageDescription",
    ):
        tcc_value = value.get(tcc_key)
        if not isinstance(tcc_value, str) or not tcc_value.strip():
            raise BuildError(f"Info.plist self-test missing TCC key {tcc_key}")
    if targets_for_architecture("native", machine="arm64") != [TARGET_ARM64]:
        raise BuildError("native arm64 target selection failed")
    if targets_for_architecture("native", machine="x86_64") != [TARGET_X86_64]:
        raise BuildError("native x86_64 target selection failed")
    if targets_for_architecture("universal") != [TARGET_ARM64, TARGET_X86_64]:
        raise BuildError("Universal 2 target selection failed")
    expected_manifest_map = {
        TARGET_ARM64: "macos-aarch64",
        TARGET_X86_64: "macos-x86_64",
        "universal2": "macos-universal",
    }
    if MACOS_MANIFEST_TARGET_MAP != expected_manifest_map:
        raise BuildError(
            f"MACOS_MANIFEST_TARGET_MAP mismatch: {MACOS_MANIFEST_TARGET_MAP!r}"
        )
    if cargo_test_command(TARGET_ARM64) != [
        "cargo",
        "test",
        "--workspace",
        "--locked",
        "--target",
        TARGET_ARM64,
    ]:
        raise BuildError("macOS test command self-test failed")
    if cargo_build_command(TARGET_ARM64, release=True) != [
        "cargo",
        "build",
        "--locked",
        "-p",
        PACKAGE_NAME,
        "--target",
        TARGET_ARM64,
        "--release",
    ]:
        raise BuildError("release cargo command self-test failed")
    if cargo_media_worker_build_command(TARGET_ARM64, release=True) != [
        "cargo",
        "build",
        "--locked",
        "-p",
        MEDIA_WORKER_PACKAGE_NAME,
        "--bin",
        MEDIA_WORKER_BIN_NAME,
        "--target",
        TARGET_ARM64,
        "--release",
    ]:
        raise BuildError("release media worker cargo command self-test failed")
    if (
        cargo_environment(DEFAULT_MINIMUM_SYSTEM).get("MACOSX_DEPLOYMENT_TARGET")
        != DEFAULT_MINIMUM_SYSTEM
    ):
        raise BuildError("deployment target was not applied to Cargo")
    try:
        validate_minimum_system("latest")
    except BuildError:
        pass
    else:
        raise BuildError("invalid deployment targets must be rejected")

    good_desktop_otool = (
        "rudis-desktop:\n"
        "\t/System/Library/Frameworks/Cocoa.framework/Versions/A/Cocoa\n"
        "\t/usr/lib/libSystem.B.dylib\n"
    )
    good_worker_otool = (
        "Load command 10\n"
        "      cmd LC_BUILD_VERSION\n"
        "  cmdsize 32\n"
        " platform 1\n"
        "    minos 12.3\n"
        "      sdk 14.5\n"
    )
    verify_macos_macho_links(good_desktop_otool, good_worker_otool)
    header_path_desktop_otool = (
        "/tmp/ScreenCaptureKit-build/rudis-desktop:\n"
        "\t/System/Library/Frameworks/Cocoa.framework/Versions/A/Cocoa\n"
    )
    verify_macos_macho_links(header_path_desktop_otool, good_worker_otool)
    try:
        verify_macos_macho_links("", good_worker_otool)
    except BuildError:
        pass
    else:
        raise BuildError("empty desktop otool -L output must be rejected")
    bad_desktop_otool = (
        good_desktop_otool
        + "\t/System/Library/Frameworks/ScreenCaptureKit.framework/Versions/A/ScreenCaptureKit\n"
    )
    try:
        verify_macos_macho_links(bad_desktop_otool, good_worker_otool)
    except BuildError:
        pass
    else:
        raise BuildError("desktop linking ScreenCaptureKit must be rejected")
    bad_worker_otool = good_worker_otool.replace("minos 12.3", "minos 12.0")
    try:
        verify_macos_macho_links(good_desktop_otool, bad_worker_otool)
    except BuildError:
        pass
    else:
        raise BuildError("worker minos < 12.3 must be rejected")
    legacy_good_worker_otool = (
        "Load command 8\n"
        "      cmd LC_VERSION_MIN_MACOSX\n"
        "  cmdsize 16\n"
        "  version 12.3\n"
        "      sdk 14.5\n"
    )
    verify_macos_macho_links(good_desktop_otool, legacy_good_worker_otool)
    legacy_bad_worker_otool = legacy_good_worker_otool.replace(
        "version 12.3", "version 12.0"
    )
    try:
        verify_macos_macho_links(good_desktop_otool, legacy_bad_worker_otool)
    except BuildError:
        pass
    else:
        raise BuildError("worker LC_VERSION_MIN_MACOSX < 12.3 must be rejected")
    try:
        verify_macos_macho_links(good_desktop_otool, "Load command 0\n  cmd LC_SEGMENT_64\n")
    except BuildError:
        pass
    else:
        raise BuildError("worker without minos must be rejected")
    mixed_universal_worker_otool = (
        "rudis-media-worker (architecture arm64):\n"
        + good_worker_otool
        + "rudis-media-worker (architecture x86_64):\n"
        + bad_worker_otool
    )
    try:
        verify_macos_macho_links(good_desktop_otool, mixed_universal_worker_otool)
    except BuildError:
        pass
    else:
        raise BuildError("universal worker with any slice minos < 12.3 must be rejected")

    with tempfile.TemporaryDirectory(prefix="rudis-macos-selftest-") as directory:
        root = Path(directory)
        plist = root / "Info.plist"
        write_info_plist(plist, version, DEFAULT_MINIMUM_SYSTEM)
        with plist.open("rb") as source:
            decoded = plistlib.load(source)
        if decoded["CFBundleShortVersionString"] != version:
            raise BuildError("Info.plist version roundtrip failed")
        if decoded.get("LSMinimumSystemVersion") != DEFAULT_MINIMUM_SYSTEM:
            raise BuildError(
                f"Info.plist LSMinimumSystemVersion roundtrip expected {DEFAULT_MINIMUM_SYSTEM}, got {decoded.get('LSMinimumSystemVersion')!r}"
            )
        for tcc_key in (
            "NSMicrophoneUsageDescription",
            "NSCameraUsageDescription",
            "NSScreenCaptureUsageDescription",
        ):
            tcc_value = decoded.get(tcc_key)
            if not isinstance(tcc_value, str) or not tcc_value.strip():
                raise BuildError(f"Info.plist roundtrip missing TCC key {tcc_key}")
        entitlements = root / "entitlements.plist"
        write_entitlements(entitlements)
        with entitlements.open("rb") as source:
            decoded_entitlements = plistlib.load(source)
        expected_entitlements = {
            "com.apple.security.device.audio-input": True,
            "com.apple.security.device.camera": True,
        }
        if decoded_entitlements != expected_entitlements:
            raise BuildError(
                f"entitlements self-test failed: got {decoded_entitlements!r}"
            )
        fake_app = root / f"{APP_NAME}.app"
        _, macos_dir, _ = bundle_layout(fake_app)
        macos_dir.mkdir(parents=True)
        fake_exe = root / BIN_NAME
        fake_worker = root / MEDIA_WORKER_BIN_NAME
        fake_exe.write_bytes(b"#!/bin/sh\n")
        fake_worker.write_bytes(b"#!/bin/sh\n")
        installed_exe, installed_worker = install_bundle_binaries(
            macos_dir, fake_exe, fake_worker
        )
        if not installed_exe.is_file() or not os.access(installed_exe, os.X_OK):
            raise BuildError("main executable installation self-test failed")
        if (
            installed_worker is None
            or installed_worker.name != MEDIA_WORKER_BIN_NAME
            or not installed_worker.is_file()
            or not os.access(installed_worker, os.X_OK)
        ):
            raise BuildError("media worker bundle installation self-test failed")
        commands = codesign_commands(
            fake_app,
            identity="Developer ID Application: Rudis Test",
            timestamp=True,
            hardened_runtime=True,
            entitlements=entitlements,
        )
        if len(commands) != 3:
            raise BuildError(
                f"expected 3 codesign commands (worker, main, app), got {len(commands)}"
            )
        expected_targets = [installed_worker, installed_exe, fake_app]
        for command, target in zip(commands, expected_targets):
            if command[-1] != target:
                raise BuildError(f"codesign target order self-test failed: {command!r}")
            if "--entitlements" not in command:
                raise BuildError(f"codesign missing --entitlements: {command!r}")
            ent_idx = command.index("--entitlements")
            if ent_idx + 1 >= len(command) or command[ent_idx + 1] != entitlements:
                raise BuildError(f"codesign --entitlements path mismatch: {command!r}")

        abs_target = (root / "custom-target").resolve()
        target_dir_cases = (
            ("unset", {}, ROOT / "target"),
            ("empty", {"CARGO_TARGET_DIR": ""}, ROOT / "target"),
            ("whitespace", {"CARGO_TARGET_DIR": "   \t "}, ROOT / "target"),
            ("relative", {"CARGO_TARGET_DIR": "custom-target"}, ROOT / "custom-target"),
            ("absolute", {"CARGO_TARGET_DIR": str(abs_target)}, abs_target),
        )
        for label, env_case, expected_base in target_dir_cases:
            if build_support_dir(env=env_case) != expected_base / "rudis-macos-resources":
                raise BuildError(f"build_support_dir self-test failed for {label}")
            if (
                target_binary_path(TARGET_ARM64, "release", BIN_NAME, env=env_case)
                != expected_base / TARGET_ARM64 / "release" / BIN_NAME
            ):
                raise BuildError(f"target_binary_path (main) self-test failed for {label}")
            if (
                target_binary_path(
                    TARGET_ARM64, "release", MEDIA_WORKER_BIN_NAME, env=env_case
                )
                != expected_base / TARGET_ARM64 / "release" / MEDIA_WORKER_BIN_NAME
            ):
                raise BuildError(
                    f"target_binary_path (worker) self-test failed for {label}"
                )

        write_info_plist(
            fake_app / "Contents" / "Info.plist", version, DEFAULT_MINIMUM_SYSTEM
        )
        dist_root = root / "dist"
        update_zip = create_update_zip(
            fake_app, version, TARGET_ARM64, output_dir=dist_root
        )
        expected_zip_name = f"{APP_NAME}-{version}-{TARGET_ARM64}.zip"
        if update_zip.name != expected_zip_name or not update_zip.is_file():
            raise BuildError(f"unexpected update ZIP path: {update_zip}")
        with zipfile.ZipFile(update_zip, "r") as zf:
            names = zf.namelist()
            if any(
                name.startswith("__MACOSX/") or "/__MACOSX/" in name for name in names
            ):
                raise BuildError(f"update ZIP must not contain __MACOSX: {names!r}")
            if not names or not all(name.startswith(f"{APP_NAME}.app/") for name in names):
                raise BuildError(
                    f"update ZIP entries must live under {APP_NAME}.app/: {names!r}"
                )
            expected_binaries = (
                f"{APP_NAME}.app/Contents/MacOS/{APP_NAME}",
                f"{APP_NAME}.app/Contents/MacOS/{MEDIA_WORKER_BIN_NAME}",
            )
            for entry in expected_binaries:
                if entry not in names:
                    raise BuildError(f"update ZIP missing binary entry: {entry}")
                entry_mode = (zf.getinfo(entry).external_attr >> 16) & 0o777
                if entry_mode != 0o755:
                    raise BuildError(
                        f"update ZIP binary {entry} mode expected 0o755, got {oct(entry_mode)}"
                    )
        if os.name == "posix":
            zip_mode = stat.S_IMODE(update_zip.stat().st_mode)
            if zip_mode != 0o644:
                raise BuildError(
                    f"update ZIP permissions expected 0o644, got {oct(zip_mode)}"
                )
    build_plan_self_test()
    log("self-test passed")


def parse_args(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--arch",
        choices=["native", "arm64", "x86_64", "universal"],
        default="native",
    )
    parser.add_argument("--debug", action="store_true")
    parser.add_argument("--test", action="store_true")
    parser.add_argument("--tests-only", action="store_true", help="Run tests and stop")
    parser.add_argument("--build-only", action="store_true", help="Build without tests")
    parser.add_argument("--install-targets", action="store_true")
    parser.add_argument("--minimum-system", default=DEFAULT_MINIMUM_SYSTEM)
    parser.add_argument(
        "--sign-identity",
        default="-",
        help="Developer ID Application identity; '-' performs ad-hoc signing",
    )
    parser.add_argument(
        "--no-hardened-runtime",
        action="store_true",
        help="Disable hardened runtime for local diagnostic builds",
    )
    parser.add_argument("--no-dmg", action="store_true")
    parser.add_argument(
        "--notary-profile",
        help="notarytool keychain profile created with store-credentials",
    )
    parser.add_argument("--run", action="store_true")
    parser.add_argument("--menu", action="store_true", help="Force the interactive menu")
    parser.add_argument("--yes", action="store_true", help="Do not ask for final confirmation")
    parser.add_argument("--print-plan", action="store_true", help="Print the plan and exit")
    parser.add_argument("--self-test", action="store_true")
    return parser.parse_args(argv)


def requested_plan(args: argparse.Namespace, raw_argv: Sequence[str]):
    if args.menu and not is_interactive():
        raise BuildError("--menu requires an interactive terminal")
    menu = should_open_menu(raw_argv, force=args.menu)
    if menu:
        plan = interactive_build_plan("macOS", supports_installer=False)
        if plan.build:
            args.arch = str(
                choose(
                    "Target architecture",
                    (
                        MenuChoice("Native", "native", "current Mac"),
                        MenuChoice("Apple Silicon", "arm64"),
                        MenuChoice("Intel", "x86_64"),
                        MenuChoice("Universal 2", "universal", "arm64 + x86_64"),
                    ),
                    default=0,
                )
            )
        if not args.yes:
            print_plan(
                plan,
                platform_lines=(
                    f"Architecture: {args.arch}",
                    f"Minimum macOS: {args.minimum_system}",
                ),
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
        package=not args.no_dmg,
        installer=False,
        run_after_build=args.run,
    )


def main(argv: Sequence[str] | None = None) -> int:
    raw_argv = list(sys.argv[1:] if argv is None else argv)
    if not raw_argv and not is_interactive():
        print(
            "[rudis-macos] No interactive terminal detected. "
            "Run with --help or pass explicit build flags.",
            file=sys.stderr,
        )
        return 2
    args = parse_args(raw_argv)
    if args.self_test:
        self_test()
        return 0
    plan = requested_plan(args, raw_argv)
    minimum_system = validate_minimum_system(args.minimum_system)
    print_plan(
        plan,
        platform_lines=(
            f"Architecture: {args.arch}",
            f"Minimum macOS: {minimum_system}",
        ),
    )
    if args.print_plan:
        return 0
    if sys.platform != "darwin":
        raise BuildError("macOS build must run on macOS; use --self-test elsewhere")

    require_commands(["cargo", "rustup"])
    if not plan.build:
        run_macos_tests(
            install_targets=args.install_targets, minimum_system=minimum_system
        )
        log("tests completed; no build requested")
        return 0

    require_commands(["xcrun", "codesign", "sips", "iconutil", "otool"])
    version = cargo_version()
    executable, architecture_label = build_executable(
        args.arch,
        release=plan.release,
        run_tests=plan.run_tests,
        install_targets=args.install_targets,
        minimum_system=minimum_system,
    )
    media_worker = build_media_worker(
        args.arch,
        release=plan.release,
        install_targets=args.install_targets,
        minimum_system=minimum_system,
    )
    verify_bundle_macho_links(
        executable,
        media_worker,
        minimum_system=minimum_system,
    )
    app = create_bundle(
        executable,
        version=version,
        architecture_label=architecture_label,
        minimum_system=minimum_system,
        media_worker=media_worker,
    )
    hardened_runtime = not args.no_hardened_runtime
    if args.sign_identity == "-" and args.notary_profile:
        raise BuildError("notarization requires a Developer ID Application identity")
    if args.no_hardened_runtime and args.notary_profile:
        raise BuildError("notarization requires the hardened runtime")
    sign_bundle(
        app,
        identity=args.sign_identity,
        timestamp=args.sign_identity != "-",
        hardened_runtime=hardened_runtime,
    )
    artifacts = package_bundle(
        app,
        version=version,
        architecture_label=architecture_label,
        create_disk_image=plan.package,
        notary_profile=args.notary_profile,
    )
    log(f"app bundle: {artifacts.app}")
    if artifacts.update_zip is not None:
        log(f"update archive: {artifacts.update_zip}")
    if artifacts.dmg is not None:
        log(f"disk image: {artifacts.dmg}")
    if plan.run_after_build:
        run(["open", artifacts.app])
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (BuildError, PlanError, subprocess.CalledProcessError, OSError) as error:
        print(f"[rudis-macos] ERROR: {error}", file=sys.stderr)
        raise SystemExit(1)
