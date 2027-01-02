//! Pure-Rust backend server library for Rudis.

pub mod auth;
pub mod calls_reconciler;
pub mod config;
pub mod livekit;
pub mod logging;
pub mod routes_admin;
pub mod routes_attachments;
pub mod routes_auth;
pub mod routes_avatars;
pub mod routes_calls;
pub mod routes_chats;
pub mod routes_diagnostics;
pub mod routes_gifs;
pub mod routes_link_previews;
pub mod routes_messages;
pub mod routes_network;
pub mod routes_stickers;
pub mod routes_telemetry;
pub mod routes_uploads;
pub mod updates;
pub mod ws_codec;
pub mod ws_hub;

use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::DefaultBodyLimit;
use axum::http::header::HeaderName;
use axum::http::{Request, Response};
use axum::middleware::{self, Next};
use axum::routing::{delete, get, patch, post, put};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use clap::{Parser, Subcommand};
use rand::RngCore;
use rand::rngs::OsRng;
use rudis_proto::{canonicalize_username, validate_display_name, validate_password};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{DefaultPredicate, Predicate, SizeAbove};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;
use uuid::Uuid;

pub use auth::{
    AdminUser, ApiJson, AppError, AuthUser, IpRateScope, RateLimiter, SessionCache, UserRateScope,
};
pub use config::{
    ConfigError, CryptoKeys, EventHub, IpCidr, LiveKitClient, NoopEventHub, NoopLiveKitClient,
    ServerConfig,
};

/// Default HTTP body limit for JSON endpoints (1 MiB).
pub const DEFAULT_JSON_BODY_LIMIT: usize = 1024 * 1024;

/// Shared server state passed to Axum handlers and extractors.
#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub config: Arc<ServerConfig>,
    pub keys: Arc<CryptoKeys>,
    pub livekit: Arc<dyn LiveKitClient>,
    pub events: Arc<dyn EventHub>,
    pub ws_hub: Arc<ws_hub::WsHub>,
    pub sessions: Arc<SessionCache>,
    pub rate_limiter: Arc<RateLimiter>,
    pub image_transcode_sem: Arc<tokio::sync::Semaphore>,
    pub manifest_cache: Arc<updates::ManifestCache>,
    pub gifs: Arc<routes_gifs::GifState>,
    pub link_previews: Arc<routes_link_previews::LinkPreviewState>,
    pub network_probe_payload: Arc<[u8]>,
    pub upload_locks: Arc<routes_uploads::UploadLockMap>,
    pub preview_locks: Arc<routes_attachments::PreviewLockMap>,
}

impl AppState {
    /// Builds an [`AppState`] with default session cache and rate limiter.
    pub fn new(
        pool: PgPool,
        config: ServerConfig,
        livekit: Arc<dyn LiveKitClient>,
        events: Arc<dyn EventHub>,
    ) -> Result<Self, ConfigError> {
        let keys = CryptoKeys::derive(&config.master_secret)?;
        let ws_hub = Arc::new(ws_hub::WsHub::new(pool.clone()));
        let gifs = Arc::new(routes_gifs::GifState::new()?);
        updates::log_releases_dir_status(config.releases_dir.as_deref());
        Ok(Self {
            pool,
            config: Arc::new(config),
            keys: Arc::new(keys),
            livekit,
            events,
            ws_hub,
            sessions: Arc::new(SessionCache::new()),
            rate_limiter: Arc::new(RateLimiter::default()),
            image_transcode_sem: Arc::new(tokio::sync::Semaphore::new(
                routes_attachments::IMAGE_TRANSCODE_CONCURRENCY,
            )),
            manifest_cache: Arc::new(updates::ManifestCache::new()),
            gifs,
            link_previews: Arc::new(routes_link_previews::LinkPreviewState::new()),
            network_probe_payload: routes_network::build_probe_payload(),
            upload_locks: Arc::new(routes_uploads::UploadLockMap::new()),
            preview_locks: Arc::new(routes_attachments::PreviewLockMap::new()),
        })
    }

