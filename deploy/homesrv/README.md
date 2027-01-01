# Rudis Deployment Guide (`homesrv` / Incus `10.10.10.16`)

This directory contains deployment templates for running Rudis (`rudis-server`, `postgres`, `openresty`, and `livekit`) inside the `rudis` Incus container (`10.10.10.16`, Docker nesting enabled) behind the host HAProxy (`10.10.10.1`).

## 1. Prerequisites & Directory Layout

On the `rudis` Incus container (`10.10.10.16`):

```bash
cd /path/to/rudis/deploy/homesrv
mkdir -p acme-webroot certs/chat certs/turn
```

Replace `<chat-domain>` and `turn.<domain>` in:
- `openresty/rudis.conf` (copied from `openresty/rudis.conf.example`)
- `livekit.yaml` (copied from `livekit.yaml.example`)
- host HAProxy config (from `haproxy-snippet.cfg`)

## 2. Environment Configuration (`.env`)

Create `deploy/homesrv/.env` (never commit it to git). Every variable maps directly to `ServerConfig::from_env()` in `crates/rudis-server/src/config.rs`:

```bash
# PostgreSQL (assembled into DATABASE_URL in docker-compose.yml)
POSTGRES_DB=rudis
POSTGRES_USER=rudis
POSTGRES_PASSWORD=<strong-random-password>

# Required 32-byte master secret (64 hex chars or base64):
# generate with: openssl rand -hex 32
RUDIS_MASTER_SECRET=<64-hex-chars>

# Optional server metadata & proxy trust
RUDIS_SERVER_NAME=Rudis
TRUSTED_PROXY_CIDRS=172.28.0.0/24
RUST_LOG=info

# LiveKit credentials (must match livekit.yaml)
LIVEKIT_PUBLIC_URL=wss://<chat-domain>/livekit
LIVEKIT_INTERNAL_URL=http://host.docker.internal:7880
LIVEKIT_API_KEY=<livekit-api-key>
LIVEKIT_API_SECRET=<livekit-api-secret>
```

Notes:
- `POSTGRES_PASSWORD` must be URL-safe (avoid `@`, `/`, `?`, `#`, `%`, `:`) because it is interpolated directly into `DATABASE_URL` in `docker-compose.yml`.
- `RUDIS_BIND_ADDR=0.0.0.0:3000`, `RUDIS_WEBHOOK_BIND_ADDR=0.0.0.0:3001`, and `RUDIS_STORAGE_DIR=/var/lib/rudis/attachments` are set in `docker-compose.yml`.
- Copy `livekit.yaml.example` to `livekit.yaml` and fill in `<LIVEKIT_API_KEY>`, `<LIVEKIT_API_SECRET>`, `<PUBLIC_STATIC_IP>`, and `turn.<domain>`.

## 3. Initial Certificate Issuance (Before Starting `openresty:8443` and `livekit`)

`/var/run/docker.sock` is never mounted into `openresty`. Certificates for `<chat-domain>` and `turn.<domain>` are issued and renewed on the Incus host (`10.10.10.16`) via `certbot` (or `acme.sh`).

1. Configure host HAProxy (`10.10.10.1`) using `haproxy-snippet.cfg` so HTTP `:80` routes `<chat-domain>` and `turn.<domain>` to `10.10.10.16:8080 send-proxy-v2`.
2. Before `certs/chat/fullchain.pem` and `certs/turn/turn.crt` exist, `openresty` cannot bind `:8443` with `ssl_certificate`. Perform initial issuance with a temporary standalone/HTTP-only step (or temporary self-signed bootstrap certs):
   ```bash
   # Option A: temporary self-signed bootstrap certs so openresty:8080 can serve ACME webroot
   openssl req -x509 -nodes -newkey rsa:2048 -days 1 \
     -keyout certs/chat/privkey.pem -out certs/chat/fullchain.pem \
     -subj "/CN=<chat-domain>"

   docker compose up -d openresty

   certbot certonly --webroot -w "$(pwd)/acme-webroot" -d <chat-domain>
   certbot certonly --webroot -w "$(pwd)/acme-webroot" -d turn.<domain>
   ```
3. Sync the real certificates atomically and start the full stack:
   ```bash
   CHAT_DOMAIN=<chat-domain> TURN_DOMAIN=turn.<domain> ./sync-turn-cert.sh
   docker compose up -d
   ```
4. Wire automatic renewal via a `certbot` deploy-hook (e.g. `/etc/letsencrypt/renewal-hooks/deploy/rudis-sync.sh`) or systemd timer that runs:
   ```bash
   CHAT_DOMAIN=<chat-domain> TURN_DOMAIN=turn.<domain> /path/to/rudis/deploy/homesrv/sync-turn-cert.sh
   ```
   `sync-turn-cert.sh` compares SHA-256 hashes and reloads `openresty` / restarts `livekit` only when files actually change.

## 4. Router Port Forwarding, Incus Proxy & Firewall

1. **Home router:** forward external ports to `homesrv` preserving port numbers:
   - `7882/udp` -> `<homesrv-lan-ip>:7882` (LiveKit single-port UDP media mux)
   - `7881/tcp` -> `<homesrv-lan-ip>:7881` (LiveKit ICE/TCP fallback)
2. **Incus proxy devices on `homesrv` (`nat=true` preserves source IP and port numbers):**
   ```bash
   incus config device add rudis livekit-udp proxy \
     listen=udp:0.0.0.0:7882 connect=udp:10.10.10.16:7882 nat=true
   incus config device add rudis livekit-tcp proxy \
     listen=tcp:0.0.0.0:7881 connect=tcp:10.10.10.16:7881 nat=true
   ```
