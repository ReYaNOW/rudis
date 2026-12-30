#!/usr/bin/env bash
# Option O3: Backup script for Rudis PostgreSQL database and attachments volume,
# designed for integration with homesrv pg-backup / systemd timer / cron.
set -euo pipefail

umask 077

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
COMPOSE_DIR="${COMPOSE_DIR:-${SCRIPT_DIR}}"
COMPOSE_FILE="${COMPOSE_FILE:-${COMPOSE_DIR}/docker-compose.yml}"

BACKUP_ROOT="${BACKUP_ROOT:-/var/backups/rudis}"
POSTGRES_DB="${POSTGRES_DB:-rudis}"
POSTGRES_USER="${POSTGRES_USER:-rudis}"
RETENTION_DAYS="${RETENTION_DAYS:-14}"
ATTACHMENTS_SOURCE="${ATTACHMENTS_SOURCE:-}"

die() {
    echo "backup-rudis: ERROR: $*" >&2
    exit 1
}

[[ "$RETENTION_DAYS" =~ ^[0-9]+$ ]] || die "RETENTION_DAYS must be a non-negative integer: ${RETENTION_DAYS}"
command -v docker >/dev/null 2>&1 || die "docker not found in PATH"
command -v rsync >/dev/null 2>&1 || die "rsync not found in PATH"

PG_BACKUP_DIR="${BACKUP_ROOT}/postgres"
ATT_BACKUP_DIR="${BACKUP_ROOT}/attachments"
mkdir -p -- "$PG_BACKUP_DIR" "$ATT_BACKUP_DIR"

timestamp="$(date -u +%Y%m%dT%H%M%SZ)"
final_dump="${PG_BACKUP_DIR}/rudis-${timestamp}.dump"
tmp_dump="$(mktemp "${PG_BACKUP_DIR}/.rudis-${timestamp}.dump.XXXXXX")"

cleanup() {
    rm -f -- "${tmp_dump:-}"
}
trap cleanup EXIT

echo "backup-rudis: dumping PostgreSQL database '${POSTGRES_DB}'"
docker compose -f "$COMPOSE_FILE" exec -T postgres \
    pg_dump -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Fc > "$tmp_dump"

[[ -s "$tmp_dump" ]] || die "pg_dump produced an empty archive"

chmod 0600 "$tmp_dump"
mv -f -- "$tmp_dump" "$final_dump"
tmp_dump=""
echo "backup-rudis: wrote ${final_dump}"

if [[ -z "$ATTACHMENTS_SOURCE" ]]; then
    server_cid="$(docker compose -f "$COMPOSE_FILE" ps -q rudis-server)"
    [[ -n "$server_cid" ]] || die "rudis-server container not found; set ATTACHMENTS_SOURCE explicitly"
    ATTACHMENTS_SOURCE="$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/var/lib/rudis/attachments"}}{{.Source}}{{end}}{{end}}' "$server_cid")"
fi

[[ -n "$ATTACHMENTS_SOURCE" && -d "$ATTACHMENTS_SOURCE" ]] || die "attachments directory not found: ${ATTACHMENTS_SOURCE}"

echo "backup-rudis: syncing attachments from ${ATTACHMENTS_SOURCE}"
rsync -a --delete -- "${ATTACHMENTS_SOURCE}/" "${ATT_BACKUP_DIR}/"

if (( RETENTION_DAYS > 0 )); then
    find "$PG_BACKUP_DIR" -maxdepth 1 -type f -name 'rudis-*.dump' -mtime "+${RETENTION_DAYS}" -delete
fi

echo "backup-rudis: completed successfully"
