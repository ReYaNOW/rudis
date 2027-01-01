#!/usr/bin/env bash
# Manage a persistent local PostgreSQL container for rudis-server DB tests.
set -euo pipefail

CONTAINER="${RUDIS_TEST_DB_CONTAINER:-rudis-test-postgres}"
IMAGE="${RUDIS_TEST_DB_IMAGE:-postgres:17-alpine}"
HOST="${RUDIS_TEST_DB_HOST:-127.0.0.1}"
PORT="${RUDIS_TEST_DB_PORT:-55432}"
USER="${RUDIS_TEST_DB_USER:-rudis}"
PASSWORD="${RUDIS_TEST_DB_PASSWORD:-rudis_test}"
DB_NAME="${RUDIS_TEST_DB_NAME:-rudis_test}"
READY_TIMEOUT="${RUDIS_TEST_DB_READY_TIMEOUT:-30}"

die() {
    echo "test_db.sh: ERROR: $*" >&2
    exit 1
}

require_docker() {
    command -v docker >/dev/null 2>&1 || die "docker not found in PATH"
}

db_url() {
    printf 'postgres://%s:%s@%s:%s/%s\n' "$USER" "$PASSWORD" "$HOST" "$PORT" "$DB_NAME"
}

container_exists() {
    docker container inspect "$CONTAINER" >/dev/null 2>&1
}

container_running() {
    [[ "$(docker inspect -f '{{.State.Running}}' "$CONTAINER" 2>/dev/null || true)" == "true" ]]
}

cmd_is_ready() {
    if command -v docker >/dev/null 2>&1 && container_exists && container_running; then
        docker exec "$CONTAINER" pg_isready -U "$USER" -d "$DB_NAME" >/dev/null 2>&1
        return $?
    fi

    if command -v pg_isready >/dev/null 2>&1; then
        pg_isready -h "$HOST" -p "$PORT" -U "$USER" -d "$DB_NAME" -t 1 -q
        return $?
    fi

    if command -v python3 >/dev/null 2>&1; then
        python3 - "$HOST" "$PORT" <<'PY'
import socket
import sys

host = sys.argv[1]
port = int(sys.argv[2])
try:
    with socket.create_connection((host, port), timeout=1.0):
        sys.exit(0)
except OSError:
    sys.exit(1)
PY
        return $?
    fi

    return 1
}

cmd_clean() {
    local force=0
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --force)
                force=1
                shift
                ;;
            *)
                die "unknown clean option: $1 (supported: --force)"
                ;;
        esac
    done

    require_docker
    container_running || die "container '${CONTAINER}' is not running"

    local query drop_suffix dbs db dropped=0
    if (( force )); then
        query="SELECT d.datname FROM pg_database d WHERE starts_with(d.datname, '_sqlx_test_') ORDER BY d.datname;"
        drop_suffix=" WITH (FORCE)"
    else
        query="SELECT d.datname FROM pg_database d WHERE starts_with(d.datname, '_sqlx_test_') AND NOT EXISTS (SELECT 1 FROM pg_stat_activity a WHERE a.datname = d.datname) ORDER BY d.datname;"
        drop_suffix=""
    fi

    dbs="$(docker exec -e "PGPASSWORD=${PASSWORD}" "$CONTAINER" \
        psql -U "$USER" -d "$DB_NAME" -Atc "$query")"

    while IFS= read -r db; do
        [[ -n "$db" ]] || continue
        if [[ ! "$db" =~ ^[a-zA-Z0-9_]+$ ]]; then
            echo "test_db.sh: WARNING: skipping unsafe database name '${db}'" >&2
            continue
        fi
        if (( force )); then
            docker exec -e "PGPASSWORD=${PASSWORD}" "$CONTAINER" \
                psql -U "$USER" -d "$DB_NAME" -v ON_ERROR_STOP=1 -q \
                -c "DROP DATABASE IF EXISTS \"${db}\"${drop_suffix};"
            dropped=$((dropped + 1))
        else
            if docker exec -e "PGPASSWORD=${PASSWORD}" "$CONTAINER" \
                psql -U "$USER" -d "$DB_NAME" -v ON_ERROR_STOP=1 -q \
                -c "DROP DATABASE IF EXISTS \"${db}\";" >/dev/null 2>&1; then
                dropped=$((dropped + 1))
            else
                echo "test_db.sh: WARNING: skipping active database '${db}'" >&2
            fi
        fi
    done <<< "$dbs"

    echo "Dropped ${dropped} _sqlx_test_* database(s)"
}

