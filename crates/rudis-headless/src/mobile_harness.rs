//! Local `axum` HTTP/WS harness and real `CoreRuntime` (`for_android`) driver
//! for Stage 3 mobile headless UI scenes and regression tests.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, State};
use axum::http::{StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, TimeZone, Utc};
use rudis_core::traits::{UiVideoFrame, VideoColorSpace, VideoSlot, YuvI420Frame};
use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase, CoreCommand, WsConnectionState};
use rudis_core::{
    BackoffPolicy, CallFsmConfig, CoreRuntime, CoreRuntimeConfig, CountingUiWaker,
    InMemorySecretStore, InMemoryStorage, MockMediaEngine, NoopNotificationSink,
};
use rudis_proto::{
    AttachmentDto, AttachmentKind, AuthResponse, AuthTokensDto, CallDto, CallKind,
    CallParticipantDto, CallParticipantState, CallStatus, CallSummaryDto, CallTokenResponse,
    ChatDto, ChatKind, ChatMemberDto, ChatMemberRole, ChatSyncSummary, ClientWsFrame,
    GifCategoriesResponse, GifItemDto, GifSearchResponse, MessageDto, MessagesPageResponse,
    ReactionDto, ServerInfoDto, ServerWsFrame, StartCallResponse, StickerSearchResponse, UserDto,
    UserKind, WsTicketResponse,
};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use uuid::Uuid;

/// Deterministic IDs shared across the mobile headless harness and scenes.
pub const ME_USER_ID: Uuid = Uuid::from_u128(0x3000_0001);
pub const OLEG_USER_ID: Uuid = Uuid::from_u128(0x3000_0002);
pub const ALEX_USER_ID: Uuid = Uuid::from_u128(0x3000_0003);
pub const MAKS_USER_ID: Uuid = Uuid::from_u128(0x3000_0004);

pub const GROUP_CHAT_ID: Uuid = Uuid::from_u128(0x3000_0010);
pub const DM_OLEG_CHAT_ID: Uuid = Uuid::from_u128(0x3000_0020);
pub const GROUP_DEV_CHAT_ID: Uuid = Uuid::from_u128(0x3000_0011);
pub const DM_ALEX_CHAT_ID: Uuid = Uuid::from_u128(0x3000_0021);

pub const GROUP_CALL_ID: Uuid = Uuid::from_u128(0x3000_0100);
pub const DM_CALL_ID: Uuid = Uuid::from_u128(0x3000_0101);
pub const PHOTO_ATTACHMENT_ID: Uuid = Uuid::from_u128(0x3000_0200);

const HARNESS_TIMEOUT: Duration = Duration::from_secs(10);

/// RAII temporary directory under `std::env::temp_dir()` without external crates.
pub struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    pub fn new(prefix: &str) -> Result<Self, String> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&path)
            .map_err(|e| format!("failed to create temp dir {}: {e}", path.display()))?;
        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn fixed_time(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2027, 1, 1, hour, minute, 0)
        .single()
        .unwrap_or_else(Utc::now)
}

/// Encodes a deterministic gradient/pattern RGBA8 image into valid PNG bytes.
pub fn encode_synthetic_png(
    width: u32,
    height: u32,
    base_rgb: [u8; 3],
    accent_rgb: [u8; 3],
) -> Result<Vec<u8>, String> {
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| "synthetic PNG dimensions overflow".to_string())?;
    let mut rgba = vec![0_u8; pixel_count];
    for y in 0..height {
        for x in 0..width {
            let idx = ((y as usize) * (width as usize) + (x as usize)) * 4;
            let checker = ((x / 16) + (y / 16)) % 2 == 0;
            let gx = if width > 1 {
                (x * 255) / (width - 1)
            } else {
                0
            } as u8;
            let gy = if height > 1 {
                (y * 255) / (height - 1)
            } else {
                0
            } as u8;
            let rgb = if checker { base_rgb } else { accent_rgb };
            rgba[idx] = rgb[0].saturating_add(gx / 6);
            rgba[idx + 1] = rgb[1].saturating_add(gy / 6);
            rgba[idx + 2] = rgb[2].saturating_add((gx ^ gy) / 8);
            rgba[idx + 3] = 255;
        }
    }
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, width, height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc
            .write_header()
            .map_err(|e| format!("png header error: {e}"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| format!("png write error: {e}"))?;
    }
    Ok(out)
}

