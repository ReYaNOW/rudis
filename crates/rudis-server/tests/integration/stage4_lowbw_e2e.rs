//! End-to-end ultra-low-bandwidth (`12-15 KB/s`, `250-400 ms` RTT, half-open TCP drops)
//! acceptance tests exercising real `rudis-core` and `rudis-server` + Postgres + `WsHub`.
//!
//! Run with:
//! `DATABASE_URL=postgres://... cargo test -p rudis-server --test integration stage4_lowbw_e2e -- --ignored --test-threads=2`

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use reqwest::header::{
    ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, ETAG, RANGE,
};
use reqwest::{Client, StatusCode};
use rudis_core::network_mode::{NetworkModeController, PROBE_TIMEOUT, ProbeReason};
use rudis_core::{
    AppStateSnapshot, AuthPhase, BackoffPolicy, CallFsmConfig, CoreCommand, CoreRuntime,
    CoreRuntimeConfig, CountingUiWaker, EffectiveNetworkMode, HttpClient, InMemorySecretStore,
    InMemoryStorage, MemoryPartFileStorage, MockMediaEngine, NetworkModePreference,
    NetworkTransportClass, NoopNotificationSink, ResumableDownloadSpec, SessionTokens,
    WsConnectionState,
};
use rudis_proto::{
    AttachmentUploadMode, AuthResponse, ChatDto, ChatKind, ClientWsFrame, CreateGroupRequest,
    MessageDto, MessagesPageResponse, RegisterRequest, ResumableUploadChunkResponse,
    ResumableUploadInitRequest, ResumableUploadInitResponse, SendMessageRequest, ServerWsFrame,
    WS_CAP_ZSTD_V1, WsTicketResponse,
};
use rudis_server::config::{NoopLiveKitClient, ServerConfig, init_crypto_provider};
use rudis_server::ws_codec::{WS_ZSTD_PREFIX_SINGLE, decompress_zstd_bounded};
use rudis_server::ws_hub::{WsHub, WsHubConfig};
use rudis_server::{AppState, bootstrap_db, build_router};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio_tungstenite::tungstenite::Message as TungMessage;
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Deterministic local TCP shaper/proxy (12-15 KB/s token bucket + RTT + half-open)
// ---------------------------------------------------------------------------

struct ShapedTcpProxy {
    addr: SocketAddr,
    base_url: String,
    bytes_per_sec: Arc<AtomicU64>,
    rtt_ms: Arc<AtomicU64>,
    half_open: Arc<AtomicBool>,
    drop_notify: Arc<Notify>,
    bytes_c2s: Arc<AtomicU64>,
    bytes_s2c: Arc<AtomicU64>,
}

impl ShapedTcpProxy {
    async fn start(upstream: SocketAddr, bytes_per_sec: u64, rtt_ms: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind shaped tcp proxy");
        let addr = listener.local_addr().expect("proxy local addr");

        let bps = Arc::new(AtomicU64::new(bytes_per_sec));
        let rtt = Arc::new(AtomicU64::new(rtt_ms));
        let half_open = Arc::new(AtomicBool::new(false));
        let drop_notify = Arc::new(Notify::new());
        let bytes_c2s = Arc::new(AtomicU64::new(0));
        let bytes_s2c = Arc::new(AtomicU64::new(0));

        let accept_bps = Arc::clone(&bps);
        let accept_rtt = Arc::clone(&rtt);
        let accept_half_open = Arc::clone(&half_open);
        let accept_drop = Arc::clone(&drop_notify);
        let accept_c2s = Arc::clone(&bytes_c2s);
        let accept_s2c = Arc::clone(&bytes_s2c);

        tokio::spawn(async move {
            loop {
                let Ok((inbound, _)) = listener.accept().await else {
                    break;
                };
                let _ = inbound.set_nodelay(true);

                let bps = Arc::clone(&accept_bps);
                let rtt = Arc::clone(&accept_rtt);
                let half_open = Arc::clone(&accept_half_open);
                let drop_signal = Arc::clone(&accept_drop);
                let c2s = Arc::clone(&accept_c2s);
                let s2c = Arc::clone(&accept_s2c);

                tokio::spawn(async move {
                    // If half-open is active on connect, hold the socket open without forwarding.
                    while half_open.load(Ordering::SeqCst) {
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                            _ = drop_signal.notified() => return,
                        }
                    }

                    let Ok(outbound) = TcpStream::connect(upstream).await else {
                        return;
                    };
                    let _ = outbound.set_nodelay(true);

                    let (in_r, in_w) = inbound.into_split();
                    let (out_r, out_w) = outbound.into_split();

                    let c2s_fut = relay_shaped(
                        in_r,
                        out_w,
                        Arc::clone(&bps),
                        Arc::clone(&rtt),
                        Arc::clone(&half_open),
                        Arc::clone(&drop_signal),
                        c2s,
                    );
                    let s2c_fut = relay_shaped(out_r, in_w, bps, rtt, half_open, drop_signal, s2c);

                    tokio::select! {
                        _ = c2s_fut => {}
                        _ = s2c_fut => {}
                    }
                });
            }
        });