    /// Builds an [`AppState`] wired to a live [`ws_hub::WsHub`] for both WS routes
    /// and [`EventHub`] fan-out.
    pub fn with_ws_hub(
        pool: PgPool,
        config: ServerConfig,
        livekit: Arc<dyn LiveKitClient>,
        ws_hub: Arc<ws_hub::WsHub>,
    ) -> Result<Self, ConfigError> {
        let keys = CryptoKeys::derive(&config.master_secret)?;
        let events: Arc<dyn EventHub> = ws_hub.clone();
        let gifs = Arc::new(routes_gifs::GifState::new()?);
        updates::log_releases_dir_status(config.releases_dir.as_deref());
        Ok(Self {
            pool,
            config: Arc::new(config),
            keys: Arc::new(keys),
            livekit,
            events,
            ws_hub,
            sessions: Arc::new(SessionCache::new()),
            rate_limiter: Arc::new(RateLimiter::default()),
            image_transcode_sem: Arc::new(tokio::sync::Semaphore::new(
                routes_attachments::IMAGE_TRANSCODE_CONCURRENCY,
            )),
            manifest_cache: Arc::new(updates::ManifestCache::new()),
            gifs,
            link_previews: Arc::new(routes_link_previews::LinkPreviewState::new()),
            network_probe_payload: routes_network::build_probe_payload(),
            upload_locks: Arc::new(routes_uploads::UploadLockMap::new()),
            preview_locks: Arc::new(routes_attachments::PreviewLockMap::new()),
        })
    }
}

