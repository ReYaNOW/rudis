#!/usr/bin/env bash
# Deploy hook for Incus host (10.10.10.16): atomically syncs TLS certificates
# for <chat-domain> (OpenResty) and turn.<domain> (LiveKit) and reloads/restarts
# each service only when its certificate or key SHA-256 hash changes.
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
COMPOSE_DIR="${COMPOSE_DIR:-${SCRIPT_DIR}}"
COMPOSE_FILE="${COMPOSE_FILE:-${COMPOSE_DIR}/docker-compose.yml}"

LETSENCRYPT_LIVE_DIR="${LETSENCRYPT_LIVE_DIR:-/etc/letsencrypt/live}"
CHAT_DOMAIN="${CHAT_DOMAIN:-}"
TURN_DOMAIN="${TURN_DOMAIN:-}"

CHAT_CERT_SRC="${CHAT_CERT_SRC:-${CHAT_DOMAIN:+${LETSENCRYPT_LIVE_DIR}/${CHAT_DOMAIN}/fullchain.pem}}"
CHAT_KEY_SRC="${CHAT_KEY_SRC:-${CHAT_DOMAIN:+${LETSENCRYPT_LIVE_DIR}/${CHAT_DOMAIN}/privkey.pem}}"
TURN_CERT_SRC="${TURN_CERT_SRC:-${TURN_DOMAIN:+${LETSENCRYPT_LIVE_DIR}/${TURN_DOMAIN}/fullchain.pem}}"
TURN_KEY_SRC="${TURN_KEY_SRC:-${TURN_DOMAIN:+${LETSENCRYPT_LIVE_DIR}/${TURN_DOMAIN}/privkey.pem}}"

CHAT_DEST_DIR="${CHAT_DEST_DIR:-${COMPOSE_DIR}/certs/chat}"
TURN_DEST_DIR="${TURN_DEST_DIR:-${COMPOSE_DIR}/certs/turn}"

die() {
    echo "sync-turn-cert: ERROR: $*" >&2
    exit 1
}

validate_source_file() {
    local label="$1"
    local path="$2"
    [[ -n "$path" ]] || die "missing path for ${label} (set CHAT_DOMAIN/TURN_DOMAIN or explicit *_SRC)"
    [[ -f "$path" && -r "$path" && -s "$path" ]] || die "${label} is missing, unreadable, or empty: ${path}"
}

sha256_of() {
    sha256sum -- "$1" | awk '{print $1}'
}

# Copies $1 to $2 with permissions $3 atomically if content differs.
# Returns 0 when updated, 1 when unchanged.
install_if_changed() {
    local src="$1"
    local dst="$2"
    local mode="$3"
    local src_hash dst_hash tmp

    src_hash="$(sha256_of "$src")"
    if [[ -f "$dst" ]]; then
        dst_hash="$(sha256_of "$dst")"
        if [[ "$src_hash" == "$dst_hash" ]]; then
            return 1
        fi
    fi

    tmp="$(mktemp "${dst}.tmp.XXXXXX")"
    if ! { cp --dereference -- "$src" "$tmp" && chmod "$mode" "$tmp" && mv -f -- "$tmp" "$dst"; }; then
        rm -f -- "$tmp"
        die "failed to atomically install ${dst}"
    fi
    return 0
}

validate_source_file "CHAT_CERT_SRC" "$CHAT_CERT_SRC"
validate_source_file "CHAT_KEY_SRC" "$CHAT_KEY_SRC"
validate_source_file "TURN_CERT_SRC" "$TURN_CERT_SRC"
validate_source_file "TURN_KEY_SRC" "$TURN_KEY_SRC"

mkdir -p -- "$CHAT_DEST_DIR" "$TURN_DEST_DIR"

chat_changed=0
if install_if_changed "$CHAT_CERT_SRC" "${CHAT_DEST_DIR}/fullchain.pem" 0644; then
    chat_changed=1
fi
if install_if_changed "$CHAT_KEY_SRC" "${CHAT_DEST_DIR}/privkey.pem" 0600; then
    chat_changed=1
fi

turn_changed=0
if install_if_changed "$TURN_CERT_SRC" "${TURN_DEST_DIR}/turn.crt" 0644; then
    turn_changed=1
fi
if install_if_changed "$TURN_KEY_SRC" "${TURN_DEST_DIR}/turn.key" 0600; then
    turn_changed=1
fi

is_service_running() {
    local svc="$1"
    local cid
    cid="$(docker compose -f "$COMPOSE_FILE" ps -q --status running "$svc")"
    [[ -n "$cid" ]]
}

if (( chat_changed == 1 )); then
    if is_service_running openresty; then
        echo "sync-turn-cert: chat certificate updated, reloading openresty"
        if ! docker compose -f "$COMPOSE_FILE" exec -T openresty openresty -s reload; then
            docker compose -f "$COMPOSE_FILE" restart openresty
        fi
    else
        echo "sync-turn-cert: chat certificate updated (openresty not running, skipping reload)"
    fi
fi

if (( turn_changed == 1 )); then
    if is_service_running livekit; then
        echo "sync-turn-cert: turn certificate updated, restarting livekit"
        docker compose -f "$COMPOSE_FILE" restart livekit
    else
        echo "sync-turn-cert: turn certificate updated (livekit not running, skipping restart)"
    fi
fi

if (( chat_changed == 0 && turn_changed == 0 )); then
    echo "sync-turn-cert: certificates unchanged"
fi
