#!/usr/bin/env bash
# Option O3: Backup script for Rudis PostgreSQL database and attachments volume,
# designed for integration with homesrv pg-backup / systemd timer / cron.
set -euo pipefail

umask 077

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
COMPOSE_DIR="${COMPOSE_DIR:-${SCRIPT_DIR}}"
COMPOSE_FILE="${COMPOSE_FILE:-${COMPOSE_DIR}/docker-compose.yml}"
ENV_FILE="${ENV_FILE:-${COMPOSE_DIR}/.env}"

read_dotenv_var() {
    local key="$1"
    local line val found=0 result=""
    [[ -r "$ENV_FILE" ]] || return 1
    while IFS= read -r line || [[ -n "$line" ]]; do
        line="${line%$'\r'}"
        [[ "$line" =~ ^[[:space:]]*(export[[:space:]]+)?${key}= ]] || continue
        val="${line#*=}"
        if [[ "$val" =~ ^\"(.*)\"$ ]]; then
            val="${BASH_REMATCH[1]}"
        elif [[ "$val" =~ ^\'(.*)\'$ ]]; then
            val="${BASH_REMATCH[1]}"
        fi
        result="$val"
        found=1
    done < "$ENV_FILE"
    (( found )) && printf '%s\n' "$result"
}

BACKUP_ROOT="${BACKUP_ROOT:-/var/backups/rudis}"
if [[ -z "${POSTGRES_DB:-}" ]]; then
    POSTGRES_DB="$(read_dotenv_var POSTGRES_DB || true)"
fi
if [[ -z "${POSTGRES_USER:-}" ]]; then
    POSTGRES_USER="$(read_dotenv_var POSTGRES_USER || true)"
fi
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
LATEST_ATT_LINK="${ATT_BACKUP_DIR}/attachments-latest"
mkdir -p -- "$PG_BACKUP_DIR" "$ATT_BACKUP_DIR"

STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
final_dump="${PG_BACKUP_DIR}/rudis-${STAMP}.dump"
tmp_dump="$(mktemp "${PG_BACKUP_DIR}/.rudis-${STAMP}.dump.XXXXXX")"
tmp_att_dir=""

cleanup() {
    rm -f -- "${tmp_dump:-}"
    if [[ -n "${tmp_att_dir:-}" ]]; then
        rm -rf -- "$tmp_att_dir"
    fi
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
    server_cid="$(docker compose -f "$COMPOSE_FILE" ps -a -q rudis-server)"
    [[ -n "$server_cid" ]] || die "rudis-server container not found; set ATTACHMENTS_SOURCE explicitly"
    ATTACHMENTS_SOURCE="$(docker inspect -f '{{range .Mounts}}{{if eq .Destination "/var/lib/rudis/attachments"}}{{.Source}}{{end}}{{end}}' "$server_cid")"
fi

[[ -n "$ATTACHMENTS_SOURCE" && -d "$ATTACHMENTS_SOURCE" ]] || die "attachments directory not found: ${ATTACHMENTS_SOURCE}"

final_att_dir="${ATT_BACKUP_DIR}/attachments-${STAMP}"
tmp_att_dir="$(mktemp -d "${ATT_BACKUP_DIR}/.attachments-${STAMP}.XXXXXX")"
rsync_args=(-a)
if [[ -L "$LATEST_ATT_LINK" && -d "$LATEST_ATT_LINK" ]]; then
    link_dest_dir="$(cd -- "$LATEST_ATT_LINK" && pwd)"
    rsync_args+=(--link-dest="$link_dest_dir")
fi

echo "backup-rudis: syncing attachments from ${ATTACHMENTS_SOURCE} to ${final_att_dir}"
rsync_rc=0
rsync "${rsync_args[@]}" -- "${ATTACHMENTS_SOURCE}/" "${tmp_att_dir}/" || rsync_rc=$?
if (( rsync_rc != 0 && rsync_rc != 24 )); then
    die "rsync failed with exit code ${rsync_rc}"
elif (( rsync_rc == 24 )); then
    echo "backup-rudis: WARNING: rsync reported vanished files (exit 24); continuing" >&2
fi

touch -- "$tmp_att_dir"
mv -- "$tmp_att_dir" "$final_att_dir"
tmp_att_dir=""
ln -sfn -- "attachments-${STAMP}" "$LATEST_ATT_LINK"
echo "backup-rudis: wrote ${final_att_dir} (updated ${LATEST_ATT_LINK})"

retention_days=$((10#$RETENTION_DAYS))
if (( retention_days > 0 )); then
    find "$PG_BACKUP_DIR" -maxdepth 1 -type f -name 'rudis-*.dump' -mtime "+${retention_days}" -delete
    find "$ATT_BACKUP_DIR" -maxdepth 1 -mindepth 1 -type d -name 'attachments-*' -mtime "+${retention_days}" -exec rm -rf -- {} +
fi

echo "backup-rudis: completed successfully"