/// Runs migrations and idempotently guarantees `server_settings (id = 1)` with a
/// cryptographically random static invite code encrypted under `invite-chacha20poly1305`.
pub async fn bootstrap_db(
    pool: &PgPool,
    keys: &CryptoKeys,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    sqlx::migrate!("./migrations").run(pool).await?;

    let static_code = config::generate_invite_code();
    let hash = config::sha256_bytes(&static_code);
    let (encrypted, nonce) = keys.encrypt_invite(&static_code)?;

    sqlx::query(
        "INSERT INTO server_settings \
         (id, static_invite_code_hash, static_invite_code_encrypted, static_invite_nonce) \
         VALUES (1, $1, $2, $3) \
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(hash.as_slice())
    .bind(encrypted.as_slice())
    .bind(nonce.as_slice())
    .execute(pool)
    .await?;

    Ok(())
}

/// Builds the Axum HTTP router for health, auth, profile, users, chats,
/// messages, attachments, and admin endpoints.
pub fn build_router(state: AppState) -> Router {
    let json_routes = Router::new()
        .route("/healthz", get(routes_auth::healthz))
        .route("/readyz", get(routes_auth::readyz))
        .route("/api/v1/server/info", get(routes_auth::server_info))
        .route("/api/v1/updates/manifest", get(updates::get_manifest))
        .route("/api/v1/auth/register", post(routes_auth::register))
        .route("/api/v1/auth/guest", post(routes_auth::guest_login))
        .route("/api/v1/auth/login", post(routes_auth::login))
        .route("/api/v1/auth/refresh", post(routes_auth::refresh))
        .route("/api/v1/auth/logout", post(routes_auth::logout))
        .route("/api/v1/ws-ticket", post(ws_hub::issue_ws_ticket))
        .route(
            "/api/v1/me",
            get(routes_auth::get_me).patch(routes_auth::patch_me),
        )
        .route("/api/v1/me/upgrade", post(routes_auth::upgrade_me))
        .route(
            "/api/v1/link-previews",
            post(routes_link_previews::fetch_link_previews),
        )
        .route("/api/v1/users", get(routes_auth::list_users))
        .route("/api/v1/chats", get(routes_chats::list_chats))
        .route("/api/v1/chats/dm", post(routes_chats::create_dm))
        .route("/api/v1/chats/group", post(routes_chats::create_group))
        .route("/api/v1/chats/{chat_id}", patch(routes_chats::update_chat))
        .route(
            "/api/v1/chats/{chat_id}/members",
            post(routes_chats::add_member),
        )
        .route(
            "/api/v1/chats/{chat_id}/members/{user_id}",
            delete(routes_chats::remove_member),
        )
        .route(
            "/api/v1/chats/{chat_id}/read",
            post(routes_chats::mark_read),
        )
        .route(
            "/api/v1/chats/{chat_id}/mute",
            patch(routes_chats::mute_chat),
        )
        .route(
            "/api/v1/chats/{chat_id}/messages",
            get(routes_messages::list_messages).post(routes_messages::send_message),
        )
        .route(
            "/api/v1/chats/{chat_id}/messages/{msg_id}",
            patch(routes_messages::edit_message).delete(routes_messages::delete_message),
        )
        .route(
            "/api/v1/chats/{chat_id}/messages/{msg_id}/reactions/{emoji}",
            put(routes_messages::add_reaction).delete(routes_messages::remove_reaction),
        )
        .route(
            "/api/v1/chats/{chat_id}/search",
            get(routes_messages::search_messages),
        )
        .route(
            "/api/v1/chats/{chat_id}/uploads/init",
            post(routes_uploads::init_upload),
        )
        .route(
            "/api/v1/uploads/{upload_id}/complete",
            post(routes_uploads::complete_upload),
        )
        .route(
            "/api/v1/uploads/{upload_id}",
            delete(routes_uploads::delete_upload),
        )
        .route("/api/v1/gifs/trending", get(routes_gifs::trending_gifs))
        .route("/api/v1/gifs/search", get(routes_gifs::search_gifs))
        .route(
            "/api/v1/gifs/categories",
            get(routes_stickers::gif_categories),
        )
        .route(
            "/api/v1/gifs/favorites",
            get(routes_gifs::list_favorite_gifs).post(routes_gifs::add_favorite_gif),
        )
        .route(
            "/api/v1/gifs/favorites/{gif_key}",
            delete(routes_gifs::delete_favorite_gif),
        )
        .route(
            "/api/v1/chats/{chat_id}/gifs/import",
            post(routes_gifs::import_gif),
        )
        .route(
            "/api/v1/stickers/trending",
            get(routes_stickers::trending_stickers),
        )
        .route(
            "/api/v1/stickers/search",
            get(routes_stickers::search_stickers),
        )
        .route(
            "/api/v1/chats/{chat_id}/stickers/import",
            post(routes_stickers::import_sticker),
        )
        .route(
            "/api/v1/chats/{chat_id}/calls",
            post(routes_calls::start_call),
        )
        .route(
            "/api/v1/calls/{call_id}/accept",
            post(routes_calls::accept_call),
        )
        .route(
            "/api/v1/calls/{call_id}/decline",
            post(routes_calls::decline_call),
        )
        .route(
            "/api/v1/calls/{call_id}/join",
            post(routes_calls::join_call),
        )
        .route(
            "/api/v1/calls/{call_id}/leave",
            post(routes_calls::leave_call),
        )
        .route(
            "/api/v1/calls/{call_id}/token",
            post(routes_calls::refresh_call_token),
        )
        .route(
            "/api/v1/calls/{call_id}/state",
            post(routes_calls::update_call_state),
        )
        .route(
            "/api/v1/calls/{call_id}/participants/{user_id}/audio-control",
            post(routes_calls::update_remote_audio),
        )
        .route(
            "/api/v1/telemetry",
            post(routes_telemetry::ingest_telemetry),
        )
        .route("/api/v1/admin/overview", get(routes_admin::overview))
        .route(
            "/api/v1/admin/telemetry",
            get(routes_telemetry::admin_telemetry_summary),
        )
        .route(
            "/api/v1/admin/telemetry/events",
            get(routes_telemetry::admin_telemetry_events),
        )
        .route(
            "/api/v1/admin/diagnostics",
            get(routes_diagnostics::list_admin_diagnostic_reports),
        )
        .route(
            "/api/v1/admin/diagnostics/{id}",
            get(routes_diagnostics::get_admin_diagnostic_report),
        )
        .route(
            "/api/v1/admin/invite/rotate",
            post(routes_admin::rotate_static_invite),
        )
        .route(
            "/api/v1/admin/invites",
            get(routes_admin::list_invites).post(routes_admin::create_invite),
        )
        .route(
            "/api/v1/admin/invites/{id}",
            delete(routes_admin::delete_invite),
        )
        .route(
            "/api/v1/admin/settings",
            patch(routes_admin::patch_settings),
        )
        .route("/api/v1/admin/users", get(routes_admin::list_users))
        .route(
            "/api/v1/admin/users/{id}",
            patch(routes_admin::patch_user).delete(routes_admin::delete_user),
        )
        .route(
            "/api/v1/admin/users/{id}/revoke-sessions",
            post(routes_admin::revoke_user_sessions),
        )
        .layer(DefaultBodyLimit::max(DEFAULT_JSON_BODY_LIMIT))
        .layer(
            CompressionLayer::new()
                .gzip(true)
                .zstd(true)
                .compress_when(DefaultPredicate::new().and(SizeAbove::new(256))),
        );

    // Binary, streaming, WebSocket, and network probe routes are physically
    // excluded from `CompressionLayer` so HTTP Range (206), updater artifact
    // `Content-Length`, WS upgrades, and incompressible probes are never altered.
    let binary_routes = Router::new()
        .route("/api/v1/ws", get(ws_hub::ws_upgrade))
        .route(
            "/api/v1/attachments/{attachment_id}",
            get(routes_attachments::download_attachment),
        )
        .route(
            "/api/v1/users/{user_id}/avatar",
            get(routes_avatars::get_user_avatar),
        )
        .route("/api/v1/gifs/proxy", get(routes_gifs::proxy_gif))
        .route(
            "/api/v1/stickers/proxy",
            get(routes_stickers::proxy_sticker),
        )
        .route(
            "/api/v1/updates/artifacts/{filename}",
            get(updates::download_artifact),
        )
        .route("/api/v1/network/probe", get(routes_network::network_probe))
        .layer(DefaultBodyLimit::max(DEFAULT_JSON_BODY_LIMIT));

    let avatar_routes = Router::new().route(
        "/api/v1/me/avatar",
        put(routes_avatars::put_my_avatar)
            .layer(DefaultBodyLimit::max(
                routes_avatars::MAX_AVATAR_UPLOAD_BYTES as usize + 256 * 1024,
            ))
            .merge(
                delete(routes_avatars::delete_my_avatar)
                    .layer(DefaultBodyLimit::max(DEFAULT_JSON_BODY_LIMIT)),
            ),
    );

    let diagnostics_routes = Router::new()
        .route(
            "/api/v1/diagnostics/report",
            post(routes_diagnostics::submit_diagnostic_report),
        )
        .layer(DefaultBodyLimit::max(
            routes_diagnostics::MAX_DIAGNOSTIC_REPORT_BODY_BYTES,
        ));

    // Disable static Axum body limit on streaming multipart attachment upload routes so
    // dynamic `server_settings.max_attachment_bytes` (up to 1 GiB) is enforced on-the-fly.
    let upload_routes = Router::new()
        .route(
            "/api/v1/chats/{chat_id}/attachments",
            post(routes_attachments::upload_attachment),
        )
        .layer(DefaultBodyLimit::disable());

    // Resumable chunk uploads live outside `CompressionLayer` with a strict 256 KiB body cap.
    let resumable_chunk_routes = Router::new()
        .route(
            "/api/v1/uploads/{upload_id}/chunk",
            put(routes_uploads::upload_chunk),
        )
        .layer(DefaultBodyLimit::max(routes_uploads::MAX_CHUNK_BYTES));

    let router = json_routes
        .merge(binary_routes)
        .merge(diagnostics_routes)
        .merge(avatar_routes)
        .merge(upload_routes)
        .merge(resumable_chunk_routes)
        .with_state(state);
    apply_http_observability(router)
}

/// Builds the internal-only HTTP router (bound to `webhook_bind_addr`, default `:3001`)
/// for LiveKit webhook delivery; never exposed through the public reverse proxy.
pub fn build_internal_router(state: AppState) -> Router {
    let router = Router::new()
        .route(
            "/internal/livekit/webhook",
            post(routes_calls::livekit_webhook),
        )
        .layer(DefaultBodyLimit::max(DEFAULT_JSON_BODY_LIMIT))
        .with_state(state);
    apply_http_observability(router)
}

const MAX_REQUEST_ID_LEN: usize = 128;

fn is_valid_request_id(bytes: &[u8]) -> bool {
    (1..=MAX_REQUEST_ID_LEN).contains(&bytes.len())
        && bytes
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

async fn sanitize_incoming_request_id(mut req: Request<Body>, next: Next) -> Response<Body> {
    let header_name = HeaderName::from_static("x-request-id");
    let mut values = req.headers().get_all(&header_name).iter();
    let should_remove = match (values.next(), values.next()) {
        (None, _) => false,
        (Some(val), None) => !is_valid_request_id(val.as_bytes()),
        (Some(_), Some(_)) => true,
    };
    if should_remove {
        req.headers_mut().remove(&header_name);
    }
    next.run(req).await
}

fn apply_http_observability(router: Router) -> Router {
    let request_id_header = HeaderName::from_static("x-request-id");
    let trace_layer = TraceLayer::new_for_http()
        .make_span_with(|req: &Request<Body>| {
            let req_id = req
                .headers()
                .get("x-request-id")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("-");
            tracing::info_span!(
                "http_request",
                request_id = %req_id,
                method = %req.method(),
                path = %req.uri().path(),
            )
        })
        .on_response(
            |res: &Response<Body>, latency: Duration, _span: &tracing::Span| {
                let req_id = res
                    .headers()
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-");
                let latency_ms = u64::try_from(latency.as_millis()).unwrap_or(u64::MAX);
                tracing::info!(
                    request_id = %req_id,
                    status = res.status().as_u16(),
                    latency_ms,
                    "http response"
                );
            },
        );

    router
        .layer(PropagateRequestIdLayer::new(request_id_header.clone()))
        .layer(trace_layer)
        .layer(SetRequestIdLayer::new(request_id_header, MakeRequestUuid))
        .layer(middleware::from_fn(sanitize_incoming_request_id))
}

#[derive(Parser, Debug)]
#[command(name = "rudis-server", about = "Rudis pure-Rust backend server")]
struct Cli {
    #[command(subcommand)]
    command: CliCommand,
}

#[derive(Subcommand, Debug)]
enum CliCommand {
    /// Start the HTTP/WebSocket server.
    Serve,
    /// Administrative bootstrap and maintenance commands.
    Admin {
        #[command(subcommand)]
        action: AdminCommand,
    },
}

#[derive(Subcommand, Debug)]
enum AdminCommand {
    /// Create an initial or additional administrator account.
    Create {
        #[arg(long)]
        username: String,
        #[arg(long)]
        display_name: Option<String>,
        #[arg(long, conflicts_with = "generate_password")]
        password_stdin: bool,
        #[arg(long, conflicts_with = "password_stdin")]
        generate_password: bool,
    },
    /// Decrypt and display the current static server invite code.
    ShowInvite,
    /// Rotate the static server invite code and print the new code.
    RotateInvite,
}

/// Binds a TCP listener with `TCP_NODELAY = true` and TCP keepalive
/// (`idle = 30s`, `interval = 10s`, `retries = 3` where supported by the OS)
/// for fast half-open connection detection on degraded mobile links.
pub fn bind_tcp_listener(addr: SocketAddr) -> std::io::Result<tokio::net::TcpListener> {
    let domain = match addr {
        SocketAddr::V4(_) => socket2::Domain::IPV4,
        SocketAddr::V6(_) => socket2::Domain::IPV6,
    };
    let socket = socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.set_tcp_nodelay(true)?;
    let keepalive = socket2::TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        target_os = "illumos",
        target_os = "solaris",
        target_os = "windows",
    ))]
    let keepalive = keepalive.with_retries(3);
    socket.set_tcp_keepalive(&keepalive)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    let std_listener: std::net::TcpListener = socket.into();
    tokio::net::TcpListener::from_std(std_listener)
}