/// Builds a deterministic planar YUV 4:2:0 (I420) video frame for GPU YUV shaders.
pub fn sample_i420_video_frame(
    slot: VideoSlot,
    version: u64,
    width: u32,
    height: u32,
) -> UiVideoFrame {
    let w = width.max(2) & !1;
    let h = height.max(2) & !1;
    let y_len = (w as usize) * (h as usize);
    let uv_w = (w / 2) as usize;
    let uv_h = (h / 2) as usize;
    let uv_len = uv_w * uv_h;

    let mut y_plane = vec![0_u8; y_len];
    for row in 0..(h as usize) {
        for col in 0..(w as usize) {
            let luma = 50 + ((row * 140) / (h as usize)) + ((col * 40) / (w as usize));
            y_plane[row * (w as usize) + col] = luma.min(235) as u8;
        }
    }
    let mut u_plane = vec![128_u8; uv_len];
    let mut v_plane = vec![128_u8; uv_len];
    for row in 0..uv_h {
        for col in 0..uv_w {
            let idx = row * uv_w + col;
            let stripe = ((col / 8) + (row / 8)) % 2 == 0;
            u_plane[idx] = if stripe { 168 } else { 96 };
            v_plane[idx] = if stripe { 104 } else { 176 };
        }
    }

    UiVideoFrame {
        slot,
        version,
        width: w,
        height: h,
        premul_rgba: Arc::from([]),
        yuv_i420: Some(Arc::new(YuvI420Frame {
            width: w,
            height: h,
            y: Arc::from(y_plane),
            u: Arc::from(u_plane),
            v: Arc::from(v_plane),
            color_space: VideoColorSpace::Bt709Limited,
        })),
        rotation_deg: 0,
        mirror: false,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[derive(Clone)]
struct HarnessState {
    me: UserDto,
    chats: Vec<ChatDto>,
    group_messages: Vec<MessageDto>,
    avatar_png: Arc<Vec<u8>>,
    avatar_hash: String,
    photo_png: Arc<Vec<u8>>,
    active_calls: Vec<CallSummaryDto>,
}

impl HarnessState {
    fn build() -> Result<Self, String> {
        let avatar_png = Arc::new(encode_synthetic_png(64, 64, [42, 132, 224], [24, 88, 172])?);
        let avatar_hash = sha256_hex(&avatar_png);
        let photo_png = Arc::new(encode_synthetic_png(
            320,
            200,
            [38, 152, 128],
            [218, 128, 56],
        )?);

        let me = UserDto {
            id: ME_USER_ID,
            username: Some("sergey".to_owned()),
            display_name: "Сергей".to_owned(),
            kind: UserKind::Registered,
            is_admin: true,
            disabled_at: None,
            created_at: fixed_time(8, 0),
            last_seen_at: Some(fixed_time(18, 45)),
            avatar_hash: Some(avatar_hash.clone()),
        };

        let members = vec![
            ChatMemberDto {
                user_id: ME_USER_ID,
                username: Some("sergey".to_owned()),
                display_name: "Сергей".to_owned(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Owner,
                online: true,
                joined_at: fixed_time(9, 0),
                last_seen_at: Some(fixed_time(18, 45)),
                avatar_hash: Some(avatar_hash.clone()),
            },
            ChatMemberDto {
                user_id: OLEG_USER_ID,
                username: Some("oleg".to_owned()),
                display_name: "Олег".to_owned(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: fixed_time(9, 5),
                last_seen_at: Some(fixed_time(18, 44)),
                avatar_hash: Some(avatar_hash.clone()),
            },
            ChatMemberDto {
                user_id: ALEX_USER_ID,
                username: Some("alex".to_owned()),
                display_name: "Алексей".to_owned(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: fixed_time(9, 10),
                last_seen_at: Some(fixed_time(18, 40)),
                avatar_hash: Some(avatar_hash.clone()),
            },
            ChatMemberDto {
                user_id: MAKS_USER_ID,
                username: None,
                display_name: "Макс".to_owned(),
                kind: UserKind::Guest,
                role: ChatMemberRole::Member,
                online: false,
                joined_at: fixed_time(9, 20),
                last_seen_at: Some(fixed_time(17, 15)),
                avatar_hash: None,
            },
        ];

        let group_call = CallSummaryDto {
            id: GROUP_CALL_ID,
            chat_id: GROUP_CHAT_ID,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_by: OLEG_USER_ID,
            started_at: fixed_time(18, 30),
            participants: vec![
                CallParticipantDto {
                    user_id: OLEG_USER_ID,
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: true,
                    joined_at: Some(fixed_time(18, 30)),
                },
                CallParticipantDto {
                    user_id: ALEX_USER_ID,
                    state: CallParticipantState::Joined,
                    muted: true,
                    deafened: false,
                    camera_on: false,
                    joined_at: Some(fixed_time(18, 31)),
                },
            ],
        };

        let dm_call = CallSummaryDto {
            id: DM_CALL_ID,
            chat_id: DM_OLEG_CHAT_ID,
            kind: CallKind::Dm,
            status: CallStatus::Ringing,
            started_by: OLEG_USER_ID,
            started_at: fixed_time(18, 44),
            participants: vec![CallParticipantDto {
                user_id: OLEG_USER_ID,
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: true,
                joined_at: Some(fixed_time(18, 44)),
            }],
        };

        let group_messages = build_group_messages(photo_png.len() as i64);
        let last_group_msg = group_messages.last().cloned();

        let chats = vec![
            ChatDto {
                id: GROUP_CHAT_ID,
                kind: ChatKind::Group,
                title: Some("Игровая и код".to_owned()),
                members: members.clone(),
                last_msg_seq: group_messages.len() as i64,
                last_event_seq: group_messages.len() as i64,
                last_read_seq: group_messages.len() as i64,
                unread_count: 0,
                muted_until: None,
                last_message: last_group_msg,
                active_call: Some(group_call.clone()),
                created_at: fixed_time(9, 0),
            },
            ChatDto {
                id: DM_OLEG_CHAT_ID,
                kind: ChatKind::Dm,
                title: None,
                members: vec![members[0].clone(), members[1].clone()],
                last_msg_seq: 4,
                last_event_seq: 4,
                last_read_seq: 2,
                unread_count: 2,
                muted_until: None,
                last_message: Some(MessageDto {
                    id: Uuid::from_u128(0x3000_0301),
                    chat_id: DM_OLEG_CHAT_ID,
                    seq: 4,
                    sender_id: OLEG_USER_ID,
                    client_msg_id: Uuid::from_u128(0x3000_0401),
                    reply_to_id: None,
                    body: "Пойдём в голос? Проверю видео 120 Гц".to_owned(),
                    attachments: Vec::new(),
                    reactions: Vec::new(),
                    created_at: fixed_time(18, 43),
                    edited_at: None,
                    deleted_at: None,
                }),
                active_call: Some(dm_call.clone()),
                created_at: fixed_time(9, 30),
            },
            ChatDto {
                id: GROUP_DEV_CHAT_ID,
                kind: ChatKind::Group,
                title: Some("Домашний сервер".to_owned()),
                members: vec![members[0].clone(), members[1].clone(), members[2].clone()],
                last_msg_seq: 3,
                last_event_seq: 3,
                last_read_seq: 3,
                unread_count: 0,
                muted_until: None,
                last_message: Some(MessageDto {
                    id: Uuid::from_u128(0x3000_0302),
                    chat_id: GROUP_DEV_CHAT_ID,
                    seq: 3,
                    sender_id: ALEX_USER_ID,
                    client_msg_id: Uuid::from_u128(0x3000_0402),
                    reply_to_id: None,
                    body: "GLES 3.0 и 16 KB ELF собраны чисто".to_owned(),
                    attachments: Vec::new(),
                    reactions: Vec::new(),
                    created_at: fixed_time(18, 20),
                    edited_at: None,
                    deleted_at: None,
                }),
                active_call: None,
                created_at: fixed_time(10, 0),
            },
            ChatDto {
                id: DM_ALEX_CHAT_ID,
                kind: ChatKind::Dm,
                title: None,
                members: vec![members[0].clone(), members[2].clone()],
                last_msg_seq: 2,
                last_event_seq: 2,
                last_read_seq: 2,
                unread_count: 0,
                muted_until: None,
                last_message: Some(MessageDto {
                    id: Uuid::from_u128(0x3000_0303),
                    chat_id: DM_ALEX_CHAT_ID,
                    seq: 2,
                    sender_id: ALEX_USER_ID,
                    client_msg_id: Uuid::from_u128(0x3000_0403),
                    reply_to_id: None,
                    body: "Ок, до вечера!".to_owned(),
                    attachments: Vec::new(),
                    reactions: Vec::new(),
                    created_at: fixed_time(17, 50),
                    edited_at: None,
                    deleted_at: None,
                }),
                active_call: None,
                created_at: fixed_time(10, 30),
            },
        ];

        Ok(Self {
            me,
            chats,
            group_messages,
            avatar_png,
            avatar_hash,
            photo_png,
            active_calls: vec![group_call, dm_call],
        })
    }
}

fn build_group_messages(photo_bytes: i64) -> Vec<MessageDto> {
    let mut messages = Vec::with_capacity(28);
    let sample_lines = [
        "Доброе утро! Начинаем прогон Stage 3 Android 🚀",
        "Проверил 120 Гц OverScroller — скролл держит кадр",
        "GLES 3.0 атлас и аватары грузятся без чёрных квадратов",
        "Оцените скрин нового экрана звонка 🔥",
        "Да, в ландшафте видео-плитка и PiP смотрятся чётко 🎉",
    ];
    for i in 1..=26_i64 {
        let sender_id = match i % 3 {
            0 => ME_USER_ID,
            1 => OLEG_USER_ID,
            _ => ALEX_USER_ID,
        };
        let line = sample_lines[(i as usize) % sample_lines.len()];
        let body = format!("#{i}: {line}");
        let mut attachments = Vec::new();
        let mut reactions = Vec::new();
        if i == 25 {
            attachments.push(AttachmentDto {
                id: PHOTO_ATTACHMENT_ID,
                chat_id: GROUP_CHAT_ID,
                uploader_id: OLEG_USER_ID,
                kind: AttachmentKind::Image,
                original_filename: "android_build_preview.png".to_owned(),
                mime_type: "image/png".to_owned(),
                size_bytes: photo_bytes,
                width: Some(320),
                height: Some(200),
                thumbhash: None,
                sha256: None,
                source_gif_key: None,
                created_at: fixed_time(18, 41),
            });
            reactions.push(ReactionDto {
                emoji: "🔥".to_owned(),
                user_ids: vec![ME_USER_ID, ALEX_USER_ID],
            });
        }
        messages.push(MessageDto {
            id: Uuid::from_u128(0x3000_1000 + i as u128),
            chat_id: GROUP_CHAT_ID,
            seq: i,
            sender_id,
            client_msg_id: Uuid::from_u128(0x3000_2000 + i as u128),
            reply_to_id: if i == 26 {
                Some(Uuid::from_u128(0x3000_1000 + 25))
            } else {
                None
            },
            body,
            attachments,
            reactions,
            created_at: fixed_time(18, (15 + i as u32).min(59)),
            edited_at: None,
            deleted_at: None,
        });
    }
    messages
}

async fn route_server_info() -> Json<ServerInfoDto> {
    Json(ServerInfoDto {
        server_name: "Домашний сервер".to_owned(),
        require_invite_code: true,
        allow_guest_join: true,
        max_attachment_bytes: 100 * 1024 * 1024,
        proto_version: 1,
    })
}

async fn route_login(State(state): State<Arc<HarnessState>>) -> Json<AuthResponse> {
    Json(AuthResponse {
        user: state.me.clone(),
        tokens: AuthTokensDto {
            access_token: "mobile-harness-access-token".to_owned(),
            refresh_token: "mobile-harness-refresh-token".to_owned(),
            expires_in_secs: 3600,
            session_id: Uuid::from_u128(0x3000_9999),
        },
    })
}

async fn route_logout() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn route_ws_ticket() -> Json<WsTicketResponse> {
    Json(WsTicketResponse {
        ticket: "mobile-harness-ws-ticket".to_owned(),
        expires_in_secs: 60,
    })
}

async fn route_ws(
    ws: WebSocketUpgrade,
    State(state): State<Arc<HarnessState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(mut socket: WebSocket, state: Arc<HarnessState>) {
    let summaries: Vec<ChatSyncSummary> = state
        .chats
        .iter()
        .map(|c| ChatSyncSummary {
            chat_id: c.id,
            last_event_seq: c.last_event_seq,
            last_msg_seq: c.last_msg_seq,
            unread_count: c.unread_count,
            resync_required: false,
        })
        .collect();
    let online_user_ids = vec![ME_USER_ID, OLEG_USER_ID, ALEX_USER_ID];

    while let Some(Ok(msg)) = socket.recv().await {
        let WsMessage::Text(text) = msg else {
            continue;
        };
        let Ok(frame) = serde_json::from_str::<ClientWsFrame>(&text) else {
            continue;
        };
        let reply = match frame {
            ClientWsFrame::Hello { .. } => Some(ServerWsFrame::HelloAck {
                chats: summaries.clone(),
                online_user_ids: online_user_ids.clone(),
                active_calls: state.active_calls.clone(),
                negotiated_capabilities: Vec::new(),
            }),
            ClientWsFrame::Ping { seq } => Some(ServerWsFrame::Pong { seq }),
            ClientWsFrame::Typing { .. } | ClientWsFrame::CallPeerTelemetry { .. } => None,
        };
        if let Some(frame) = reply
            && let Ok(encoded) = serde_json::to_string(&frame)
            && socket.send(WsMessage::Text(encoded.into())).await.is_err()
        {
            break;
        }
    }
}

async fn route_list_chats(State(state): State<Arc<HarnessState>>) -> Json<Vec<ChatDto>> {
    Json(state.chats.clone())
}

async fn route_list_messages(
    AxumPath(chat_id): AxumPath<Uuid>,
    State(state): State<Arc<HarnessState>>,
) -> Json<MessagesPageResponse> {
    let messages = if chat_id == GROUP_CHAT_ID {
        state.group_messages.clone()
    } else {
        state
            .chats
            .iter()
            .find(|c| c.id == chat_id)
            .and_then(|c| c.last_message.clone())
            .into_iter()
            .collect()
    };
    Json(MessagesPageResponse {
        messages,
        has_more_before: false,
        has_more_after: false,
    })
}

async fn route_user_avatar(State(state): State<Arc<HarnessState>>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "image/png")],
        state.avatar_png.as_ref().clone(),
    )
}

async fn route_attachment(State(state): State<Arc<HarnessState>>) -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "image/png")],
        state.photo_png.as_ref().clone(),
    )
}

