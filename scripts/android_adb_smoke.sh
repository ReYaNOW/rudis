#!/usr/bin/env bash
# Repeatable ADB smoke, screenshot, RAM, and lifecycle check for Rudis Android APK.
# Usage: scripts/android_adb_smoke.sh [--install <apk_path>] [--out-dir <dir>] [--skip-bg]
set -euo pipefail

PKG="dev.rudis.app"
ACTIVITY="dev.rudis.app/.MainActivity"
APK_PATH=""
OUT_DIR="/tmp/rudis-phone-ui"
SKIP_BG=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --install)
      APK_PATH="${2:?missing apk path}"
      shift 2
      ;;
    --out-dir)
      OUT_DIR="${2:?missing out dir}"
      shift 2
      ;;
    --skip-bg)
      SKIP_BG=1
      shift
      ;;
    -h|--help)
      echo "Usage: $0 [--install <apk_path>] [--out-dir <dir>] [--skip-bg]"
      exit 0
      ;;
    *)
      echo "Unknown arg: $1" >&2
      exit 2
      ;;
  esac
done

mkdir -p "$OUT_DIR"

echo "=== Device ==="
adb devices -l
adb shell "getprop ro.product.model; getprop ro.build.version.release; getprop ro.build.version.sdk; getprop ro.product.cpu.abi; wm size; wm density"

if [[ -n "$APK_PATH" ]]; then
  echo "=== Install APK ==="
  adb install -r "$APK_PATH"
fi

# Capture device wall-clock timestamp so we filter logcat without destructive `logcat -c`.
START_TS="$(adb shell "date '+%m-%d %H:%M:%S.000'" | tr -d '\r\n')"
echo "=== Launch (since $START_TS) ==="
adb shell am force-stop "$PKG" || true
adb shell am start -W -n "$ACTIVITY"
sleep 2

PID="$(adb shell pidof "$PKG" | tr -d '\r\n' || true)"
echo "PID: ${PID:-NOT_RUNNING}"
if [[ -z "$PID" ]]; then
  echo "ERROR: $PKG is not running after launch" >&2
  adb logcat -d -T "$START_TS" -v brief | grep -iE "rudis|AndroidRuntime|FATAL|SIGSEGV|JNI|EGL|LiveKit" | tail -n 60 || true
  exit 1
fi

adb exec-out screencap -p > "$OUT_DIR/01-launch.png"
echo "Saved: $OUT_DIR/01-launch.png"

echo "=== Idle RAM (after launch) ==="
adb shell dumpsys meminfo "$PKG" | head -n 45

echo "=== Idle gfxinfo (framestats summary) ==="
adb shell dumpsys gfxinfo "$PKG" | head -n 30

if [[ "$SKIP_BG" -eq 0 ]]; then
  echo "=== Background suspend -> Foreground GpuLost recovery ==="
  adb shell input keyevent KEYCODE_HOME
  sleep 2
  adb shell am start -W -n "$ACTIVITY"
  sleep 1
  PID_AFTER="$(adb shell pidof "$PKG" | tr -d '\r\n' || true)"
  echo "PID after resume: ${PID_AFTER:-NOT_RUNNING}"
  if [[ -z "$PID_AFTER" ]]; then
    echo "ERROR: $PKG died during background/resume cycle" >&2
    exit 1
  fi
  adb exec-out screencap -p > "$OUT_DIR/02-after-resume.png"
  echo "Saved: $OUT_DIR/02-after-resume.png"
fi

echo "=== Filtered logcat (since $START_TS) ==="
adb logcat -d -T "$START_TS" -v brief | grep -iE "rudis|AndroidRuntime|FATAL|SIGSEGV|JNI|EGL|LiveKit|System\.err" | tail -n 80 || true

echo "=== ADB_SMOKE_OK ==="