/// Entry point for the `rudis-server` CLI.
pub fn run_cli() -> Result<(), Box<dyn std::error::Error>> {
    config::init_crypto_provider();
    logging::init_tracing();

    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async move {
        let cfg = ServerConfig::from_env()?;
        let keys = CryptoKeys::derive(&cfg.master_secret)?;
        let pool = PgPoolOptions::new()
            .max_connections(16)
            .connect(&cfg.database_url)
            .await?;
        bootstrap_db(&pool, &keys)
            .await
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        match cli.command {
            CliCommand::Serve => {
                let bind_addr = cfg.bind_addr;
                let webhook_bind_addr = cfg.webhook_bind_addr;
                let livekit = Arc::new(livekit::HttpLiveKitClient::from_config(&cfg));
                let ws_hub = Arc::new(ws_hub::WsHub::new(pool.clone()));
                let state = AppState::with_ws_hub(pool, cfg, livekit, ws_hub)?;
                let _maintenance = routes_attachments::spawn_background_maintenance(
                    state.pool.clone(),
                    state.config.storage_dir.clone(),
                );
                let _reconciler = routes_calls::spawn_call_reconciler(state.clone());

                let internal_app = build_internal_router(state.clone());
                let internal_listener = bind_tcp_listener(webhook_bind_addr)?;
                tracing::info!(%webhook_bind_addr, "rudis-server internal webhook listening");
                tokio::spawn(async move {
                    if let Err(err) = axum::serve(internal_listener, internal_app).await {
                        tracing::error!(error = %err, "internal webhook server terminated");
                    }
                });

                let app = build_router(state);
                let listener = bind_tcp_listener(bind_addr)?;
                tracing::info!(%bind_addr, "rudis-server listening");
                axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .await?;
            }
            CliCommand::Admin { action } => {
                run_admin_command(&pool, &keys, action).await?;
            }
        }
        Ok(())
    })
}