async fn route_trending_gifs() -> Json<GifSearchResponse> {
    Json(GifSearchResponse {
        configured: true,
        items: vec![
            GifItemDto {
                id: "gif_party".to_owned(),
                title: "Party 🎉".to_owned(),
                gif_url: "https://media.local/party.gif".to_owned(),
                preview_url: "https://media.local/party-preview.gif".to_owned(),
                width: 240,
                height: 180,
            },
            GifItemDto {
                id: "gif_fire".to_owned(),
                title: "Fire 🔥".to_owned(),
                gif_url: "https://media.local/fire.gif".to_owned(),
                preview_url: "https://media.local/fire-preview.gif".to_owned(),
                width: 240,
                height: 180,
            },
        ],
        has_next: false,
        next_page: 2,
    })
}

async fn route_gif_categories() -> Json<GifCategoriesResponse> {
    Json(GifCategoriesResponse {
        configured: true,
        categories: Vec::new(),
    })
}

async fn route_trending_stickers() -> Json<StickerSearchResponse> {
    Json(StickerSearchResponse {
        configured: true,
        items: Vec::new(),
        has_next: false,
        next_page: 2,
    })
}

async fn route_join_call(AxumPath(call_id): AxumPath<Uuid>) -> Json<CallTokenResponse> {
    Json(CallTokenResponse {
        call_id,
        livekit_url: "wss://livekit.harness.local".to_owned(),
        token: "harness-livekit-token".to_owned(),
        expires_in_secs: 3600,
    })
}