        Self {
            addr,
            base_url: format!("http://{addr}"),
            bytes_per_sec: bps,
            rtt_ms: rtt,
            half_open,
            drop_notify,
            bytes_c2s,
            bytes_s2c,
        }
    }

    fn ws_url(&self) -> String {
        format!("ws://{}/api/v1/ws", self.addr)
    }

    fn set_half_open(&self, enabled: bool) {
        self.half_open.store(enabled, Ordering::SeqCst);
    }

    fn drop_active_connections(&self) {
        self.drop_notify.notify_waiters();
    }

    fn restore_after_half_open(&self) {
        self.half_open.store(false, Ordering::SeqCst);
        self.drop_notify.notify_waiters();
    }

    fn set_bandwidth(&self, bytes_per_sec: u64, rtt_ms: u64) {
        self.bytes_per_sec.store(bytes_per_sec, Ordering::SeqCst);
        self.rtt_ms.store(rtt_ms, Ordering::SeqCst);
    }

    fn total_bytes_c2s(&self) -> u64 {
        self.bytes_c2s.load(Ordering::Relaxed)
    }

    fn total_bytes_s2c(&self) -> u64 {
        self.bytes_s2c.load(Ordering::Relaxed)
    }
}

async fn relay_shaped<R, W>(
    mut reader: R,
    mut writer: W,
    bytes_per_sec: Arc<AtomicU64>,
    rtt_ms: Arc<AtomicU64>,
    half_open: Arc<AtomicBool>,
    drop_signal: Arc<Notify>,
    counter: Arc<AtomicU64>,
) where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = [0u8; 1024];
    let mut tokens: f64 = 2048.0;
    let mut last_refill = Instant::now();
    let mut last_flight = Instant::now() - Duration::from_secs(1);

    loop {
        while half_open.load(Ordering::SeqCst) {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                _ = drop_signal.notified() => return,
            }
        }

        let n = tokio::select! {
            res = reader.read(&mut buf) => match res {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            },
            _ = drop_signal.notified() => return,
        };

        while half_open.load(Ordering::SeqCst) {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                _ = drop_signal.notified() => return,
            }
        }

        // Inject one-way latency (RTT / 2) at the start of each new request/response flight.
        let rtt = rtt_ms.load(Ordering::Relaxed);
        if rtt > 0 && last_flight.elapsed() >= Duration::from_millis(25) {
            let one_way = Duration::from_millis(rtt / 2);
            tokio::select! {
                _ = tokio::time::sleep(one_way) => {}
                _ = drop_signal.notified() => return,
            }
        }
        last_flight = Instant::now();

        // Token-bucket bandwidth pacing (bytes/sec, capped burst = 2048 B).
        let bps = bytes_per_sec.load(Ordering::Relaxed);
        if bps > 0 {
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(last_refill).as_secs_f64();
            last_refill = now;
            tokens = (tokens + elapsed * (bps as f64)).min(2048.0);
            if tokens < n as f64 {
                let deficit = (n as f64) - tokens;
                let wait = Duration::from_secs_f64(deficit / (bps as f64));
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = drop_signal.notified() => return,
                }
                last_refill = Instant::now();
                tokens = 0.0;
            } else {
                tokens -= n as f64;
            }
        }

        while half_open.load(Ordering::SeqCst) {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                _ = drop_signal.notified() => return,
            }
        }

        let write_res = tokio::select! {
            res = writer.write_all(&buf[..n]) => res,
            _ = drop_signal.notified() => return,
        };
        if write_res.is_err() {
            return;
        }
        counter.fetch_add(n as u64, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Test server + CoreRuntime harness
// ---------------------------------------------------------------------------

struct LowBwServer {
    addr: SocketAddr,
    base_url: String,
    static_invite: String,
    storage_dir: PathBuf,
    releases_dir: Option<PathBuf>,
    client: Client,
}

impl Drop for LowBwServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.storage_dir);
        if let Some(ref dir) = self.releases_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