cmd_up() {
    require_docker

    if container_exists; then
        if ! container_running; then
            echo "Starting existing container '${CONTAINER}'..." >&2
            docker start "$CONTAINER" >/dev/null
        fi
    else
        echo "Creating container '${CONTAINER}' (${IMAGE} on ${HOST}:${PORT})..." >&2
        docker run -d \
            --name "$CONTAINER" \
            --restart unless-stopped \
            --cpu-shares 64 \
            --tmpfs /var/lib/postgresql/data:rw,noexec,nosuid,size=1g \
            -p "${HOST}:${PORT}:5432" \
            -e "POSTGRES_USER=${USER}" \
            -e "POSTGRES_PASSWORD=${PASSWORD}" \
            -e "POSTGRES_DB=${DB_NAME}" \
            -e "POSTGRES_HOST_AUTH_METHOD=scram-sha-256" \
            "$IMAGE" \
            postgres \
            -c fsync=off \
            -c synchronous_commit=off \
            -c full_page_writes=off \
            -c max_connections=200 >/dev/null
    fi

    local deadline=$((SECONDS + READY_TIMEOUT))
    while true; do
        if docker exec "$CONTAINER" pg_isready -U "$USER" -d "$DB_NAME" >/dev/null 2>&1; then
            break
        fi
        if (( SECONDS >= deadline )); then
            die "PostgreSQL in '${CONTAINER}' did not become ready within ${READY_TIMEOUT}s"
        fi
        sleep 0.5
    done

    cmd_clean >&2
    db_url
}

cmd_down() {
    require_docker
    if container_exists; then
        docker rm -f "$CONTAINER" >/dev/null
        echo "Removed container '${CONTAINER}'"
    else
        echo "Container '${CONTAINER}' does not exist"
    fi
}

cmd_status() {
    require_docker
    local state="not-created"
    local ready="not-ready"
    local orphan_count="n/a"

    if container_exists; then
        state="$(docker inspect -f '{{.State.Status}}' "$CONTAINER" 2>/dev/null || echo "unknown")"
        if [[ "$state" == "running" ]]; then
            if docker exec "$CONTAINER" pg_isready -U "$USER" -d "$DB_NAME" >/dev/null 2>&1; then
                ready="ready"
                orphan_count="$(docker exec -e "PGPASSWORD=${PASSWORD}" "$CONTAINER" \
                    psql -U "$USER" -d "$DB_NAME" -Atc \
                    "SELECT count(*) FROM pg_database WHERE starts_with(datname, '_sqlx_test_');" 2>/dev/null || echo "error")"
            fi
        fi
    fi

    echo "container: ${CONTAINER} (${state})"
    echo "pg_isready: ${ready}"
    echo "sqlx_test_dbs: ${orphan_count}"
    echo "url: $(db_url)"
}

usage() {
    cat >&2 <<'EOF'
Usage: scripts/test_db.sh <up|down|status|clean [--force]|url|is-ready>
EOF
}

main() {
    local subcmd="${1:-}"
    case "$subcmd" in
        up)
            cmd_up
            ;;
        down)
            cmd_down
            ;;
        status)
            cmd_status
            ;;
        clean)
            shift
            cmd_clean "$@"
            ;;
        url)
            db_url
            ;;
        is-ready)
            cmd_is_ready
            ;;
        -h|--help)
            usage
            ;;
        *)
            usage
            exit 2
            ;;
    esac
}

main "$@"
