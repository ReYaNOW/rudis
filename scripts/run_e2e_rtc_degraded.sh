#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
DIR="${DIR:-$(cd "$SCRIPT_DIR/.." && pwd)}"
TARGET_DIR="${CARGO_TARGET_DIR:-$DIR/target}"
TARGET_DIR="$(mkdir -p "$TARGET_DIR" && cd "$TARGET_DIR" && pwd)"

for tool in unshare ip tc; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "ERROR: required tool '$tool' not found in PATH" >&2
        exit 1
    fi
done

if [[ -n "${LIVEKIT_BIN:-}" ]]; then
    if [[ ! -x "$LIVEKIT_BIN" ]]; then
        echo "ERROR: LIVEKIT_BIN is not executable: $LIVEKIT_BIN" >&2
        exit 1
    fi
elif ! command -v livekit-server >/dev/null 2>&1; then
    echo "ERROR: set LIVEKIT_BIN or install livekit-server in PATH" >&2
    exit 1
fi

PGDATA=""
cleanup() {
    if [[ -n "$PGDATA" ]]; then
        if [[ -x "${PG_CTL_BIN:-}" ]]; then
            "$PG_CTL_BIN" -D "$PGDATA" -m fast stop >/dev/null 2>&1 || true
        fi
        rm -rf "$PGDATA"
    fi
}
trap cleanup EXIT

find_pg_bin() {
    local name="$1"
    if command -v "$name" >/dev/null 2>&1; then
        command -v "$name"
        return 0
    fi
    local candidate
    for candidate in /usr/lib/postgresql/*/bin/"$name"; do
        if [[ -x "$candidate" ]]; then
            echo "$candidate"
            return 0
        fi
    done
    return 1
}

if [[ -z "${DATABASE_URL:-}" ]]; then
    INITDB_BIN="$(find_pg_bin initdb || true)"
    PG_CTL_BIN="$(find_pg_bin pg_ctl || true)"
    CREATEDB_BIN="$(find_pg_bin createdb || true)"
    if [[ -z "$INITDB_BIN" || -z "$PG_CTL_BIN" || -z "$CREATEDB_BIN" ]]; then
        echo "ERROR: DATABASE_URL is unset and PostgreSQL tools (initdb/pg_ctl/createdb) were not found" >&2
        exit 1
    fi

    PGDATA="$(mktemp -d /tmp/rudis-e2e-pg-netem.XXXXXX)"
    "$INITDB_BIN" -D "$PGDATA" -U postgres --auth=trust --no-locale --encoding=UTF8 >/dev/null
    "$PG_CTL_BIN" -D "$PGDATA" -l "$PGDATA/postgres.log" -o "-h '' -k $PGDATA" start >/dev/null
    "$CREATEDB_BIN" -h "$PGDATA" -U postgres rudis_test
    export DATABASE_URL="postgres://postgres@localhost/rudis_test?host=$PGDATA"
else
    case "$DATABASE_URL" in
        *host=/*) ;;
        *127.0.0.1*|*localhost*|*\[::1\]*)
            echo "ERROR: DATABASE_URL uses loopback TCP ($DATABASE_URL), which is unreachable inside unshare -Urn." >&2
            echo "Use a Unix socket DATABASE_URL (e.g. postgres://postgres@localhost/rudis_test?host=/run/postgresql) or unset DATABASE_URL to auto-start a temporary local PostgreSQL." >&2
            exit 1
            ;;
    esac
fi

cargo build --manifest-path "$DIR/Cargo.toml" -p rudis-rtc --bin rudis-media-worker

unset HTTP_PROXY HTTPS_PROXY ALL_PROXY http_proxy https_proxy all_proxy
unset LIVEKIT_URL LIVEKIT_INTERNAL_URL LIVEKIT_API_KEY LIVEKIT_API_SECRET
export NO_PROXY="127.0.0.1,localhost,::1"
export no_proxy="127.0.0.1,localhost,::1"
export RUDIS_MEDIA_WORKER_BIN="${RUDIS_MEDIA_WORKER_BIN:-$TARGET_DIR/debug/rudis-media-worker}"

unshare -Urn bash -euo pipefail -c '
    ip link set lo up
    ip link add dummy0 type dummy
    ip addr add 10.200.0.1/24 dev dummy0
    ip link set dummy0 up
    exec cargo test --manifest-path "$1/Cargo.toml" -p rudis-server --features e2e-rtc --test e2e_rtc_call e2e_rtc_degraded_network_and_recovery -- --ignored --exact --nocapture --test-threads=1
' _ "$DIR"