async fn run_admin_command(
    pool: &PgPool,
    keys: &CryptoKeys,
    action: AdminCommand,
) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        AdminCommand::Create {
            username,
            display_name,
            password_stdin,
            generate_password,
        } => {
            let canonical_username = canonicalize_username(&username)?;
            let display = match display_name {
                Some(raw) => validate_display_name(&raw)?,
                None => canonical_username.clone(),
            };
            let (password, generated) = if generate_password {
                let mut bytes = [0u8; 24];
                OsRng.fill_bytes(&mut bytes);
                (URL_SAFE_NO_PAD.encode(bytes), true)
            } else if password_stdin {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                let trimmed = buf.trim_end_matches(&['\r', '\n'][..]).to_owned();
                (trimmed, false)
            } else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "specify either --password-stdin or --generate-password",
                )
                .into());
            };

            validate_password(&password)?;
            let password_hash = auth::hash_password(password.clone())
                .await
                .map_err(|e| std::io::Error::other(e.0.to_string()))?;

            let user_id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
                 VALUES ($1, $2, $3, $4, 'registered', TRUE)",
            )
            .bind(user_id)
            .bind(&canonical_username)
            .bind(&display)
            .bind(&password_hash)
            .execute(pool)
            .await?;

            println!("created admin user '{canonical_username}' (id: {user_id})");
            if generated {
                println!("generated password: {password}");
            }
        }
        AdminCommand::ShowInvite => {
            let row = sqlx::query(
                "SELECT static_invite_code_encrypted, static_invite_nonce \
                 FROM server_settings WHERE id = 1",
            )
            .fetch_one(pool)
            .await?;
            let ct: Vec<u8> = row.try_get("static_invite_code_encrypted")?;
            let nonce: Vec<u8> = row.try_get("static_invite_nonce")?;
            let plaintext = keys.decrypt_invite(&ct, &nonce)?;
            println!("{plaintext}");
        }
        AdminCommand::RotateInvite => {
            let new_code = routes_admin::rotate_static_invite_in_db(pool, keys)
                .await
                .map_err(|e| std::io::Error::other(e.0.to_string()))?;
            println!("{new_code}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    const INITIAL_SQL: &str = include_str!("../migrations/0001_initial.sql");

    const EXPECTED_TABLES: [&str; 13] = [
        "users",
        "sessions",
        "server_settings",
        "invites",
        "chats",
        "chat_members",
        "chat_sequences",
        "messages",
        "attachments",
        "message_reactions",
        "calls",
        "call_participants",
        "chat_events",
    ];

    #[test]
    fn request_id_validation_enforces_charset_and_length() {
        assert!(super::is_valid_request_id(b"req-test-123"));
        assert!(super::is_valid_request_id(b"abc.DEF_012:345-678"));
        assert!(super::is_valid_request_id(&[b'a'; 128]));

        assert!(!super::is_valid_request_id(b""));
        assert!(!super::is_valid_request_id(&[b'a'; 129]));
        assert!(!super::is_valid_request_id(b"x call_id=abc"));
        assert!(!super::is_valid_request_id(b"req/slash"));
        assert!(!super::is_valid_request_id(b"req\nid"));
        assert!(!super::is_valid_request_id("req-юникод".as_bytes()));
    }

    #[test]
    fn initial_migration_defines_all_13_tables_and_invariants() {
        let sql_upper = INITIAL_SQL.to_ascii_uppercase();
        assert!(
            sql_upper.contains("CREATE EXTENSION IF NOT EXISTS PG_TRGM"),
            "pg_trgm extension must be enabled"
        );
        assert!(
            !sql_upper.contains("ON DELETE CASCADE"),
            "ON DELETE CASCADE is forbidden; use ON DELETE RESTRICT"
        );

        for table in EXPECTED_TABLES {
            let needle = format!("CREATE TABLE {table} (");
            assert!(
                INITIAL_SQL.contains(&needle),
                "missing table definition: {table}"
            );
        }

        // Verify all 3 partial unique indexes exist outside CREATE TABLE blocks.
        assert!(INITIAL_SQL.contains("CREATE UNIQUE INDEX users_username_active_uidx"));
        assert!(INITIAL_SQL.contains("WHERE username IS NOT NULL AND deleted_at IS NULL;"));
        assert!(INITIAL_SQL.contains("CREATE UNIQUE INDEX chats_dm_pair_uidx"));
        assert!(INITIAL_SQL.contains("WHERE kind = 'dm';"));
        assert!(INITIAL_SQL.contains("CREATE UNIQUE INDEX calls_chat_live_uidx"));
        assert!(INITIAL_SQL.contains("WHERE status IN ('ringing', 'active');"));

        // Verify key schema columns and composite reply FK.
        assert!(INITIAL_SQL.contains("token_gen BIGINT NOT NULL DEFAULT 1"));
        assert!(INITIAL_SQL.contains("activated_at TIMESTAMPTZ NULL"));
        assert!(INITIAL_SQL.contains(
            "FOREIGN KEY (chat_id, reply_to_id) REFERENCES messages(chat_id, id) ON DELETE RESTRICT"
        ));
    }

    #[sqlx::test(migrations = "./migrations")]
    #[ignore = "requires DATABASE_URL"]
    async fn initial_migration_applies_cleanly_on_postgres(pool: sqlx::PgPool) {
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT table_name \
             FROM information_schema.tables \
             WHERE table_schema = 'public' AND table_type = 'BASE TABLE' \
             ORDER BY table_name",
        )
        .fetch_all(&pool)
        .await
        .expect("query tables");

        for table in EXPECTED_TABLES {
            assert!(
                tables.iter().any(|t| t == table),
                "table {table} missing after sqlx::migrate!()"
            );
        }

        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT indexname \
             FROM pg_indexes \
             WHERE schemaname = 'public'",
        )
        .fetch_all(&pool)
        .await
        .expect("query indexes");

        for idx in [
            "users_username_active_uidx",
            "chats_dm_pair_uidx",
            "calls_chat_live_uidx",
            "messages_search_tsv_gin_idx",
            "messages_body_trgm_gin_idx",
        ] {
            assert!(
                indexes.iter().any(|name| name == idx),
                "index {idx} missing after sqlx::migrate!()"
            );
        }

        // Verify CHECK constraint rejects a guest with a username.
        let guest_id = uuid::Uuid::new_v4();
        let bad_guest = sqlx::query(
            "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
             VALUES ($1, 'badguest', 'Guest', NULL, 'guest', FALSE)",
        )
        .bind(guest_id)
        .execute(&pool)
        .await;
        assert!(bad_guest.is_err(), "guest with username must fail CHECK");

        // Verify valid registered user and partial unique index on lower(username).
        let user_a = uuid::Uuid::new_v4();
        let user_b = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
             VALUES ($1, 'alice', 'Alice', 'hash', 'registered', TRUE)",
        )
        .bind(user_a)
        .execute(&pool)
        .await
        .expect("insert alice");

        let dup_user = sqlx::query(
            "INSERT INTO users (id, username, display_name, password_hash, kind, is_admin) \
             VALUES ($1, 'alice', 'Alice 2', 'hash', 'registered', FALSE)",
        )
        .bind(user_b)
        .execute(&pool)
        .await;
        assert!(
            dup_user.is_err(),
            "duplicate active username must violate partial unique index"
        );
    }

    #[tokio::test]
    async fn compression_layer_compresses_json_and_skips_binary_routes() {
        use axum::http::header::{ACCEPT_ENCODING, CONTENT_ENCODING};
        use sha2::{Digest, Sha256};
        use std::net::SocketAddr;
        use std::sync::Arc;

        let releases_dir =
            std::env::temp_dir().join(format!("rudis-compression-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&releases_dir).unwrap();

        let artifact_name = "rudis-0.3.1-windows-x64.zip";
        let artifact_bytes = vec![b'A'; 4096];
        std::fs::write(releases_dir.join(artifact_name), &artifact_bytes).unwrap();
        let artifact_sha = hex_lower(&Sha256::digest(&artifact_bytes));

        let manifest_json = serde_json::json!({
            "schema_version": 1,
            "version": "0.3.1",
            "min_supported_version": "0.1.0",
            "published_at": "2027-01-02T00:00:00Z",
            "release_notes": "Stage 4 compression layer test release notes padded to exceed 256 bytes cleanly across JSON endpoints.",
            "targets": {
                "windows-x86_64": {
                    "url": format!("/api/v1/updates/artifacts/{artifact_name}"),
                    "sha256": artifact_sha,
                    "size_bytes": artifact_bytes.len()
                }
            }
        });
        let manifest_bytes = serde_json::to_vec_pretty(&manifest_json).unwrap();
        assert!(manifest_bytes.len() > 256);
        std::fs::write(releases_dir.join("manifest.json"), &manifest_bytes).unwrap();

        let mut cfg = super::ServerConfig::for_test([7u8; 32], Vec::new());
        cfg.releases_dir = Some(releases_dir.clone());
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://rudis:rudis@127.0.0.1:5432/rudis_test")
            .unwrap();
        let state = super::AppState::new(
            pool,
            cfg,
            Arc::new(super::NoopLiveKitClient { healthy: true }),
            Arc::new(super::NoopEventHub),
        )
        .unwrap();

        let listener = super::bind_tcp_listener(SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let app = super::build_router(state);
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .no_gzip()
            .no_zstd()
            .build()
            .unwrap();

        // 1. JSON route (> 256 bytes) with Accept-Encoding: zstd is zstd-compressed.
        let zstd_resp = client
            .get(format!("http://{addr}/api/v1/updates/manifest"))
            .header(ACCEPT_ENCODING, "zstd")
            .send()
            .await
            .unwrap();
        assert_eq!(zstd_resp.status(), reqwest::StatusCode::OK);
        assert_eq!(
            zstd_resp
                .headers()
                .get(CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("zstd")
        );
        let compressed_body = zstd_resp.bytes().await.unwrap();
        let decompressed = zstd::stream::decode_all(compressed_body.as_ref()).unwrap();
        assert_eq!(decompressed, manifest_bytes);

        // 2. JSON route (> 256 bytes) with Accept-Encoding: gzip is gzip-compressed.
        let gzip_resp = client
            .get(format!("http://{addr}/api/v1/updates/manifest"))
            .header(ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .unwrap();
        assert_eq!(gzip_resp.status(), reqwest::StatusCode::OK);
        assert_eq!(
            gzip_resp
                .headers()
                .get(CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );

        // 3. Small JSON route (< 256 bytes, /healthz) is NOT compressed.
        let health_resp = client
            .get(format!("http://{addr}/healthz"))
            .header(ACCEPT_ENCODING, "gzip, zstd")
            .send()
            .await
            .unwrap();
        assert_eq!(health_resp.status(), reqwest::StatusCode::OK);
        assert!(health_resp.headers().get(CONTENT_ENCODING).is_none());

        // 4. Binary route (/api/v1/updates/artifacts/{filename}) is NOT compressed even for
        // highly compressible 4 KiB payload and preserves exact Content-Length.
        let artifact_resp = client
            .get(format!(
                "http://{addr}/api/v1/updates/artifacts/{artifact_name}"
            ))
            .header(ACCEPT_ENCODING, "gzip, zstd")
            .send()
            .await
            .unwrap();
        assert_eq!(artifact_resp.status(), reqwest::StatusCode::OK);
        assert!(artifact_resp.headers().get(CONTENT_ENCODING).is_none());
        let raw_artifact = artifact_resp.bytes().await.unwrap();
        assert_eq!(raw_artifact.as_ref(), artifact_bytes.as_slice());

        server.abort();
        let _ = std::fs::remove_dir_all(&releases_dir);
    }

    fn hex_lower(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            use std::fmt::Write as _;
            let _ = write!(out, "{b:02x}");
        }
        out
    }
}