async fn route_start_call(AxumPath(chat_id): AxumPath<Uuid>) -> Json<StartCallResponse> {
    Json(StartCallResponse {
        call: CallDto {
            id: GROUP_CALL_ID,
            chat_id,
            kind: CallKind::Group,
            status: CallStatus::Active,
            livekit_room: "room-mobile-harness".to_owned(),
            started_by: ME_USER_ID,
            started_at: fixed_time(18, 30),
            activated_at: Some(fixed_time(18, 30)),
            ended_at: None,
            end_reason: None,
            participants: vec![CallParticipantDto {
                user_id: ME_USER_ID,
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: true,
                joined_at: Some(fixed_time(18, 30)),
            }],
        },
        livekit_url: "wss://livekit.harness.local".to_owned(),
        token: "harness-livekit-token".to_owned(),
        expires_in_secs: 3600,
    })
}

/// Running local `axum` harness server with background Tokio runtime thread.
pub struct MobileHarnessServer {
    base_url: String,
    avatar_hash: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MobileHarnessServer {
    pub fn start() -> Result<Self, String> {
        let state = Arc::new(HarnessState::build()?);
        let avatar_hash = state.avatar_hash.clone();
        let (addr_tx, addr_rx) = std::sync::mpsc::channel::<Result<SocketAddr, String>>();
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let thread = std::thread::Builder::new()
            .name("rudis-mobile-harness".to_owned())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = addr_tx.send(Err(format!("tokio runtime error: {e}")));
                        return;
                    }
                };
                rt.block_on(async move {
                    let listener = match TcpListener::bind("127.0.0.1:0").await {
                        Ok(l) => l,
                        Err(e) => {
                            let _ = addr_tx.send(Err(format!("bind error: {e}")));
                            return;
                        }
                    };
                    let addr = match listener.local_addr() {
                        Ok(a) => a,
                        Err(e) => {
                            let _ = addr_tx.send(Err(format!("local_addr error: {e}")));
                            return;
                        }
                    };
                    let router = Router::new()
                        .route("/api/v1/server/info", get(route_server_info))
                        .route("/api/v1/auth/login", post(route_login))
                        .route("/api/v1/auth/logout", post(route_logout))
                        .route("/api/v1/ws-ticket", post(route_ws_ticket))
                        .route("/api/v1/ws", get(route_ws))
                        .route("/api/v1/chats", get(route_list_chats))
                        .route("/api/v1/chats/{chat_id}/messages", get(route_list_messages))
                        .route("/api/v1/users/{id}/avatar", get(route_user_avatar))
                        .route("/api/v1/attachments/{id}", get(route_attachment))
                        .route("/api/v1/gifs/trending", get(route_trending_gifs))
                        .route("/api/v1/gifs/categories", get(route_gif_categories))
                        .route("/api/v1/stickers/trending", get(route_trending_stickers))
                        .route("/api/v1/chats/{chat_id}/calls", post(route_start_call))
                        .route("/api/v1/calls/{call_id}/join", post(route_join_call))
                        .with_state(state);
                    let _ = addr_tx.send(Ok(addr));
                    let _ = axum::serve(listener, router)
                        .with_graceful_shutdown(async {
                            let _ = shutdown_rx.await;
                        })
                        .await;
                });
            })
            .map_err(|e| format!("failed to spawn mobile harness thread: {e}"))?;

        let addr = addr_rx
            .recv_timeout(HARNESS_TIMEOUT)
            .map_err(|e| format!("harness startup channel failed: {e}"))??;
        Ok(Self {
            base_url: format!("http://{addr}"),
            avatar_hash,
            shutdown_tx: Some(shutdown_tx),
            thread: Some(thread),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn avatar_hash(&self) -> &str {
        &self.avatar_hash
    }
}

impl Drop for MobileHarnessServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Real `CoreRuntime` (`for_android`) client connected to [`MobileHarnessServer`].
pub struct MobileHarnessClient {
    server: MobileHarnessServer,
    runtime: CoreRuntime,
    snapshots: tokio::sync::watch::Receiver<Arc<AppStateSnapshot>>,
}

impl MobileHarnessClient {
    pub fn start() -> Result<Self, String> {
        let server = MobileHarnessServer::start()?;
        let mut config = CoreRuntimeConfig::for_android(
            "Android Headless Pixel".to_owned(),
            Some(server.base_url().to_owned()),
            "Android 15 (API 35)".to_owned(),
        );
        config.call_fsm = CallFsmConfig::default();
        config.ws_backoff = BackoffPolicy {
            base_ms: 40,
            max_ms: 150,
            jitter_ratio: 0.1,
        };
        let storage = Arc::new(InMemoryStorage::new());
        let secrets = Arc::new(InMemorySecretStore::new());
        let media = Arc::new(MockMediaEngine::new());
        let notifications = Arc::new(NoopNotificationSink);
        let waker = Arc::new(CountingUiWaker::new());
        let runtime =
            CoreRuntime::with_config(storage, secrets, media, notifications, waker, config)?;
        let snapshots = runtime.subscribe_snapshots();
        Ok(Self {
            server,
            runtime,
            snapshots,
        })
    }

    pub fn base_url(&self) -> &str {
        self.server.base_url()
    }

    pub fn send(&self, cmd: CoreCommand) -> Result<(), String> {
        if self.runtime.send_command(cmd) {
            Ok(())
        } else {
            Err("CoreRuntime command channel closed".to_owned())
        }
    }

    pub fn snapshot(&self) -> AppStateSnapshot {
        (**self.snapshots.borrow()).clone()
    }

    pub fn wait_for<F>(&self, label: &str, mut predicate: F) -> Result<AppStateSnapshot, String>
    where
        F: FnMut(&AppStateSnapshot) -> bool,
    {
        let deadline = Instant::now() + HARNESS_TIMEOUT;
        loop {
            let snap = self.snapshot();
            if predicate(&snap) {
                return Ok(snap);
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "timed out waiting for {label}; auth={:?} ws={:?} chats={}",
                    snap.auth_phase,
                    snap.ws_state,
                    snap.chats.len()
                ));
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    /// Probes server info before auth for the `mobile-auth` scene.
    pub fn probe_server_info(&self) -> Result<AppStateSnapshot, String> {
        self.send(CoreCommand::ProbeServerInfo {
            server_url: self.base_url().to_owned(),
        })?;
        self.wait_for("server info", |s| s.server_info.is_some())
    }

    /// Logs in against the local harness and waits for WS + chats + active calls.
    pub fn login_and_sync(&self) -> Result<AppStateSnapshot, String> {
        self.send(CoreCommand::Login {
            server_url: self.base_url().to_owned(),
            username: "sergey".to_owned(),
            password: "harness-password".to_owned(),
        })?;
        self.wait_for("authenticated + ws connected + chats", |s| {
            s.auth_phase == AuthPhase::Authenticated
                && s.ws_state == WsConnectionState::Connected
                && s.chats.len() >= 4
                && !s.active_calls_by_chat.is_empty()
        })
    }

    /// Selects the group chat and loads messages, avatar, and photo attachment.
    pub fn load_group_chat_with_media(&self) -> Result<AppStateSnapshot, String> {
        self.send(CoreCommand::SelectChat {
            chat_id: Some(GROUP_CHAT_ID),
        })?;
        let _ = self.wait_for("group chat messages", |s| {
            s.selected_chat_id == Some(GROUP_CHAT_ID) && s.messages.len() >= 20
        })?;
        let avatar_hash = self.server.avatar_hash().to_owned();
        self.send(CoreCommand::RequestImagePreview {
            attachment_id: PHOTO_ATTACHMENT_ID,
            user_initiated: false,
        })?;
        self.send(CoreCommand::RequestUserAvatar {
            user_id: OLEG_USER_ID,
            avatar_hash: avatar_hash.clone(),
        })?;
        self.send(CoreCommand::RequestUserAvatar {
            user_id: ME_USER_ID,
            avatar_hash: avatar_hash.clone(),
        })?;
        self.wait_for("decoded attachment + avatars", |s| {
            s.decoded_images.contains_key(&PHOTO_ATTACHMENT_ID)
                && s.avatar_images
                    .contains_key(&(OLEG_USER_ID, avatar_hash.clone()))
                && s.avatar_images
                    .contains_key(&(ME_USER_ID, avatar_hash.clone()))
        })
    }
}
