#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"

MODE="full"

usage() {
    cat <<'EOF'
Usage: android/build.sh [--check-env | --rust-only | --help]

Modes:
  (default)     Build librudis_android.so (arm64-v8a, 16 KB page size),
                run ./gradlew :app:assembleRelease, and verify 16 KB ELF + ZIP alignment.
  --check-env   Validate Android SDK, NDK, readelf, zipalign, Rust target, Java, and Gradle wrapper.
  --rust-only   Build and copy librudis_android.so and verify its 16 KB ELF alignment.
EOF
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --check-env)
            MODE="check-env"
            shift
            ;;
        --rust-only)
            MODE="rust-only"
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "ERROR: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

die() {
    echo "ERROR: $*" >&2
    exit 1
}

detect_android_sdk() {
    local candidate
    for candidate in \
        "${ANDROID_HOME:-}" \
        "${ANDROID_SDK_ROOT:-}" \
        "/opt/android-sdk" \
        "${HOME:-}/Android/Sdk"; do
        if [[ -n "$candidate" && -d "$candidate" ]]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    done
    return 1
}

detect_android_ndk() {
    local sdk="$1"
    if [[ -d "$sdk/ndk/28.2.13676358" ]]; then
        printf '%s\n' "$sdk/ndk/28.2.13676358"
        return 0
    fi
    if [[ -d "$sdk/ndk" ]]; then
        local newest
        newest="$(find "$sdk/ndk" -mindepth 1 -maxdepth 1 -type d | sort -V | tail -n 1 || true)"
        if [[ -n "$newest" && -d "$newest" ]]; then
            printf '%s\n' "$newest"
            return 0
        fi
    fi
    return 1
}

detect_llvm_bin() {
    local ndk="$1"
    local host_tag
    for host_tag in linux-x86_64 darwin-arm64 darwin-x86_64; do
        if [[ -d "$ndk/toolchains/llvm/prebuilt/$host_tag/bin" ]]; then
            printf '%s\n' "$ndk/toolchains/llvm/prebuilt/$host_tag/bin"
            return 0
        fi
    done
    return 1
}

detect_zipalign() {
    local sdk="$1"
    if [[ -x "$sdk/build-tools/35.0.0/zipalign" ]]; then
        printf '%s\n' "$sdk/build-tools/35.0.0/zipalign"
        return 0
    fi
    if [[ -d "$sdk/build-tools" ]]; then
        local newest
        newest="$(find "$sdk/build-tools" -mindepth 2 -maxdepth 2 -name zipalign -perm -u+x 2>/dev/null | sort -V | tail -n 1 || true)"
        if [[ -n "$newest" && -x "$newest" ]]; then
            printf '%s\n' "$newest"
            return 0
        fi
    fi
    if command -v zipalign >/dev/null 2>&1; then
        command -v zipalign
        return 0
    fi
    return 1
}

detect_readelf() {
    local llvm_bin="$1"
    if command -v readelf >/dev/null 2>&1; then
        command -v readelf
        return 0
    fi
    if [[ -x "$llvm_bin/llvm-readelf" ]]; then
        printf '%s\n' "$llvm_bin/llvm-readelf"
        return 0
    fi
    return 1
}