impl LowBwServer {
    async fn start(pool: PgPool, with_releases: bool) -> Self {
        init_crypto_provider();
        let storage_dir =
            std::env::temp_dir().join(format!("rudis-stage4-lowbw-storage-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&storage_dir).expect("create storage dir");

        let releases_dir = if with_releases {
            let dir = std::env::temp_dir()
                .join(format!("rudis-stage4-lowbw-releases-{}", Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("create releases dir");
            Some(dir)
        } else {
            None
        };

        let mut cfg = ServerConfig::for_test([0x6Bu8; 32], Vec::new());
        cfg.storage_dir = storage_dir.clone();
        cfg.releases_dir = releases_dir.clone();

        let ws_hub = Arc::new(WsHub::with_config(pool.clone(), WsHubConfig::default()));
        let state = AppState::with_ws_hub(
            pool.clone(),
            cfg,
            Arc::new(NoopLiveKitClient { healthy: true }),
            ws_hub,
        )
        .expect("build AppState");
        bootstrap_db(&pool, &state.keys)
            .await
            .expect("bootstrap_db");

        let row = sqlx::query(
            "SELECT static_invite_code_encrypted, static_invite_nonce \
             FROM server_settings WHERE id = 1",
        )
        .fetch_one(&pool)
        .await
        .expect("load static invite");
        let ct: Vec<u8> = row.try_get("static_invite_code_encrypted").expect("ct");
        let nonce: Vec<u8> = row.try_get("static_invite_nonce").expect("nonce");
        let static_invite = state
            .keys
            .decrypt_invite(&ct, &nonce)
            .expect("decrypt static invite");

        let app = build_router(state);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test server");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });

        let client = Client::builder()
            .no_proxy()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .pool_max_idle_per_host(0)
            .build()
            .expect("build reqwest client");

        Self {
            addr,
            base_url: format!("http://{addr}"),
            static_invite,
            storage_dir,
            releases_dir,
            client,
        }
    }

    async fn register_user_at(&self, base_url: &str, prefix: &str) -> AuthResponse {
        let suffix = Uuid::new_v4().simple().to_string();
        let req = RegisterRequest {
            username: format!("{prefix}_{}", &suffix[..8]),
            password: "strong-password-123".to_owned(),
            display_name: format!("{prefix} User"),
            invite_code: Some(self.static_invite.clone()),
            device_label: "stage4-lowbw-e2e".to_owned(),
        };
        let resp = self
            .client
            .post(format!("{base_url}/api/v1/auth/register"))
            .json(&req)
            .send()
            .await
            .expect("register request");
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json::<AuthResponse>().await.expect("auth response")
    }

    async fn create_group_at(
        &self,
        base_url: &str,
        token: &str,
        title: &str,
        member_ids: Vec<Uuid>,
    ) -> ChatDto {
        let req = CreateGroupRequest {
            title: title.to_owned(),
            member_ids,
        };
        let resp = self
            .client
            .post(format!("{base_url}/api/v1/chats/group"))
            .bearer_auth(token)
            .json(&req)
            .send()
            .await
            .expect("create group");
        assert_eq!(resp.status(), StatusCode::CREATED);
        resp.json::<ChatDto>().await.expect("chat dto")
    }
}

struct CoreTestClient {
    runtime: CoreRuntime,
    snapshots: watch::Receiver<Arc<AppStateSnapshot>>,
}

impl CoreTestClient {
    fn spawn(label: &str) -> Self {
        let config = CoreRuntimeConfig {
            call_fsm: CallFsmConfig::default(),
            ws_backoff: BackoffPolicy {
                base_ms: 80,
                max_ms: 250,
                jitter_ratio: 0.1,
            },
            device_label: label.to_owned(),
            ..CoreRuntimeConfig::default()
        };
        let storage = Arc::new(InMemoryStorage::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        let media = Arc::new(MockMediaEngine::new());
        let notifications = Arc::new(NoopNotificationSink);
        let waker = Arc::new(CountingUiWaker::new());
        let runtime =
            CoreRuntime::with_config(storage, secrets, media, notifications, waker, config)
                .expect("spawn CoreRuntime");
        let snapshots = runtime.subscribe_snapshots();
        Self { runtime, snapshots }
    }

    fn send(&self, cmd: CoreCommand) {
        assert!(self.runtime.send_command(cmd), "CoreRuntime channel closed");
    }

    async fn wait_for<F>(
        &mut self,
        timeout: Duration,
        description: &str,
        mut predicate: F,
    ) -> AppStateSnapshot
    where
        F: FnMut(&AppStateSnapshot) -> bool,
    {
        {
            let current = (**self.snapshots.borrow()).clone();
            if predicate(&current) {
                return current;
            }
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                let latest = (**self.snapshots.borrow()).clone();
                panic!(
                    "timed out waiting for {description}; auth={:?} ws={:?} banner={:?} err={:?}",
                    latest.auth_phase, latest.ws_state, latest.status_banner, latest.auth_error
                );
            }
            match tokio::time::timeout(remaining, self.snapshots.changed()).await {
                Ok(Ok(())) => {
                    let current = (**self.snapshots.borrow()).clone();
                    if predicate(&current) {
                        return current;
                    }
                }
                Ok(Err(_)) => panic!("snapshot channel closed waiting for {description}"),
                Err(_) => {
                    let latest = (**self.snapshots.borrow()).clone();
                    panic!(
                        "timed out waiting for {description}; auth={:?} ws={:?} banner={:?} err={:?}",
                        latest.auth_phase, latest.ws_state, latest.status_banner, latest.auth_error
                    );
                }
            }
        }
    }
}

async fn connect_test_pool() -> PgPool {
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set for DB tests");
    PgPool::connect(&url).await.expect("connect postgres")
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

// ---------------------------------------------------------------------------
// 1. 12 KB/s + 250 ms RTT: ws_zstd_v1 negotiation, zstd frames & REST resync
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn e2e_12kbps_ws_zstd_resync_and_text_priority_under_250ms_rtt() {
    let pool = connect_test_pool().await;
    let srv = LowBwServer::start(pool, false).await;
    let proxy = ShapedTcpProxy::start(srv.addr, 12_000, 250).await;

    let alice = srv.register_user_at(&proxy.base_url, "zstd_a").await;
    let bob = srv.register_user_at(&proxy.base_url, "zstd_b").await;
    let chat = srv
        .create_group_at(
            &proxy.base_url,
            &alice.tokens.access_token,
            "12KBps Zstd Chat",
            vec![bob.user.id],
        )
        .await;

    // Obtain WS ticket for Bob via the 12 KB/s 250 ms RTT proxy.
    let ticket_resp = srv
        .client
        .post(format!("{}/api/v1/ws-ticket", proxy.base_url))
        .bearer_auth(&bob.tokens.access_token)
        .send()
        .await
        .expect("ws ticket request");
    assert_eq!(ticket_resp.status(), StatusCode::OK);
    let ticket = ticket_resp
        .json::<WsTicketResponse>()
        .await
        .expect("ws ticket json");

    // Connect WebSocket through the shaped 12 KB/s proxy and negotiate ws_zstd_v1.
    let (mut ws, _) = tokio_tungstenite::connect_async(proxy.ws_url())
        .await
        .expect("connect WS through 12 KB/s proxy");
    let hello = ClientWsFrame::Hello {
        ticket: ticket.ticket,
        cursors: Default::default(),
        capabilities: vec![WS_CAP_ZSTD_V1.to_owned()],
    };
    ws.send(TungMessage::Text(
        serde_json::to_string(&hello)
            .expect("serialize hello")
            .into(),
    ))
    .await
    .expect("send Hello");

    let ack_msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
        .await
        .expect("HelloAck timeout")
        .expect("ws stream open")
        .expect("ws frame ok");
    let ack_text = match ack_msg {
        TungMessage::Text(t) => t.to_string(),
        other => panic!("expected Text HelloAck, got {other:?}"),
    };
    let ack_frame: ServerWsFrame = serde_json::from_str(&ack_text).expect("parse HelloAck");
    match ack_frame {
        ServerWsFrame::HelloAck {
            negotiated_capabilities,
            ..
        } => {
            assert!(
                negotiated_capabilities.iter().any(|c| c == WS_CAP_ZSTD_V1),
                "server must negotiate ws_zstd_v1, got {negotiated_capabilities:?}"
            );
        }
        other => panic!("expected HelloAck, got {other:?}"),
    }

    // Alice sends 4 text messages (including a highly compressible >300 B message).
    let long_body = "stage4-lowbw-zstd-text-priority ".repeat(14);
    let sent_bodies = vec![
        "msg-1 short priority".to_owned(),
        long_body.clone(),
        "msg-3 follow-up".to_owned(),
        "msg-4 tail check ".repeat(12),
    ];

    for body in &sent_bodies {
        let req = SendMessageRequest {
            body: body.clone(),
            reply_to_id: None,
            attachment_ids: Vec::new(),
            client_msg_id: Uuid::new_v4(),
        };
        let resp = srv
            .client
            .post(format!(
                "{}/api/v1/chats/{}/messages",
                proxy.base_url, chat.id
            ))
            .bearer_auth(&alice.tokens.access_token)
            .json(&req)
            .send()
            .await
            .expect("send message through 12 KB/s proxy");
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    // Bob receives all 4 messages over ws_zstd_v1; verify zstd binary compression fired.
    let mut received_bodies = Vec::new();
    let mut binary_zstd_frames = 0usize;
    let mut total_compressed_wire = 0usize;
    let mut total_uncompressed_json = 0usize;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while received_bodies.len() < sent_bodies.len() {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let next = tokio::time::timeout(rem, ws.next())
            .await
            .expect("timed out waiting for WS MessageCreated")
            .expect("ws stream ended")
            .expect("ws frame error");

        let frame: ServerWsFrame = match next {
            TungMessage::Binary(bin) => {
                assert!(
                    !bin.is_empty() && bin[0] == WS_ZSTD_PREFIX_SINGLE,
                    "expected 0x01 ws_zstd_v1 binary frame"
                );
                binary_zstd_frames += 1;
                total_compressed_wire += bin.len();
                let raw = decompress_zstd_bounded(&bin[1..]).expect("decompress zstd ws frame");
                total_uncompressed_json += raw.len();
                serde_json::from_slice(&raw).expect("parse decompressed ServerWsFrame")
            }
            TungMessage::Text(txt) => serde_json::from_str(&txt).expect("parse text ServerWsFrame"),
            TungMessage::Ping(p) => {
                let _ = ws.send(TungMessage::Pong(p)).await;
                continue;
            }
            _ => continue,
        };

        if let ServerWsFrame::MessageCreated { message, .. } = frame
            && message.chat_id == chat.id
        {
            received_bodies.push(message.body);
        }
    }

    assert_eq!(received_bodies, sent_bodies);
    assert!(
        binary_zstd_frames >= 2,
        "expected >= 2 binary ws_zstd_v1 compressed frames, got {binary_zstd_frames}"
    );
    assert!(
        total_compressed_wire < total_uncompressed_json,
        "zstd wire ({total_compressed_wire} B) must be smaller than raw JSON ({total_uncompressed_json} B)"
    );

    // REST resync over the 12 KB/s proxy returns all 4 messages in order.
    let resync_resp = srv
        .client
        .get(format!(
            "{}/api/v1/chats/{}/messages?limit=20",
            proxy.base_url, chat.id
        ))
        .bearer_auth(&bob.tokens.access_token)
        .send()
        .await
        .expect("REST resync");
    assert_eq!(resync_resp.status(), StatusCode::OK);
    let page = resync_resp
        .json::<MessagesPageResponse>()
        .await
        .expect("messages page");
    let rest_bodies: Vec<String> = page.messages.iter().map(|m| m.body.clone()).collect();
    for expected in &sent_bodies {
        assert!(
            rest_bodies.contains(expected),
            "REST resync missing message {expected}"
        );
    }
    assert!(proxy.total_bytes_c2s() > 0);
    assert!(proxy.total_bytes_s2c() > 0);
}

// ---------------------------------------------------------------------------
// 2. 12 KB/s half-open TCP recovery & per-chat FIFO outbox delivery
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn e2e_12kbps_half_open_tcp_recovery_and_outbox_fifo_delivery() {
    let pool = connect_test_pool().await;
    let srv = LowBwServer::start(pool, false).await;
    let proxy = ShapedTcpProxy::start(srv.addr, 12_000, 250).await;

    let mut alice = CoreTestClient::spawn("alice-half-open");
    let mut bob = CoreTestClient::spawn("bob-half-open");
    let suffix = Uuid::new_v4().simple().to_string();

    alice.send(CoreCommand::Register {
        server_url: proxy.base_url.clone(),
        username: format!("ho_a_{}", &suffix[..8]),
        display_name: "Alice HalfOpen".to_owned(),
        password: "AlicePassword123!".to_owned(),
        invite_code: Some(srv.static_invite.clone()),
    });
    bob.send(CoreCommand::Register {
        server_url: proxy.base_url.clone(),
        username: format!("ho_b_{}", &suffix[..8]),
        display_name: "Bob HalfOpen".to_owned(),
        password: "BobPassword123!".to_owned(),
        invite_code: Some(srv.static_invite.clone()),
    });

    let alice_snap = alice
        .wait_for(
            Duration::from_secs(15),
            "alice registered + WS connected",
            |s| {
                s.auth_phase == AuthPhase::Authenticated
                    && s.ws_state == WsConnectionState::Connected
                    && s.me.is_some()
            },
        )
        .await;
    let bob_snap = bob
        .wait_for(
            Duration::from_secs(15),
            "bob registered + WS connected",
            |s| {
                s.auth_phase == AuthPhase::Authenticated
                    && s.ws_state == WsConnectionState::Connected
                    && s.me.is_some()
            },
        )
        .await;
    let bob_id = bob_snap.me.expect("bob user").id;
    let _alice_id = alice_snap.me.expect("alice user").id;

    alice.send(CoreCommand::CreateGroup {
        title: "HalfOpen FIFO Squad".to_owned(),
        member_ids: vec![bob_id],
    });
    let group_snap = alice
        .wait_for(Duration::from_secs(15), "group created", |s| {
            s.chats
                .iter()
                .any(|c| c.kind == ChatKind::Group && c.title == "HalfOpen FIFO Squad")
        })
        .await;
    let group_id = group_snap
        .chats
        .iter()
        .find(|c| c.title == "HalfOpen FIFO Squad")
        .expect("group")
        .id;

    bob.wait_for(Duration::from_secs(15), "bob sees group", |s| {
        s.chats.iter().any(|c| c.id == group_id)
    })
    .await;

    alice.send(CoreCommand::SelectChat {
        chat_id: Some(group_id),
    });
    bob.send(CoreCommand::SelectChat {
        chat_id: Some(group_id),
    });
    alice
        .wait_for(Duration::from_secs(10), "alice selected group", |s| {
            s.selected_chat_id == Some(group_id)
        })
        .await;
    bob.wait_for(Duration::from_secs(10), "bob selected group", |s| {
        s.selected_chat_id == Some(group_id)
    })
    .await;

    // Let initial SelectChat message fetch settle before engaging half-open blackout.
    tokio::time::sleep(Duration::from_millis(400)).await;

    // Engage half-open blackout: TCP sockets stay open, zero bytes forwarded.
    proxy.set_half_open(true);

    // Queue 4 ordered messages in Alice's outbox while the link is half-open.
    let fifo_bodies = ["fifo-01", "fifo-02", "fifo-03", "fifo-04"];
    for body in fifo_bodies {
        alice.send(CoreCommand::SendMessage {
            chat_id: group_id,
            body: body.to_owned(),
            reply_to_id: None,
            attachment_ids: Vec::new(),
        });
    }

    // Wait for Alice's CoreRuntime to detect the half-open TCP failure via WS ping timeout
    // (10s ping interval + 20s pong timeout = ~30s).
    alice
        .wait_for(
            Duration::from_secs(45),
            "alice detects half-open disconnect",
            |s| s.ws_state != WsConnectionState::Connected,
        )
        .await;

    // Restore proxy (severs wedged half-open sockets and accepts fresh connections at 12 KB/s).
    proxy.restore_after_half_open();

    // Alice and Bob must reconnect and deliver all 4 messages in strict FIFO order without dupes.
    alice
        .wait_for(Duration::from_secs(20), "alice WS reconnected", |s| {
            s.ws_state == WsConnectionState::Connected
        })
        .await;
    let bob_final = bob
        .wait_for(
            Duration::from_secs(35),
            "bob received all 4 FIFO messages",
            |s| {
                s.ws_state == WsConnectionState::Connected
                    && fifo_bodies
                        .iter()
                        .all(|b| s.messages.iter().any(|m| m.body == *b))
            },
        )
        .await;

    let observed: Vec<&str> = bob_final
        .messages
        .iter()
        .filter(|m| m.body.starts_with("fifo-"))
        .map(|m| m.body.as_str())
        .collect();
    assert_eq!(
        observed,
        fifo_bodies.to_vec(),
        "outbox messages must arrive in strict per-chat FIFO order with zero duplicates"
    );
}

// ---------------------------------------------------------------------------
// 3. 15 KB/s resumable chunked upload + HTTP Range 206 resume after drop
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn e2e_12kbps_range_download_and_chunked_upload_resume_after_drop() {
    let pool = connect_test_pool().await;
    let srv = LowBwServer::start(pool, false).await;
    let proxy = ShapedTcpProxy::start(srv.addr, 15_000, 250).await;

    let alice = srv.register_user_at(&proxy.base_url, "res_a").await;
    let bob = srv.register_user_at(&proxy.base_url, "res_b").await;
    let chat = srv
        .create_group_at(
            &proxy.base_url,
            &alice.tokens.access_token,
            "Resumable 15KBps Chat",
            vec![bob.user.id],
        )
        .await;

    // 24 KiB deterministic binary payload (fast enough at 15 KB/s while multi-chunk).
    let payload: Vec<u8> = (0..24_576u32)
        .map(|i| ((i * 37 + 13) % 251) as u8)
        .collect();
    let expected_sha = sha256_hex(&payload);
    let client_upload_id = Uuid::new_v4();

    // 1. Init resumable upload through the 15 KB/s proxy.
    let init_req = ResumableUploadInitRequest {
        client_upload_id,
        mode: AttachmentUploadMode::File,
        filename: "stage4-lowbw-payload.bin".to_owned(),
        mime_type: "application/octet-stream".to_owned(),
        total_bytes: payload.len() as i64,
        sha256_expected: Some(expected_sha.clone()),
    };
    let init_resp = srv
        .client
        .post(format!(
            "{}/api/v1/chats/{}/uploads/init",
            proxy.base_url, chat.id
        ))
        .bearer_auth(&alice.tokens.access_token)
        .json(&init_req)
        .send()
        .await
        .expect("upload init");
    assert_eq!(init_resp.status(), StatusCode::CREATED);
    let init: ResumableUploadInitResponse = init_resp.json().await.expect("init json");
    assert_eq!(init.received_bytes, 0);

    // 2. Upload first half (12 KiB).
    let split = 12_288usize;
    let chunk1_resp = srv
        .client
        .put(format!(
            "{}/api/v1/uploads/{}/chunk?offset=0",
            proxy.base_url, init.upload_id
        ))
        .bearer_auth(&alice.tokens.access_token)
        .body(payload[..split].to_vec())
        .send()
        .await
        .expect("chunk 1");
    assert_eq!(chunk1_resp.status(), StatusCode::OK);
    let chunk1: ResumableUploadChunkResponse = chunk1_resp.json().await.expect("chunk1 json");
    assert_eq!(chunk1.received_bytes, split as i64);

    // 3. Simulate mid-upload connection drop, then re-init with same client_upload_id.
    proxy.drop_active_connections();
    let resume_init_resp = srv
        .client
        .post(format!(
            "{}/api/v1/chats/{}/uploads/init",
            proxy.base_url, chat.id
        ))
        .bearer_auth(&alice.tokens.access_token)
        .json(&init_req)
        .send()
        .await
        .expect("resume init");
    assert_eq!(resume_init_resp.status(), StatusCode::OK);
    let resume_init: ResumableUploadInitResponse =
        resume_init_resp.json().await.expect("resume init json");
    assert_eq!(resume_init.upload_id, init.upload_id);
    assert_eq!(resume_init.received_bytes, split as i64);

    // 4. Upload second half from received_bytes and complete.
    let chunk2_resp = srv
        .client
        .put(format!(
            "{}/api/v1/uploads/{}/chunk?offset={}",
            proxy.base_url, init.upload_id, resume_init.received_bytes
        ))
        .bearer_auth(&alice.tokens.access_token)
        .body(payload[split..].to_vec())
        .send()
        .await
        .expect("chunk 2");
    assert_eq!(chunk2_resp.status(), StatusCode::OK);
    let chunk2: ResumableUploadChunkResponse = chunk2_resp.json().await.expect("chunk2 json");
    assert_eq!(chunk2.received_bytes, payload.len() as i64);

    let complete_resp = srv
        .client
        .post(format!(
            "{}/api/v1/uploads/{}/complete",
            proxy.base_url, init.upload_id
        ))
        .bearer_auth(&alice.tokens.access_token)
        .send()
        .await
        .expect("upload complete");
    assert_eq!(complete_resp.status(), StatusCode::CREATED);
    let attachment: rudis_proto::AttachmentDto = complete_resp.json().await.expect("attachment");
    assert_eq!(attachment.size_bytes, payload.len() as i64);

    // Attach to a message so Bob can download via RBAC.
    let msg_resp = srv
        .client
        .post(format!(
            "{}/api/v1/chats/{}/messages",
            proxy.base_url, chat.id
        ))
        .bearer_auth(&alice.tokens.access_token)
        .json(&SendMessageRequest {
            body: "resumable file attached".to_owned(),
            reply_to_id: None,
            attachment_ids: vec![attachment.id],
            client_msg_id: Uuid::new_v4(),
        })
        .send()
        .await
        .expect("attach message");
    assert_eq!(msg_resp.status(), StatusCode::CREATED);
    let _msg: MessageDto = msg_resp.json().await.expect("message dto");

    // 5. Bob downloads first 8 KiB via Range, simulates drop, then resumes via rudis-core
    //    HttpClient::download_attachment_resumable over the 15 KB/s proxy.
    let part_prefix = 8192usize;
    let first_range = srv
        .client
        .get(format!(
            "{}/api/v1/attachments/{}",
            proxy.base_url, attachment.id
        ))
        .bearer_auth(&bob.tokens.access_token)
        .header(RANGE, format!("bytes=0-{}", part_prefix - 1))
        .send()
        .await
        .expect("initial range get");
    assert_eq!(first_range.status(), StatusCode::PARTIAL_CONTENT);
    let etag = first_range
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let first_bytes = first_range.bytes().await.expect("first range bytes");
    assert_eq!(first_bytes.len(), part_prefix);

    proxy.drop_active_connections();

    let part_storage = MemoryPartFileStorage::new();
    let part_key = "stage4-range-resume.part";
    let final_key = "stage4-range-resume.bin";
    rudis_core::PartFileStorage::append_chunk(&part_storage, part_key, &first_bytes)
        .expect("seed partial file");
    if let Some(ref tag) = etag {
        rudis_core::PartFileStorage::write_meta(&part_storage, part_key, tag.as_bytes())
            .expect("seed etag meta");
    }

    let core_http = HttpClient::new(&proxy.base_url).expect("core HttpClient");
    core_http
        .set_tokens(Some(SessionTokens {
            access_token: bob.tokens.access_token.clone(),
            refresh_token: bob.tokens.refresh_token.clone(),
            expires_in_secs: bob.tokens.expires_in_secs,
            session_id: bob.tokens.session_id,
        }))
        .await;

    let mut progress_updates = 0usize;
    let outcome = core_http
        .download_attachment_resumable(
            &ResumableDownloadSpec {
                attachment_id: attachment.id,
                part_key,
                dest_rel_path: final_key,
                expected_sha256: Some(&expected_sha),
                if_range_etag: etag.as_deref(),
                max_allowed_bytes: (payload.len() as u64) + 4096,
            },
            &part_storage,
            |_done, _total| {
                progress_updates += 1;
            },
        )
        .await
        .expect("resumable download through 15 KB/s proxy");
    assert_eq!(
        outcome.resumed_from_bytes, part_prefix as u64,
        "download must resume from 8 KiB partial file"
    );
    assert_eq!(outcome.total_bytes, payload.len() as u64);
    assert_eq!(outcome.sha256_hex, expected_sha);
    assert!(progress_updates > 0);

    let committed = part_storage
        .read_committed(final_key)
        .expect("committed final file");
    assert_eq!(sha256_hex(&committed), expected_sha);
    assert_eq!(committed, payload);

    // 6. Negative cases: unsatisfiable Range -> 416; unknown/foreign upload_id -> 404.
    let bad_range = srv
        .client
        .get(format!(
            "{}/api/v1/attachments/{}",
            proxy.base_url, attachment.id
        ))
        .bearer_auth(&bob.tokens.access_token)
        .header(RANGE, "bytes=999999-1000000")
        .send()
        .await
        .expect("bad range");
    assert_eq!(bad_range.status(), StatusCode::RANGE_NOT_SATISFIABLE);

    let unknown_upload = srv
        .client
        .put(format!(
            "{}/api/v1/uploads/{}/chunk?offset=0",
            proxy.base_url,
            Uuid::new_v4()
        ))
        .bearer_auth(&bob.tokens.access_token)
        .body(vec![1u8; 16])
        .send()
        .await
        .expect("unknown upload chunk");
    assert_eq!(unknown_upload.status(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------------------
// 4. 12 KB/s network probe fail-closed (Survival) vs direct fast probe (Normal)
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn e2e_12kbps_network_probe_fail_closed_and_fast_probe_normal() {
    let pool = connect_test_pool().await;
    let srv = LowBwServer::start(pool, false).await;
    let proxy = ShapedTcpProxy::start(srv.addr, 12_000, 250).await;

    let user = srv.register_user_at(&srv.base_url, "probe_u").await;

    // Raw HTTP contract check on GET /api/v1/network/probe (uncompressed, 36864 B, no-store).
    let raw_probe = srv
        .client
        .get(format!("{}/api/v1/network/probe", srv.base_url))
        .bearer_auth(&user.tokens.access_token)
        .header(ACCEPT_ENCODING, "zstd, gzip")
        .send()
        .await
        .expect("raw probe");
    assert_eq!(raw_probe.status(), StatusCode::OK);
    assert_eq!(
        raw_probe
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some("36864")
    );
    assert_eq!(
        raw_probe
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(
        raw_probe.headers().get(CONTENT_ENCODING).is_none(),
        "/api/v1/network/probe must never be compressed"
    );
    let raw_bytes = raw_probe.bytes().await.expect("probe bytes");
    assert_eq!(raw_bytes.len(), 36_864);

    // A) Through 12 KB/s proxy: 36 KiB cannot finish in 1.2 s -> fail-closed Survival.
    let slow_http = HttpClient::new(&proxy.base_url).expect("slow HttpClient");
    slow_http
        .set_tokens(Some(SessionTokens {
            access_token: user.tokens.access_token.clone(),
            refresh_token: user.tokens.refresh_token.clone(),
            expires_in_secs: user.tokens.expires_in_secs,
            session_id: user.tokens.session_id,
        }))
        .await;

    let mut slow_ctrl =
        NetworkModeController::new(NetworkModePreference::Auto, NetworkTransportClass::Cellular);
    let t0 = Instant::now();
    let start_tr = slow_ctrl.on_call_starting(t0);
    assert_eq!(start_tr.start_probe, Some(ProbeReason::CellularCallStart));
    assert_eq!(start_tr.effective_mode, EffectiveNetworkMode::Survival);

    let slow_res = slow_http.network_probe(PROBE_TIMEOUT).await;
    assert!(
        slow_res.is_err(),
        "36 KiB probe over 12 KB/s proxy must exceed 1.2s timeout, got {slow_res:?}"
    );
    let slow_final = slow_ctrl.on_probe_result(
        ProbeReason::CellularCallStart,
        slow_res.map_err(|_| ()),
        Instant::now(),
    );
    assert_eq!(slow_final.effective_mode, EffectiveNetworkMode::Survival);
    assert!(!slow_final.probe_pending);

    // B) Directly against server (no shaper): 36 KiB finishes well under 1.2 s -> Normal.
    let fast_http = HttpClient::new(&srv.base_url).expect("fast HttpClient");
    fast_http
        .set_tokens(Some(SessionTokens {
            access_token: user.tokens.access_token.clone(),
            refresh_token: user.tokens.refresh_token.clone(),
            expires_in_secs: user.tokens.expires_in_secs,
            session_id: user.tokens.session_id,
        }))
        .await;

    let mut fast_ctrl =
        NetworkModeController::new(NetworkModePreference::Auto, NetworkTransportClass::Cellular);
    let fast_start = fast_ctrl.on_call_starting(Instant::now());
    assert_eq!(fast_start.start_probe, Some(ProbeReason::CellularCallStart));

    let fast_res = fast_http
        .network_probe(PROBE_TIMEOUT)
        .await
        .expect("direct probe must succeed");
    assert_eq!(fast_res.bytes_received, 36_864);
    assert!(fast_res.elapsed <= PROBE_TIMEOUT);

    let fast_final =
        fast_ctrl.on_probe_result(ProbeReason::CellularCallStart, Ok(fast_res), Instant::now());
    assert_eq!(fast_final.effective_mode, EffectiveNetworkMode::Normal);
    assert!(!fast_final.probe_pending);

    // Exercise set_bandwidth helper so it's verified cleanly.
    proxy.set_bandwidth(15_000, 300);
}

// ---------------------------------------------------------------------------
// 5. CompressionLayer preserves Range 206, updater artifacts & network probe
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "requires DATABASE_URL"]
async fn e2e_compression_layer_preserves_range_206_and_updater_content_length() {
    let pool = connect_test_pool().await;
    let srv = LowBwServer::start(pool, true).await;

    let releases_dir = srv.releases_dir.as_ref().expect("releases_dir configured");
    let artifact_name = "rudis-0.4.0-linux-x86_64.zip";
    let artifact_bytes = vec![b'Z'; 4096];
    std::fs::write(releases_dir.join(artifact_name), &artifact_bytes).expect("write artifact");
    let artifact_sha = sha256_hex(&artifact_bytes);

    let manifest_json = serde_json::json!({
        "schema_version": 1,
        "version": "0.4.0",
        "min_supported_version": "0.1.0",
        "published_at": "2027-01-02T00:00:00Z",
        "release_notes": "Stage 4 compression invariant E2E check release notes padded comfortably beyond 256 bytes so zstd/gzip compression engages on JSON.",
        "targets": {
            "linux-x86_64": {
                "url": format!("/api/v1/updates/artifacts/{artifact_name}"),
                "sha256": artifact_sha,
                "size_bytes": artifact_bytes.len()
            }
        }
    });
    let manifest_bytes = serde_json::to_vec_pretty(&manifest_json).expect("manifest bytes");
    std::fs::write(releases_dir.join("manifest.json"), &manifest_bytes).expect("write manifest");

    let alice = srv.register_user_at(&srv.base_url, "cmp_a").await;
    let chat = srv
        .create_group_at(
            &srv.base_url,
            &alice.tokens.access_token,
            "Cmp Chat",
            vec![],
        )
        .await;

    // Upload a highly compressible 2 KiB attachment.
    let att_payload = vec![b'A'; 2048];
    let form = reqwest::multipart::Form::new().part(
        "file",
        reqwest::multipart::Part::bytes(att_payload.clone())
            .file_name("compressible.txt")
            .mime_str("text/plain")
            .expect("mime"),
    );
    let up_resp = srv
        .client
        .post(format!(
            "{}/api/v1/chats/{}/attachments?mode=file",
            srv.base_url, chat.id
        ))
        .bearer_auth(&alice.tokens.access_token)
        .multipart(form)
        .send()
        .await
        .expect("upload attachment");
    assert_eq!(up_resp.status(), StatusCode::CREATED);
    let att: rudis_proto::AttachmentDto = up_resp.json().await.expect("attachment dto");

    // 1. JSON endpoint (> 256 B) IS compressed with zstd when Accept-Encoding: zstd, gzip.
    let manifest_resp = srv
        .client
        .get(format!("{}/api/v1/updates/manifest", srv.base_url))
        .header(ACCEPT_ENCODING, "zstd, gzip")
        .send()
        .await
        .expect("manifest get");
    assert_eq!(manifest_resp.status(), StatusCode::OK);
    let enc = manifest_resp
        .headers()
        .get(CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok());
    assert!(
        matches!(enc, Some("zstd" | "gzip")),
        "JSON manifest must be compressed, got Content-Encoding={enc:?}"
    );

    // 2. HTTP Range (206 Partial Content) on attachment is NEVER compressed and keeps exact Content-Length: 100.
    let range_resp = srv
        .client
        .get(format!("{}/api/v1/attachments/{}", srv.base_url, att.id))
        .bearer_auth(&alice.tokens.access_token)
        .header(ACCEPT_ENCODING, "zstd, gzip")
        .header(RANGE, "bytes=0-99")
        .send()
        .await
        .expect("range get");
    assert_eq!(range_resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        range_resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some("100")
    );
    assert_eq!(
        range_resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        Some("bytes 0-99/2048")
    );
    assert!(
        range_resp.headers().get(CONTENT_ENCODING).is_none(),
        "HTTP Range 206 must never carry Content-Encoding"
    );
    let range_bytes = range_resp.bytes().await.expect("range body");
    assert_eq!(range_bytes.as_ref(), &att_payload[..100]);

    // 3. Updater artifact endpoint is NEVER compressed and preserves exact Content-Length.
    let art_resp = srv
        .client
        .get(format!(
            "{}/api/v1/updates/artifacts/{artifact_name}",
            srv.base_url
        ))
        .header(ACCEPT_ENCODING, "zstd, gzip")
        .send()
        .await
        .expect("artifact get");
    assert_eq!(art_resp.status(), StatusCode::OK);
    assert_eq!(
        art_resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some("4096")
    );
    assert!(
        art_resp.headers().get(CONTENT_ENCODING).is_none(),
        "updater artifact must never carry Content-Encoding"
    );
    let raw_art = art_resp.bytes().await.expect("artifact body");
    assert_eq!(raw_art.as_ref(), artifact_bytes.as_slice());

    // 4. Network probe endpoint is NEVER compressed and preserves exact Content-Length: 36864.
    let probe_resp = srv
        .client
        .get(format!("{}/api/v1/network/probe", srv.base_url))
        .bearer_auth(&alice.tokens.access_token)
        .header(ACCEPT_ENCODING, "zstd, gzip")
        .send()
        .await
        .expect("probe get");
    assert_eq!(probe_resp.status(), StatusCode::OK);
    assert_eq!(
        probe_resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some("36864")
    );
    assert!(
        probe_resp.headers().get(CONTENT_ENCODING).is_none(),
        "network probe must never carry Content-Encoding"
    );
}