3. **LiveKit signaling port `7880/tcp`:** `livekit.yaml` binds `bind_addresses: ["172.28.0.1"]` (Compose bridge gateway). If you switch to `0.0.0.0`, block external access to `7880/tcp` in the Incus firewall except `172.28.0.0/24` and `127.0.0.1`.

## 5. HAProxy `timeout client 1h` Compatibility Check

In `mode tcp`, HAProxy requires `timeout client 1h` on the `:443` TCP frontend (in addition to `timeout server 1h` on `rudis_https` and `rudis_turn`) so idle TURN/TLS sessions and long uploads (~100 MiB+) are not closed after 60s.

Before reloading HAProxy on `homesrv`:
- Verify that neighbouring SNI backends sharing the `:443` TCP frontend tolerate a 1-hour idle client timeout without exhausting connection slots (`maxconn`).
- Keep per-backend `timeout server` tight on unrelated backends if they do not need long-lived TCP connections.

## 6. Hairpin NAT & Option O5 Check

Test voice/video calls from a client inside the home LAN:
- If the home router supports hairpin NAT, clients on the LAN will connect directly to `<PUBLIC_STATIC_IP>:7882/udp`.
- If LAN clients fail ICE direct connection and fall back to TURN/TLS (`turns:turn.<domain>:443?transport=tcp`), evaluate **Option O5** (`advertise_internal_ip` / split-horizon DNS in `livekit.yaml` and local DNS) during first deployment without any code changes.

## 7. Backups (Option O3)

`backup-rudis.sh` creates atomic PostgreSQL custom-format dumps (`pg_dump -Fc`) and syncs the `attachments` volume via `rsync -a --delete` for integration with `pg-backup` on `homesrv`.

```bash
# Manual test run
BACKUP_ROOT=/var/backups/rudis RETENTION_DAYS=14 ./backup-rudis.sh
```

Schedule via cron or a systemd timer on `10.10.10.16` (or trigger from `homesrv` `pg-backup` via `incus exec rudis -- /path/to/rudis/deploy/homesrv/backup-rudis.sh`).

## 8. Creating the Initial Administrator

After `postgres` and `rudis-server` are running, create the first admin user via the `rudis-server` CLI:

```bash
# Generate a strong random password automatically:
docker compose exec rudis-server rudis-server admin create \
  --username admin \
  --display-name "Admin" \
  --generate-password

# Or pass a password via stdin:
docker compose exec -T rudis-server rudis-server admin create \
  --username admin \
  --display-name "Admin" \
  --password-stdin <<< '<password>'
```

Useful maintenance commands:
```bash
docker compose exec rudis-server rudis-server admin show-invite
docker compose exec rudis-server rudis-server admin rotate-invite
```

## 9. Logging & Log Rotation

- **Docker log rotation:** all 4 Compose services (`postgres`, `rudis-server`, `openresty`, `livekit`) use the `json-file` driver capped at `max-size: 20m` and `max-file: 5`.
- **`rudis-server`:** emits structured JSON logs by default via `RUDIS_LOG_FORMAT=${RUDIS_LOG_FORMAT:-json}`.
- **OpenResty:** writes structured JSON access logs (`log_format rudis_json escape=json`) to `/dev/stdout` and error logs (`warn`) to `/dev/stderr` in both `server` blocks. The log format records `$uri` (never `$request_uri` or `$args`) so query parameters/tokens are never written to logs, and forwards `X-Request-Id: $request_id` to `rudis_backend`.
- **LiveKit:** `livekit.yaml.example` configures `logging: { json: true, level: info, pion_level: warn }`.

## 10. Operations CLI, `Makefile` Targets & Credentials Template

Copy `deploy/homesrv/homesrv.env.example` to `~/.config/rudis-ops/homesrv.env` and restrict permissions before filling in credentials:

```bash
mkdir -p ~/.config/rudis-ops
cp deploy/homesrv/homesrv.env.example ~/.config/rudis-ops/homesrv.env
chmod 600 ~/.config/rudis-ops/homesrv.env
```

`scripts/homesrv_deploy.py` automates common operations against the `rudis` Incus container on `homesrv` (`reyan@192.168.0.231`, `/opt/rudis/deploy/homesrv`, `https://rudis.wexy-dev.ru`). Every subcommand supports `--dry-run` to print exact commands without running SSH or Docker:

- `status` — inspect `docker compose ps` and probe `<base-url>/healthz` and `<base-url>/readyz`.
- `deploy` — `git fetch`/`pull --ff-only`, `docker compose config -q`, `docker compose up -d --build`, `docker compose ps`, and health check.
- `restart [services...]` — restart all or selected services (`postgres`, `rudis-server`, `openresty`, `livekit`).
- `publish-release --dir <local_dir>` — validate `manifest.json` and local artifacts (existence, size, SHA-256), stream them into a temporary staging directory, move artifacts first, and atomically replace `releases/manifest.json` last.
- `backup` — run `backup-rudis.sh` inside the container.
- `config` — validate `deploy/homesrv/docker-compose.yml` locally with safe placeholder values for required `:?` variables (or remotely with `--remote`).

Convenient `Makefile` wrappers (pass `DRY_RUN=1` and/or `ARGS="..."`):

```bash
make homesrv-status DRY_RUN=1
make homesrv-deploy DRY_RUN=1 ARGS="--ref main"
make homesrv-restart DRY_RUN=1 ARGS="rudis-server"
make homesrv-publish-release DRY_RUN=1 ARGS="--dir /path/to/releases"
make homesrv-backup DRY_RUN=1
make homesrv-config DRY_RUN=1
```