# Strip any host mold linker flag (incompatible with Android NDK clang/lld)
# and ensure 16 KB ELF max-page-size is passed.
build_android_rustflags() {
    local raw="${RUSTFLAGS:-}"
    local -a tokens=()
    local -a filtered=()
    local i=0

    if [[ -n "$raw" ]]; then
        # shellcheck disable=SC2206
        tokens=($raw)
    fi

    while [[ $i -lt ${#tokens[@]} ]]; do
        local tok="${tokens[$i]}"
        if [[ "$tok" == "-C" && $((i + 1)) -lt ${#tokens[@]} ]]; then
            local next="${tokens[$((i + 1))]}"
            if [[ "$next" == *"fuse-ld=mold"* ]]; then
                i=$((i + 2))
                continue
            fi
        fi
        if [[ "$tok" == *"fuse-ld=mold"* ]]; then
            i=$((i + 1))
            continue
        fi
        filtered+=("$tok")
        i=$((i + 1))
    done

    local joined=""
    if [[ ${#filtered[@]} -gt 0 ]]; then
        joined="${filtered[*]}"
    fi

    if [[ "$joined" != *"max-page-size=16384"* ]]; then
        if [[ -n "$joined" ]]; then
            joined="$joined -C link-arg=-Wl,-z,max-page-size=16384"
        else
            joined="-C link-arg=-Wl,-z,max-page-size=16384"
        fi
    fi

    printf '%s\n' "$joined"
}

check_so_alignment() {
    local so_path="$1"
    [[ -f "$so_path" ]] || die "Shared library not found: $so_path"

    local load_lines
    load_lines="$("$READELF" -lW "$so_path" | awk '$1 == "LOAD" { print $0 }')"
    [[ -n "$load_lines" ]] || die "No LOAD program headers found in $so_path"

    local line align_str align_dec
    while IFS= read -r line; do
        [[ -z "$line" ]] && continue
        align_str="$(awk '{ print $NF }' <<<"$line")"
        if [[ ! "$align_str" =~ ^0x[0-9a-fA-F]+$ ]]; then
            die "Unexpected LOAD alignment token '$align_str' in $so_path (line: $line)"
        fi
        align_dec=$((align_str))
        if (( align_dec < 16384 || align_dec % 16384 != 0 )); then
            die "16 KB ELF alignment check FAILED for $so_path: LOAD segment has Align=$align_str (expected >= 0x4000 and multiple of 0x4000)"
        fi
    done <<<"$load_lines"

    echo "OK: 16 KB ELF alignment verified for $so_path"
}

run_cargo_build() {
    local -a cargo_cmd=(
        cargo build
        --release
        --target aarch64-linux-android
        -p rudis-android
        --manifest-path "$REPO_ROOT/Cargo.toml"
    )

    local jobs="${CARGO_BUILD_JOBS:-4}"
    local threads="${RUST_TEST_THREADS:-4}"
    local lock_file="${CARGO_LOCK_FILE:-/tmp/rudis-cargo-build.lock}"
    local -a nice_prefix=(nice -n 19)
    if command -v ionice >/dev/null 2>&1; then
        nice_prefix+=(ionice -c 3)
    fi

    if [[ -n "${CI:-}" ]]; then
        "${cargo_cmd[@]}"
    elif [[ "${RUDIS_CARGO_LOCKED:-}" == "1" ]]; then
        env CARGO_BUILD_JOBS="$jobs" RUST_TEST_THREADS="$threads" "${nice_prefix[@]}" "${cargo_cmd[@]}"
    elif command -v flock >/dev/null 2>&1; then
        flock "$lock_file" env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS="$jobs" RUST_TEST_THREADS="$threads" "${nice_prefix[@]}" "${cargo_cmd[@]}"
    else
        env CARGO_BUILD_JOBS="$jobs" RUST_TEST_THREADS="$threads" "${nice_prefix[@]}" "${cargo_cmd[@]}"
    fi
}

ANDROID_SDK="$(detect_android_sdk)" || die "Android SDK not found (checked ANDROID_HOME, ANDROID_SDK_ROOT, /opt/android-sdk, \$HOME/Android/Sdk)"
export ANDROID_HOME="$ANDROID_SDK"
export ANDROID_SDK_ROOT="$ANDROID_SDK"

NDK_DIR="$(detect_android_ndk "$ANDROID_SDK")" || die "Android NDK not found under $ANDROID_SDK/ndk"
LLVM_BIN="$(detect_llvm_bin "$NDK_DIR")" || die "NDK LLVM toolchain not found under $NDK_DIR/toolchains/llvm/prebuilt"

LINKER="$LLVM_BIN/aarch64-linux-android30-clang"
CXX_BIN="$LLVM_BIN/aarch64-linux-android30-clang++"
AR_BIN="$LLVM_BIN/llvm-ar"
[[ -x "$LINKER" ]] || die "Android clang linker not executable: $LINKER"
[[ -x "$CXX_BIN" ]] || die "Android clang++ compiler not executable: $CXX_BIN"
[[ -x "$AR_BIN" ]] || die "Android llvm-ar not executable: $AR_BIN"

READELF="$(detect_readelf "$LLVM_BIN")" || die "readelf (or llvm-readelf) not found"
ZIPALIGN="$(detect_zipalign "$ANDROID_SDK")" || die "zipalign not found in $ANDROID_SDK/build-tools or PATH"

command -v cargo >/dev/null 2>&1 || die "cargo not found in PATH"
command -v rustup >/dev/null 2>&1 || die "rustup not found in PATH"
if ! rustup target list --installed | grep -qx 'aarch64-linux-android'; then
    die "Rust target aarch64-linux-android is not installed (run: rustup target add aarch64-linux-android)"
fi

FONT_SRC="$REPO_ROOT/crates/rudis-text/fonts/Inter-Regular.otf"
[[ -f "$FONT_SRC" ]] || die "Bundled font not found: $FONT_SRC"

if [[ "$MODE" == "check-env" ]]; then
    [[ -x "$SCRIPT_DIR/gradlew" ]] || die "Gradle wrapper is missing or not executable: $SCRIPT_DIR/gradlew"
    [[ -f "$SCRIPT_DIR/gradle/wrapper/gradle-wrapper.jar" ]] || die "Missing $SCRIPT_DIR/gradle/wrapper/gradle-wrapper.jar"
    [[ -f "$SCRIPT_DIR/gradle/wrapper/gradle-wrapper.properties" ]] || die "Missing $SCRIPT_DIR/gradle/wrapper/gradle-wrapper.properties"
    command -v java >/dev/null 2>&1 || die "java not found in PATH"

    echo "ANDROID_SDK:    $ANDROID_SDK"
    echo "NDK_DIR:        $NDK_DIR"
    echo "LINKER:         $LINKER"
    echo "AR:             $AR_BIN"
    echo "READELF:        $READELF"
    echo "ZIPALIGN:       $ZIPALIGN"
    echo "CARGO:          $(cargo --version)"
    echo "RUST_TARGET:    aarch64-linux-android (installed)"
    echo "FONT:           $FONT_SRC"
    echo "JAVA:           $(java -version 2>&1 | head -n 1)"
    echo "GRADLE_WRAPPER: $SCRIPT_DIR/gradlew ($(grep '^distributionUrl=' "$SCRIPT_DIR/gradle/wrapper/gradle-wrapper.properties"))"
    echo "OK: Android build environment check passed."
    exit 0
fi

ANDROID_RUSTFLAGS="$(build_android_rustflags)"
export CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER="$LINKER"
export CC_aarch64_linux_android="$LINKER"
export CXX_aarch64_linux_android="$CXX_BIN"
export AR_aarch64_linux_android="$AR_BIN"
export RUSTFLAGS="$ANDROID_RUSTFLAGS"

echo "Building rudis-android (aarch64-linux-android, release)..."
run_cargo_build

SO_SRC="$REPO_ROOT/target/aarch64-linux-android/release/librudis_android.so"
SO_DST_DIR="$SCRIPT_DIR/app/src/main/jniLibs/arm64-v8a"
SO_DST="$SO_DST_DIR/librudis_android.so"
[[ -f "$SO_SRC" ]] || die "Expected built library not found: $SO_SRC"

mkdir -p "$SO_DST_DIR"
cp -f "$SO_SRC" "$SO_DST"

check_so_alignment "$SO_DST"
SO_SIZE="$(stat -c '%s' "$SO_DST" 2>/dev/null || wc -c <"$SO_DST")"
echo "librudis_android.so: ${SO_SIZE} bytes ($(ls -lh "$SO_DST" | awk '{print $5}'))"

if [[ "$MODE" == "rust-only" ]]; then
    echo "OK: --rust-only build complete."
    exit 0
fi

[[ -x "$SCRIPT_DIR/gradlew" ]] || die "Gradle wrapper is missing or not executable: $SCRIPT_DIR/gradlew"
command -v unzip >/dev/null 2>&1 || die "unzip not found in PATH (required to inspect .so files in APK)"

echo "Building release APK via Gradle..."
(cd "$SCRIPT_DIR" && ./gradlew :app:assembleRelease)

APK_PATH="$SCRIPT_DIR/app/build/outputs/apk/release/app-release.apk"
[[ -f "$APK_PATH" ]] || die "Expected release APK not found: $APK_PATH"

APK_SIZE="$(stat -c '%s' "$APK_PATH" 2>/dev/null || wc -c <"$APK_PATH")"
echo "APK: $APK_PATH (${APK_SIZE} bytes, $(ls -lh "$APK_PATH" | awk '{print $5}'))"
echo "Native libraries in APK:"
unzip -l "$APK_PATH" 'lib/*/*.so'

TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

unzip -q -o "$APK_PATH" 'lib/*/*.so' -d "$TMP_DIR"
SO_COUNT=0
while IFS= read -r -d '' extracted_so; do
    SO_COUNT=$((SO_COUNT + 1))
    check_so_alignment "$extracted_so"
done < <(find "$TMP_DIR/lib" -type f -name '*.so' -print0 2>/dev/null)

if (( SO_COUNT == 0 )); then
    die "No .so libraries found inside $APK_PATH"
fi

echo "Verifying 16 KB ZIP alignment with zipalign..."
"$ZIPALIGN" -c -P 16 -v 4 "$APK_PATH" >/dev/null || die "zipalign 16 KB alignment check FAILED for $APK_PATH"
echo "OK: zipalign -c -P 16 -v 4 passed for $APK_PATH ($SO_COUNT .so files verified)."
