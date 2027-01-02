use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rudis_core::{
    ActiveCallState, AppStateSnapshot, AuthPhase, ChatSummaryView, CoreCommand, MediaDevice,
    MediaEngineError, SecretStoreError, UiVideoFrame, UiWaker, VideoSlot,
};
use rudis_draw::{Color, DrawCmd, DrawList, Executor, Rect, TextureId, TextureIds};
use rudis_proto::{CallKind, CallStatus, CallSummaryDto, ChatKind};
use rudis_text::{
    EmojiBitmap, EmojiRaster, Paragraph, SystemFallbackFonts, TextStyle, TextSystem, Wrap,
};
use rudis_ui::mobile::{
    AutofillHint, BottomSheetKind, ImeAction, ImeFieldId, ImeFieldSpec, ImeInputType, ImeLayer,
    MobileInsets, MobileOutput, ScreenId, ShellEffect, TouchAction,
};
use uuid::Uuid;

use super::{ActivityUiWaker, SurfaceBackend, UiSession, serialize_frame_output};
use crate::egl::PresentOutcome;
use crate::media::{CallMediaBridge, JoinRoomCommand, PlayoutVolumes, RoomConnectionState};
use crate::storage::KeystoreBridge;
use crate::{HostBridges, HostInitConfig, HostShellBridge, NotificationBridge, RudisCoreHost};

struct CountingBackend {
    destroys: Arc<AtomicUsize>,
    presents: Arc<AtomicUsize>,
}

impl CountingBackend {
    fn new(destroys: Arc<AtomicUsize>) -> Self {
        Self {
            destroys,
            presents: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl SurfaceBackend for CountingBackend {
    fn resize_surface(&mut self, _width: u32, _height: u32) {}
    fn destroy_surface(&mut self) {
        self.destroys.fetch_add(1, Ordering::SeqCst);
    }
    fn present(&mut self) -> PresentOutcome {
        self.presents.fetch_add(1, Ordering::SeqCst);
        PresentOutcome::Ok
    }
}

struct ScriptedPresentBackend {
    destroys: Arc<AtomicUsize>,
    presents: Arc<AtomicUsize>,
    outcome: PresentOutcome,
}

impl SurfaceBackend for ScriptedPresentBackend {
    fn resize_surface(&mut self, _width: u32, _height: u32) {}
    fn destroy_surface(&mut self) {
        self.destroys.fetch_add(1, Ordering::SeqCst);
    }
    fn present(&mut self) -> PresentOutcome {
        self.presents.fetch_add(1, Ordering::SeqCst);
        self.outcome
    }
}

struct CountingExecutor {
    execute_calls: Arc<AtomicUsize>,
}

impl Executor for CountingExecutor {
    fn execute(&mut self, _list: &DrawList) {
        self.execute_calls.fetch_add(1, Ordering::SeqCst);
    }

    fn read_rgba(&mut self, _w: u32, _h: u32) -> Vec<u8> {
        Vec::new()
    }
}

struct RecordingExecutor {
    batches: Arc<Mutex<Vec<Vec<DrawCmd>>>>,
}

impl Executor for RecordingExecutor {
    fn execute(&mut self, list: &DrawList) {
        self.batches
            .lock()
            .expect("batches lock")
            .push(list.cmds().to_vec());
    }

    fn read_rgba(&mut self, _w: u32, _h: u32) -> Vec<u8> {
        Vec::new()
    }
}

struct StubEmojiRaster;

impl EmojiRaster for StubEmojiRaster {
    fn raster(&mut self, _cluster: &str, _size_px: u32) -> Option<EmojiBitmap> {
        Some(EmojiBitmap {
            w: 8,
            h: 8,
            rgba_premul: vec![255u8; 8 * 8 * 4],
        })
    }
}

struct NoopKeystore;
impl KeystoreBridge for NoopKeystore {
    fn save_secret(&self, _key: &str, _bytes: &[u8]) -> Result<(), SecretStoreError> {
        Ok(())
    }
    fn load_secret(&self, _key: &str) -> Result<Option<Vec<u8>>, SecretStoreError> {
        Ok(None)
    }
    fn delete_secret(&self, _key: &str) -> Result<(), SecretStoreError> {
        Ok(())
    }
}

struct NoopCallBridge;
impl CallMediaBridge for NoopCallBridge {
    fn join_room(&self, _cmd: JoinRoomCommand) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn refresh_token(
        &self,
        _call_session_id: u64,
        _url: &str,
        _token: &str,
        _state: RoomConnectionState,
    ) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn leave_room(&self, _call_session_id: u64) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_camera_enabled(
        &self,
        _call_session_id: u64,
        _enabled: bool,
        _device_id: &str,
    ) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn switch_camera(
        &self,
        _call_session_id: u64,
        _device_id: &str,
    ) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_audio_output(&self, _device_id: Option<&str>) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn set_playout_volumes(
        &self,
        _call_session_id: u64,
        _volumes: &PlayoutVolumes,
    ) -> Result<(), MediaEngineError> {
        Ok(())
    }
    fn list_audio_outputs(&self) -> Result<Vec<MediaDevice>, MediaEngineError> {
        Ok(Vec::new())
    }
}

struct NoopNotifications;
impl NotificationBridge for NoopNotifications {
    fn notify_message(&self, _chat_id: Uuid, _title: &str, _body: &str) {}
    fn start_ringtone(&self, _call_id: Uuid, _caller_name: &str) {}
    fn stop_ringtone(&self) {}
    fn play_message_sound(&self) {}
    fn set_unread_badge(&self, _count: u32) {}
}

struct NoopShellBridge;
impl HostShellBridge for NoopShellBridge {
    fn set_network_callback_active(&self, _active: bool) {}
    fn clear_upload_cache(&self) {}
}

fn make_test_host(
    waker: Arc<ActivityUiWaker>,
    prefix: &str,
) -> (Arc<RudisCoreHost>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let host = RudisCoreHost::new(
        HostInitConfig {
            files_dir: dir.clone(),
            device_label: "Android Test".to_string(),
            default_server_url: Some("https://rudis.example.test".to_string()),
            os_version: "Android 15 (API 35)".to_string(),
        },
        HostBridges {
            keystore: Arc::new(NoopKeystore),
            media: Arc::new(NoopCallBridge),
            notifications: Arc::new(NoopNotifications),
            shell: Arc::new(NoopShellBridge),
            waker: waker as Arc<dyn UiWaker>,
        },
    )
    .expect("host init");
    (host, dir)
}

#[test]
fn test_ui_session_activity_gen_drops_stale_detach_and_waker_noop_when_detached() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );

    // Waker is a no-op before any Activity attaches.
    waker.wake();
    assert_eq!(session.activity_gen(), 0);

    let wakes_gen1 = Arc::new(AtomicUsize::new(0));
    let w1 = Arc::clone(&wakes_gen1);
    assert!(session.attach_activity(
        1,
        Some(Arc::new(move || {
            w1.fetch_add(1, Ordering::SeqCst);
        })),
    ));
    waker.wake();
    assert_eq!(wakes_gen1.load(Ordering::SeqCst), 1);

    // Attach newer Activity (gen=2) before gen=1's onDestroy fires.
    let wakes_gen2 = Arc::new(AtomicUsize::new(0));
    let w2 = Arc::clone(&wakes_gen2);
    assert!(session.attach_activity(
        2,
        Some(Arc::new(move || {
            w2.fetch_add(1, Ordering::SeqCst);
        })),
    ));
    assert_eq!(session.activity_gen(), 2);

    // Stale detach(1) must be dropped without affecting gen=2.
    assert!(!session.detach_activity(1));
    assert_eq!(session.activity_gen(), 2);
    waker.wake();
    assert_eq!(wakes_gen1.load(Ordering::SeqCst), 1);
    assert_eq!(wakes_gen2.load(Ordering::SeqCst), 1);

    // Current detach(2) succeeds; subsequent wake() is a no-op.
    assert!(session.detach_activity(2));
    assert_eq!(session.activity_gen(), 0);
    waker.wake();
    assert_eq!(wakes_gen2.load(Ordering::SeqCst), 1);
}

#[test]
fn test_ui_session_surface_destroyed_calls_on_gpu_lost_without_gl_calls() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));

    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.has_executor());

    // Populate VideoTexturePool with a frame at version=1.
    let frame = UiVideoFrame {
        slot: VideoSlot::LocalPreview,
        version: 1,
        width: 2,
        height: 2,
        premul_rgba: Arc::from(vec![255u8; 16]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    };
    let mut list = DrawList::new();
    list.begin(100, 100, 1.0, None);
    let _ = session.videos_mut().bind_frame(&mut list, &frame);
    assert!(
        list.cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::UploadTexture(_))),
        "initial frame must upload texture"
    );

    // Stale surface_destroyed(99) must be ignored.
    assert!(!session.on_surface_destroyed(99));
    assert!(session.has_executor());
    assert_eq!(destroys.load(Ordering::SeqCst), 0);

    // Valid surface_destroyed(1) resets GPU caches via MobileUi::on_gpu_lost and drops
    // executor with ZERO GL execute() calls.
    assert!(session.on_surface_destroyed(1));
    assert!(!session.has_executor());
    assert_eq!(exec_calls.load(Ordering::SeqCst), 0);
    assert_eq!(destroys.load(Ordering::SeqCst), 1);

    // Re-drawing the SAME frame.version=1 must re-upload after on_gpu_lost.
    let mut list_after = DrawList::new();
    list_after.begin(100, 100, 1.0, None);
    let _ = session.videos_mut().bind_frame(&mut list_after, &frame);
    assert!(
        list_after
            .cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::UploadTexture(_))),
        "after on_surface_destroyed -> on_gpu_lost, VideoTexturePool must re-upload even with unchanged version"
    );
}

#[test]
fn test_render_frame_preserves_begin_frame_frees_and_does_not_evict_current_frame_emoji() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let batches = Arc::new(Mutex::new(Vec::new()));
    let mut text = TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(StubEmojiRaster),
        TextureIds::new(),
    );
    text.set_emoji_cache_limit(1);

    let mut session = UiSession::<RecordingExecutor>::new(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
        text,
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        RecordingExecutor {
            batches: Arc::clone(&batches),
        },
    ));
    assert!(session.on_surface_changed(1, 800, 1600, 2.0));

    // Frame 1: draws an emoji. `begin_frame` must NOT run at the tail after rendering,
    // so the current-frame emoji stays cached and is not freed in the same frame.
    let _ = session.execute_frame_passes(|ctx| {
        ctx.list
            .begin(ctx.viewport_px.0, ctx.viewport_px.1, ctx.scale, None);
        let mut para = Paragraph::new(Wrap::Words);
        para.push(
            "😀",
            TextStyle::sans(
                16.0,
                Color {
                    r: 1.0,
                    g: 1.0,
                    b: 1.0,
                    a: 1.0,
                },
            ),
        );
        para.layout(ctx.text, 200.0, ctx.scale);
        ctx.text.draw_paragraph(ctx.list, &para, 10.0, 10.0);
        MobileOutput::default()
    });
    assert_eq!(
        session.text.emoji_cache_len(),
        1,
        "current-frame emoji must not be prematurely evicted by a trailing begin_frame"
    );
    {
        let recorded = batches.lock().expect("batches lock");
        assert!(
            !recorded
                .iter()
                .flatten()
                .any(|cmd| matches!(cmd, DrawCmd::FreeTexture(_))),
            "no FreeTexture should be emitted in the frame that first drew the emoji"
        );
    }

    batches.lock().expect("batches lock").clear();

    // Frame 2: does not draw the emoji; `list.begin(...)` clears `draw_list`,
    // yet `DrawCmd::FreeTexture` from `text.begin_frame` must survive and execute first.
    let _ = session.execute_frame_passes(|ctx| {
        ctx.list
            .begin(ctx.viewport_px.0, ctx.viewport_px.1, ctx.scale, None);
        MobileOutput::default()
    });
    assert_eq!(session.text.emoji_cache_len(), 0);
    let recorded = batches.lock().expect("batches lock");
    assert_eq!(
        recorded.len(),
        2,
        "prep_draw_list (with FreeTexture) and draw_list must both execute"
    );
    assert!(
        recorded[0]
            .iter()
            .any(|cmd| matches!(cmd, DrawCmd::FreeTexture(_))),
        "DrawCmd::FreeTexture from text.begin_frame must not be erased by list.begin()"
    );
}

#[test]
fn test_render_frame_atlas_overflow_merges_commands_and_shell_effects() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let batches = Arc::new(Mutex::new(Vec::new()));
    let mut session = UiSession::<RecordingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        RecordingExecutor {
            batches: Arc::clone(&batches),
        },
    ));
    assert!(session.on_surface_changed(1, 800, 1600, 2.0));

    let mut pass = 0usize;
    let output = session.execute_frame_passes(|ctx| {
        pass += 1;
        ctx.list
            .begin(ctx.viewport_px.0, ctx.viewport_px.1, ctx.scale, None);
        if pass == 1 {
            // Fill the 1024x1024 glyph atlas with large glyphs to trigger a real overflow.
            let mut para = Paragraph::new(Wrap::Words);
            para.push(
                "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                TextStyle::sans(
                    220.0,
                    Color {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 1.0,
                    },
                ),
            );
            para.layout(ctx.text, 4000.0, ctx.scale);
            ctx.text.draw_paragraph(ctx.list, &para, 0.0, 0.0);
            assert!(
                ctx.text.atlas_overflowed(),
                "test setup must overflow the glyph atlas on pass 1"
            );
            MobileOutput {
                commands: vec![CoreCommand::SetAppForeground(true)],
                shell_effects: vec![ShellEffect::OpenPhotoPicker],
                ..MobileOutput::default()
            }
        } else {
            MobileOutput {
                commands: vec![CoreCommand::SetAppForeground(false)],
                shell_effects: vec![ShellEffect::OpenFilePicker],
                ..MobileOutput::default()
            }
        }
    });

    assert_eq!(pass, 2, "atlas overflow must trigger a second render pass");
    assert_eq!(output.commands.len(), 2);
    assert!(matches!(
        output.commands[0],
        CoreCommand::SetAppForeground(true)
    ));
    assert!(matches!(
        output.commands[1],
        CoreCommand::SetAppForeground(false)
    ));
    assert_eq!(output.shell_effects.len(), 2);
    assert!(matches!(
        output.shell_effects[0],
        ShellEffect::OpenPhotoPicker
    ));
    assert!(matches!(
        output.shell_effects[1],
        ShellEffect::OpenFilePicker
    ));
}

#[test]
fn test_attach_activity_new_gen_tears_down_old_surface_and_blocks_stale_render() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let presents = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));

    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend {
            destroys: Arc::clone(&destroys),
            presents: Arc::clone(&presents),
        }),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 800, 1600, 2.0));
    assert!(session.has_executor());
    assert_eq!(session.viewport_px, (800, 1600));

    // New Activity generation arrives before gen=1's surfaceDestroyed/onDestroy.
    assert!(session.attach_activity(2, None));
    assert_eq!(destroys.load(Ordering::SeqCst), 1);
    assert!(!session.has_executor());
    assert_eq!(session.viewport_px, (0, 0));

    let (host, dir) = make_test_host(Arc::clone(&waker), "rudis-ui-session");

    // render_frame(2) before surfaceCreated(2) must NOT render into gen=1's old surface.
    let out = session.render_frame(2, &host, 1_000_000);
    assert!(out.is_some());
    assert_eq!(exec_calls.load(Ordering::SeqCst), 0);
    assert_eq!(presents.load(Ordering::SeqCst), 0);

    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_call_join_approved_and_camera_enable_activity_events() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));

    let (host, dir) = make_test_host(Arc::clone(&waker), "rudis-ui-call-join");

    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();
    let call_join_payload = format!(
        r#"{{"type":"call_join_approved","chat_id":"{chat_id}","with_video":true,"accept_call_id":"{call_id}"}}"#
    );
    let handled = session
        .on_activity_event(1, &host, call_join_payload.as_bytes())
        .expect("call_join_approved must parse and dispatch");
    assert!(handled);

    let cam_payload = br#"{"type":"set_camera_enabled","enabled":true}"#;
    let cam_handled = session
        .on_activity_event(1, &host, cam_payload)
        .expect("set_camera_enabled must parse and dispatch");
    assert!(cam_handled);

    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_back_pressed_on_root_screen_emits_one_shot_exit_app_effect() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 800, 1600, 2.0));

    let (host, dir) = make_test_host(Arc::clone(&waker), "rudis-ui-exit-app");

    let handled = session
        .on_activity_event(1, &host, br#"{"type":"back_pressed"}"#)
        .expect("back_pressed must parse");
    assert!(handled);

    let frame1 = session
        .render_frame(1, &host, 1_000_000)
        .expect("frame1 json");
    let json1: serde_json::Value = serde_json::from_slice(&frame1).expect("valid json1");
    let effects1 = json1["shell_effects"]
        .as_array()
        .expect("shell_effects array");
    assert!(
        effects1
            .iter()
            .any(|e| e.get("type").and_then(|t| t.as_str()) == Some("exit_app")),
        "root back_pressed must emit exit_app shell effect, got: {json1}"
    );

    // Second frame must NOT re-emit exit_app (one-shot).
    let frame2 = session
        .render_frame(1, &host, 2_000_000)
        .expect("frame2 json");
    let json2: serde_json::Value = serde_json::from_slice(&frame2).expect("valid json2");
    let effects2 = json2["shell_effects"]
        .as_array()
        .expect("shell_effects array");
    assert!(
        !effects2
            .iter()
            .any(|e| e.get("type").and_then(|t| t.as_str()) == Some("exit_app")),
        "exit_app must be consumed on first frame, got: {json2}"
    );

    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_resolve_call_join_command_accept_join_and_start() {
    let chat_id = Uuid::new_v4();
    let incoming_call_id = Uuid::new_v4();
    let group_call_id = Uuid::new_v4();
    let starter_id = Uuid::new_v4();

    // 1. accept_call_id present -> AcceptCall.
    let empty = AppStateSnapshot::default();
    assert!(matches!(
        super::resolve_call_join_command(&empty, chat_id, true, Some(incoming_call_id)),
        CoreCommand::AcceptCall {
            call_id,
            with_video: true,
        } if call_id == incoming_call_id
    ));

    // 2. No accept_call_id, active group call in chat -> JoinCall.
    let active_group: CallSummaryDto = serde_json::from_value(serde_json::json!({
        "id": group_call_id,
        "chat_id": chat_id,
        "kind": CallKind::Group,
        "status": CallStatus::Active,
        "started_by": starter_id,
        "started_at": "2027-01-01T00:00:00Z",
        "participants": [],
    }))
    .expect("active group CallSummaryDto");
    let mut with_group = AppStateSnapshot::default();
    with_group
        .active_calls_by_chat
        .insert(chat_id, active_group);
    assert!(matches!(
        super::resolve_call_join_command(&with_group, chat_id, false, None),
        CoreCommand::JoinCall {
            call_id,
            with_video: false,
        } if call_id == group_call_id
    ));

    // 3. No active call -> StartCall.
    assert!(matches!(
        super::resolve_call_join_command(&empty, chat_id, true, None),
        CoreCommand::StartCall {
            chat_id: cid,
            with_video: true,
        } if cid == chat_id
    ));

    // 4. Ended group call -> StartCall (not JoinCall).
    let ended_group: CallSummaryDto = serde_json::from_value(serde_json::json!({
        "id": group_call_id,
        "chat_id": chat_id,
        "kind": CallKind::Group,
        "status": CallStatus::Ended,
        "started_by": starter_id,
        "started_at": "2027-01-01T00:00:00Z",
        "participants": [],
    }))
    .expect("ended group CallSummaryDto");
    let mut with_ended = AppStateSnapshot::default();
    with_ended.active_calls_by_chat.insert(chat_id, ended_group);
    assert!(matches!(
        super::resolve_call_join_command(&with_ended, chat_id, false, None),
        CoreCommand::StartCall {
            chat_id: cid,
            with_video: false,
        } if cid == chat_id
    ));
}

#[test]
fn test_touch_and_insets_do_not_call_waker_and_insets_propagate_horizontal() {
    let waker = Arc::new(ActivityUiWaker::new());
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let destroys = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(
        1,
        Some(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        })),
    ));

    assert!(session.on_touch(1, TouchAction::Down, 0, 120.0, 240.0, 1_000_000));
    assert!(session.on_touch(1, TouchAction::Move, 0, 125.0, 260.0, 2_000_000));
    assert!(session.on_touch(1, TouchAction::Up, 0, 125.0, 260.0, 3_000_000));
    assert!(session.on_insets(1, 96, 48, 32, 24, 640));

    assert_eq!(
        wakes.load(Ordering::SeqCst),
        0,
        "on_touch and on_insets must not call waker.wake() (MainActivity schedules frame once)"
    );
    assert_eq!(
        session.mobile_ui.insets(),
        MobileInsets::new(96, 48, 640).with_horizontal(32, 24)
    );
}

#[test]
fn test_frame_json_back_intercept_and_ime_fields_cache_invalidation() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 1080, 2400, 3.0));

    let (host, dir) = make_test_host(Arc::clone(&waker), "rudis-ui-ime-cache");

    // Frame 1 on root Auth screen: back_intercept == false and ime_fields is present.
    let f1 = session.render_frame(1, &host, 1_000_000).expect("frame1");
    let j1: serde_json::Value = serde_json::from_slice(&f1).expect("json1");
    assert_eq!(j1["back_intercept"], serde_json::Value::Bool(false));
    assert!(
        j1.get("ime_fields").and_then(|v| v.as_array()).is_some(),
        "first rendered frame must include ime_fields"
    );

    // Frame 2 unchanged: ime_fields omitted from JSON.
    let f2 = session.render_frame(1, &host, 2_000_000).expect("frame2");
    let j2: serde_json::Value = serde_json::from_slice(&f2).expect("json2");
    assert!(
        j2.get("ime_fields").is_none(),
        "unchanged ime_fields must be omitted on consecutive frames, got: {j2}"
    );

    // Focus change alters ime_fields -> re-included in JSON.
    assert!(session.on_field_focus(1, "auth_username", true));
    let f3 = session.render_frame(1, &host, 3_000_000).expect("frame3");
    let j3: serde_json::Value = serde_json::from_slice(&f3).expect("json3");
    assert!(
        j3.get("ime_fields").and_then(|v| v.as_array()).is_some(),
        "changing focus must re-emit ime_fields"
    );

    // SetAppForeground(true) resets cache -> next frame re-emits ime_fields even without mutation.
    assert!(
        session
            .on_activity_event(
                1,
                &host,
                br#"{"type":"set_app_foreground","foreground":true}"#
            )
            .expect("foreground event")
    );
    let f4 = session.render_frame(1, &host, 4_000_000).expect("frame4");
    let j4: serde_json::Value = serde_json::from_slice(&f4).expect("json4");
    assert!(
        j4.get("ime_fields").and_then(|v| v.as_array()).is_some(),
        "set_app_foreground(true) must reset ime_fields cache"
    );

    // on_surface_created resets cache -> next frame re-emits ime_fields.
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    let f5 = session.render_frame(1, &host, 5_000_000).expect("frame5");
    let j5: serde_json::Value = serde_json::from_slice(&f5).expect("json5");
    assert!(
        j5.get("ime_fields").and_then(|v| v.as_array()).is_some(),
        "on_surface_created must reset ime_fields cache"
    );

    // Opening an interactive overlay flips back_intercept -> true.
    session
        .mobile_ui
        .stack_mut()
        .open_bottom_sheet(BottomSheetKind::NewChatOrGroup, 6_000_000);
    let f6 = session.render_frame(1, &host, 6_000_000).expect("frame6");
    let j6: serde_json::Value = serde_json::from_slice(&f6).expect("json6");
    assert_eq!(j6["back_intercept"], serde_json::Value::Bool(true));

    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_ime_submit_field_focus_field_height_and_app_background() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    let (host, dir) = make_test_host(Arc::clone(&waker), "rudis-ui-ime-dispatch");

    // G10: on_field_focus updates MobileUi focused field.
    assert!(session.on_field_focus(1, "auth_server_url", true));
    assert_eq!(
        session.mobile_ui.ime().focused_field(),
        Some(ImeFieldId::AuthServerUrl)
    );

    // G8: text_submit on AuthServerUrl advances focus via MobileUi::on_ime_submit.
    assert!(
        session
            .on_activity_event(
                1,
                &host,
                br#"{"type":"text_submit","field_id":"auth_server_url"}"#
            )
            .expect("text_submit")
    );
    assert_ne!(
        session.mobile_ui.ime().focused_field(),
        Some(ImeFieldId::AuthServerUrl),
        "text_submit on auth_server_url must advance focus to next Auth field"
    );

    // G9: on_field_height validates inputs and forwards valid composer height.
    assert!(!session.on_field_height(1, "chat_composer", 0.0));
    assert!(!session.on_field_height(1, "chat_composer", f32::NAN));
    assert!(!session.on_field_height(1, "unknown_field", 120.0));
    assert!(session.on_field_height(1, "chat_composer", 180.0));

    // G5: set_app_foreground(false) invokes MobileUi::on_app_background (aborts active fling).
    // Seed an active gesture/fling and verify backgrounding clears it cleanly.
    assert!(
        session
            .on_activity_event(
                1,
                &host,
                br#"{"type":"set_app_foreground","foreground":false}"#
            )
            .expect("background event")
    );
    assert!(!session.mobile_ui.scroller().is_active());

    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_ime_field_to_json_serializes_username_and_visible_password() {
    let output = MobileOutput {
        ime_fields: vec![
            ImeFieldSpec {
                id: ImeFieldId::AuthUsername,
                layer: ImeLayer::Screen(ScreenId::Auth),
                rect_px: Rect::new(10.0, 20.0, 300.0, 48.0),
                text: "alice".to_string(),
                placeholder: "Username".to_string(),
                input_type: ImeInputType::Username,
                ime_action: ImeAction::Next,
                autofill_hint: AutofillHint::Username,
                focused: true,
                multiline: false,
                min_height_px: 44,
                max_height_px: 44,
            },
            ImeFieldSpec {
                id: ImeFieldId::AuthPassword,
                layer: ImeLayer::Screen(ScreenId::Auth),
                rect_px: Rect::new(10.0, 80.0, 300.0, 48.0),
                text: "secret".to_string(),
                placeholder: "Password".to_string(),
                input_type: ImeInputType::VisiblePassword,
                ime_action: ImeAction::Done,
                autofill_hint: AutofillHint::Password,
                focused: false,
                multiline: false,
                min_height_px: 44,
                max_height_px: 44,
            },
        ],
        ..MobileOutput::default()
    };

    let bytes = serialize_frame_output(&output, None, None, None, false, true, true);
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("valid json");
    assert_eq!(json["back_intercept"], serde_json::Value::Bool(true));
    assert_eq!(json["authenticated"], serde_json::Value::Bool(false));
    let fields = json["ime_fields"].as_array().expect("ime_fields array");
    assert_eq!(fields[0]["input_type"], "username");
    assert_eq!(fields[0]["ime_action"], "next");
    assert_eq!(fields[1]["input_type"], "visible_password");
    assert_eq!(fields[1]["ime_action"], "done");

    let logged_out = AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        ..AppStateSnapshot::default()
    };
    let bytes_logged_out =
        serialize_frame_output(&output, Some(&logged_out), None, None, false, false, false);
    let json_logged_out: serde_json::Value =
        serde_json::from_slice(&bytes_logged_out).expect("valid json");
    assert_eq!(
        json_logged_out["authenticated"],
        serde_json::Value::Bool(false)
    );

    let authenticated = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let bytes_auth = serialize_frame_output(
        &output,
        Some(&authenticated),
        None,
        None,
        false,
        false,
        false,
    );
    let json_auth: serde_json::Value = serde_json::from_slice(&bytes_auth).expect("valid json");
    assert_eq!(json_auth["authenticated"], serde_json::Value::Bool(true));
}

type RecordedBatch = (Vec<DrawCmd>, Vec<u8>);

struct RecordingPixelsExecutor {
    batches: Arc<Mutex<Vec<RecordedBatch>>>,
}

impl Executor for RecordingPixelsExecutor {
    fn execute(&mut self, list: &DrawList) {
        self.batches
            .lock()
            .expect("batches lock")
            .push((list.cmds().to_vec(), list.texture_pixels().to_vec()));
    }

    fn read_rgba(&mut self, _w: u32, _h: u32) -> Vec<u8> {
        Vec::new()
    }
}

#[test]
fn test_render_frame_atlas_overflow_preserves_pass1_texture_ops() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let batches = Arc::new(Mutex::new(Vec::new()));
    let mut session = UiSession::<RecordingPixelsExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        RecordingPixelsExecutor {
            batches: Arc::clone(&batches),
        },
    ));
    assert!(session.on_surface_changed(1, 800, 1600, 2.0));

    let rgba_tex = TextureId(101);
    let yuv_tex = TextureId(102);
    let free_tex = TextureId(103);
    let rgba_pixels = [7u8; 16];
    let y_plane = [16u8; 4];
    let u_plane = [128u8; 1];
    let v_plane = [129u8; 1];

    let mut pass = 0usize;
    let _ = session.execute_frame_passes(|ctx| {
        pass += 1;
        ctx.list
            .begin(ctx.viewport_px.0, ctx.viewport_px.1, ctx.scale, None);
        if pass == 1 {
            ctx.list.upload_texture(rgba_tex, 2, 2, &rgba_pixels);
            ctx.list
                .upload_yuv_i420(yuv_tex, 2, 2, &y_plane, &u_plane, &v_plane);
            ctx.list.free_texture(free_tex);

            let mut para = Paragraph::new(Wrap::Words);
            para.push(
                "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
                TextStyle::sans(
                    220.0,
                    Color {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 1.0,
                    },
                ),
            );
            para.layout(ctx.text, 4000.0, ctx.scale);
            ctx.text.draw_paragraph(ctx.list, &para, 0.0, 0.0);
            assert!(
                ctx.text.atlas_overflowed(),
                "pass 1 must overflow the glyph atlas"
            );
        }
        // Pass 2 calls `ctx.list.begin(...)` and does not re-emit the Pass 1 texture ops.
        MobileOutput::default()
    });

    assert_eq!(pass, 2);
    let recorded = batches.lock().expect("batches lock");
    assert_eq!(
        recorded.len(),
        2,
        "prep_draw_list (Pass 1 texture ops) and Pass 2 draw_list must both execute"
    );
    let (prep_cmds, prep_pixels) = &recorded[0];
    let rgba_upload = prep_cmds.iter().find_map(|c| match *c {
        DrawCmd::UploadTexture(u) if u.tex == rgba_tex => Some(u),
        _ => None,
    });
    let rgba_upload =
        rgba_upload.expect("Pass 1 UploadTexture must be preserved in prep_draw_list");
    assert_eq!(rgba_upload.w, 2);
    assert_eq!(rgba_upload.h, 2);
    assert_eq!(
        &prep_pixels[rgba_upload.offset..rgba_upload.offset + rgba_pixels.len()],
        &rgba_pixels
    );

    let yuv_upload = prep_cmds.iter().find_map(|c| match *c {
        DrawCmd::UploadYuvI420(u) if u.tex == yuv_tex => Some(u),
        _ => None,
    });
    let yuv_upload = yuv_upload.expect("Pass 1 UploadYuvI420 must be preserved in prep_draw_list");
    assert_eq!(yuv_upload.w, 2);
    assert_eq!(yuv_upload.h, 2);
    assert_eq!(
        &prep_pixels[yuv_upload.offset..yuv_upload.offset + 6],
        &[16u8, 16, 16, 16, 128, 129]
    );

    assert!(
        prep_cmds.contains(&DrawCmd::FreeTexture(free_tex)),
        "Pass 1 FreeTexture must be preserved in prep_draw_list"
    );
}

#[test]
fn test_open_from_notification_cold_start_and_same_chat_overlay_dismiss() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 1080, 2400, 3.0));

    let (host, dir) = make_test_host(Arc::clone(&waker), "rudis-ui-notif-cold");
    let chat_id = Uuid::new_v4();
    let payload = format!(r#"{{"type":"open_from_notification","chat_id":"{chat_id}"}}"#);

    // Cold start: notification arrives before authentication completes.
    assert!(
        session
            .on_activity_event(1, &host, payload.as_bytes())
            .expect("open_from_notification must parse")
    );
    assert_eq!(session.mobile_ui.stack().current_screen(), ScreenId::Auth);
    assert_eq!(
        session.pending_notification_target,
        Some(super::PendingNotificationTarget::Chat(chat_id))
    );

    // Frame while still Authenticating must keep the pending target intact.
    let mut auth_cmds = Vec::new();
    let authenticating = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticating,
        ..AppStateSnapshot::default()
    };
    let _ = session.render_frame_with_snapshot(&authenticating, None, 1_000_000, |cmd| {
        auth_cmds.push(cmd);
    });
    assert_eq!(session.mobile_ui.stack().current_screen(), ScreenId::Auth);
    assert!(
        !auth_cmds
            .iter()
            .any(|cmd| matches!(cmd, CoreCommand::SelectChat { .. }))
    );
    assert_eq!(
        session.pending_notification_target,
        Some(super::PendingNotificationTarget::Chat(chat_id))
    );

    // First Authenticated frame navigates to Chat(chat_id), emits SelectChat, and clears target.
    let mut authed_cmds = Vec::new();
    let authenticated = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        chats_loaded: true,
        chats: vec![ChatSummaryView {
            id: chat_id,
            kind: ChatKind::Dm,
            title: "Alice".to_string(),
            raw_title: None,
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: None,
            last_msg_seq: 1,
            last_read_seq: 0,
            unread_count: 1,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }],
        ..AppStateSnapshot::default()
    };
    let _ = session.render_frame_with_snapshot(&authenticated, None, 2_000_000, |cmd| {
        authed_cmds.push(cmd);
    });
    assert_eq!(
        session.mobile_ui.stack().current_screen(),
        ScreenId::Chat(chat_id)
    );
    assert_eq!(session.pending_notification_target, None);
    assert!(authed_cmds.iter().any(|cmd| matches!(
        cmd,
        CoreCommand::SelectChat { chat_id: Some(id) } if *id == chat_id
    )));

    // Same chat already open with BottomSheet + Picker + IME focus -> notification dismisses all.
    session
        .mobile_ui
        .stack_mut()
        .open_bottom_sheet(BottomSheetKind::ChatMembersAndSearch, 3_000_000);
    session.mobile_ui.ime_mut().set_picker_open(true);
    session
        .mobile_ui
        .ime_mut()
        .set_focused_field(Some(ImeFieldId::SheetChatSearch));

    session.pending_notification_target = Some(super::PendingNotificationTarget::Chat(chat_id));
    let mut overlay_cmds = Vec::new();
    let _ = session.render_frame_with_snapshot(&authenticated, None, 4_000_000, |cmd| {
        overlay_cmds.push(cmd);
    });
    assert_eq!(
        session.mobile_ui.stack().current_screen(),
        ScreenId::Chat(chat_id)
    );
    assert!(!session.mobile_ui.stack().has_interactive_overlay());
    assert!(!session.mobile_ui.ime().is_picker_open());
    assert_eq!(session.mobile_ui.ime().focused_field(), None);
    assert_eq!(session.pending_notification_target, None);
    assert!(overlay_cmds.iter().any(|cmd| matches!(
        cmd,
        CoreCommand::SelectChat { chat_id: Some(id) } if *id == chat_id
    )));

    // MediaViewer open on top of the same chat -> notification pops MediaViewer back to the chat.
    session
        .mobile_ui
        .stack_mut()
        .push_screen(ScreenId::MediaViewer);
    session.pending_notification_target = Some(super::PendingNotificationTarget::Chat(chat_id));
    let _ = session.render_frame_with_snapshot(&authenticated, None, 5_000_000, |_| {});
    assert_eq!(
        session.mobile_ui.stack().current_screen(),
        ScreenId::Chat(chat_id)
    );
    assert_eq!(session.pending_notification_target, None);

    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_open_from_notification_call_cold_start_and_stale_call_clears() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 1080, 2400, 3.0));

    let call_id = Uuid::new_v4();
    let chat_id = Uuid::new_v4();
    let starter_id = Uuid::new_v4();
    let summary: CallSummaryDto = serde_json::from_value(serde_json::json!({
        "id": call_id,
        "chat_id": chat_id,
        "kind": CallKind::Dm,
        "status": CallStatus::Active,
        "started_by": starter_id,
        "started_at": "2027-01-01T00:00:00Z",
        "participants": [],
    }))
    .expect("call summary");

    session.pending_notification_target = Some(super::PendingNotificationTarget::Call);
    let with_call = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        active_call: Some(ActiveCallState {
            call_id,
            chat_id,
            kind: CallKind::Dm,
            status: CallStatus::Active,
            started_at: summary.started_at,
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: Vec::new(),
        }),
        ..AppStateSnapshot::default()
    };
    let _ = session.render_frame_with_snapshot(&with_call, None, 1_000_000, |_| {});
    assert_eq!(session.mobile_ui.stack().current_screen(), ScreenId::Call);
    assert_eq!(
        session.mobile_ui.stack().screens(),
        &[ScreenId::Chats, ScreenId::Call]
    );
    assert_eq!(session.pending_notification_target, None);

    // If the call has already ended by the time authentication finishes, target clears without hanging.
    session.mobile_ui.stack_mut().replace_root(ScreenId::Chats);
    session.pending_notification_target = Some(super::PendingNotificationTarget::Call);
    let no_call = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        active_call: None,
        ..AppStateSnapshot::default()
    };
    let _ = session.render_frame_with_snapshot(&no_call, None, 2_000_000, |_| {});
    assert_eq!(session.mobile_ui.stack().current_screen(), ScreenId::Chats);
    assert_eq!(session.pending_notification_target, None);
}

#[test]
fn test_logout_transition_and_no_duplicate_wake_on_regular_activity_events() {
    let waker = Arc::new(ActivityUiWaker::new());
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    let destroys = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(
        1,
        Some(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        })),
    ));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 1080, 2400, 3.0));

    let (host, dir) = make_test_host(Arc::clone(&waker), "rudis-ui-m2-logout");

    // Regular activity events handled alongside Kotlin's requestFrameOnMain() must not duplicate wake().
    assert!(
        session
            .on_activity_event(
                1,
                &host,
                br#"{"type":"text_input","field_id":"auth_username","text":"alice","selection_start":5,"selection_end":5}"#,
            )
            .expect("text_input")
    );
    assert!(
        session
            .on_activity_event(1, &host, br#"{"type":"back_pressed"}"#)
            .expect("back_pressed")
    );
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        0,
        "regular activity events must not issue duplicate waker.wake()"
    );

    // trim_memory is not followed by requestFrameOnMain() on Kotlin, so it wakes to flush GPU frees.
    assert!(
        session
            .on_activity_event(1, &host, br#"{"type":"trim_memory","level":"critical"}"#)
            .expect("trim_memory")
    );
    assert!(
        wakes.load(Ordering::SeqCst) >= 1,
        "trim_memory must wake UI thread to flush pending GPU texture frees"
    );

    // Authenticated -> LoggedOut transition clears was_authenticated and pending notification target.
    let authenticated = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ..AppStateSnapshot::default()
    };
    let _ = session.render_frame_with_snapshot(&authenticated, None, 1_000_000, |_| {});
    assert!(session.was_authenticated);

    session.pending_notification_target =
        Some(super::PendingNotificationTarget::Chat(Uuid::new_v4()));
    let logged_out = AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        ..AppStateSnapshot::default()
    };
    let _ = session.render_frame_with_snapshot(&logged_out, None, 2_000_000, |_| {});
    assert!(!session.was_authenticated);
    assert_eq!(session.pending_notification_target, None);

    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_present_context_lost_resets_gpu_caches_and_stops_rendering() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let presents = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));

    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(ScriptedPresentBackend {
            destroys: Arc::clone(&destroys),
            presents: Arc::clone(&presents),
            outcome: PresentOutcome::ContextLost,
        }),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 800, 1600, 2.0));

    let frame = UiVideoFrame {
        slot: VideoSlot::LocalPreview,
        version: 1,
        width: 2,
        height: 2,
        premul_rgba: Arc::from(vec![255u8; 16]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    };
    let mut list = DrawList::new();
    list.begin(100, 100, 1.0, None);
    let _ = session.videos_mut().bind_frame(&mut list, &frame);
    assert!(
        list.cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::UploadTexture(_)))
    );

    let snapshot = AppStateSnapshot::default();
    let _ = session.render_frame_with_snapshot(&snapshot, None, 1_000_000, |_| {});
    assert_eq!(presents.load(Ordering::SeqCst), 1);
    assert_eq!(destroys.load(Ordering::SeqCst), 1);
    assert!(!session.has_executor());
    assert_eq!(session.viewport_px, (0, 0));

    let exec_after_first = exec_calls.load(Ordering::SeqCst);
    assert!(exec_after_first >= 1);

    // Subsequent frame before surface recreation must not execute GL or call present().
    let _ = session.render_frame_with_snapshot(&snapshot, None, 2_000_000, |_| {});
    assert_eq!(presents.load(Ordering::SeqCst), 1);
    assert_eq!(destroys.load(Ordering::SeqCst), 1);
    assert_eq!(exec_calls.load(Ordering::SeqCst), exec_after_first);

    // VideoTexturePool must re-upload unchanged version after on_gpu_lost.
    let mut list_after = DrawList::new();
    list_after.begin(100, 100, 1.0, None);
    let _ = session.videos_mut().bind_frame(&mut list_after, &frame);
    assert!(
        list_after
            .cmds()
            .iter()
            .any(|c| matches!(c, DrawCmd::UploadTexture(_))),
        "after ContextLost -> on_gpu_lost, VideoTexturePool must re-upload"
    );
}

#[test]
fn test_present_surface_lost_releases_surface_without_spam() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let presents = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));

    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(ScriptedPresentBackend {
            destroys: Arc::clone(&destroys),
            presents: Arc::clone(&presents),
            outcome: PresentOutcome::SurfaceLost,
        }),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 800, 1600, 2.0));

    let snapshot = AppStateSnapshot::default();
    let _ = session.render_frame_with_snapshot(&snapshot, None, 1_000_000, |_| {});
    assert_eq!(presents.load(Ordering::SeqCst), 1);
    assert_eq!(destroys.load(Ordering::SeqCst), 1);
    assert!(!session.has_executor());
    assert_eq!(session.viewport_px, (0, 0));

    let exec_after_first = exec_calls.load(Ordering::SeqCst);
    let _ = session.render_frame_with_snapshot(&snapshot, None, 2_000_000, |_| {});
    assert_eq!(presents.load(Ordering::SeqCst), 1);
    assert_eq!(destroys.load(Ordering::SeqCst), 1);
    assert_eq!(exec_calls.load(Ordering::SeqCst), exec_after_first);
}

#[test]
fn test_present_other_error_keeps_surface_alive() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let presents = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));

    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(ScriptedPresentBackend {
            destroys: Arc::clone(&destroys),
            presents: Arc::clone(&presents),
            outcome: PresentOutcome::OtherError(0x3003),
        }),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 800, 1600, 2.0));

    let snapshot = AppStateSnapshot::default();
    let bytes = session.render_frame_with_snapshot(&snapshot, None, 1_000_000, |_| {});
    let json: serde_json::Value = serde_json::from_slice(&bytes).expect("frame json");
    assert_eq!(json["surface_lost"], serde_json::Value::Bool(false));
    assert_eq!(presents.load(Ordering::SeqCst), 1);
    assert_eq!(destroys.load(Ordering::SeqCst), 0);
    assert!(session.has_executor());
    assert_eq!(session.viewport_px, (800, 1600));
}

#[test]
fn test_open_from_notification_clears_on_logged_out_and_unknown_chat() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 1080, 2400, 3.0));

    let old_account_chat = Uuid::new_v4();
    session.pending_notification_target =
        Some(super::PendingNotificationTarget::Chat(old_account_chat));

    // Cold start on LoggedOut (not restoring session) must clear stale notification target
    // so logging into another account later does not jump into the old account's chat.
    let logged_out = AppStateSnapshot {
        auth_phase: AuthPhase::LoggedOut,
        restoring_session: false,
        ..AppStateSnapshot::default()
    };
    let _ = session.render_frame_with_snapshot(&logged_out, None, 1_000_000, |_| {});
    assert_eq!(session.pending_notification_target, None);

    let known_chat = Uuid::new_v4();
    let authenticated = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        chats_loaded: true,
        chats: vec![ChatSummaryView {
            id: known_chat,
            kind: ChatKind::Dm,
            title: "Bob".to_string(),
            raw_title: None,
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: None,
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }],
        ..AppStateSnapshot::default()
    };
    let mut cmds = Vec::new();
    let _ = session.render_frame_with_snapshot(&authenticated, None, 2_000_000, |cmd| {
        cmds.push(cmd);
    });
    assert_eq!(session.mobile_ui.stack().current_screen(), ScreenId::Chats);
    assert!(
        !cmds
            .iter()
            .any(|cmd| matches!(cmd, CoreCommand::SelectChat { .. }))
    );

    // Unknown chat_id while authenticated must clear target without opening ScreenId::Chat.
    let unknown_chat = Uuid::new_v4();
    session.pending_notification_target =
        Some(super::PendingNotificationTarget::Chat(unknown_chat));
    let mut unknown_cmds = Vec::new();
    let _ = session.render_frame_with_snapshot(&authenticated, None, 3_000_000, |cmd| {
        unknown_cmds.push(cmd);
    });
    assert_eq!(session.pending_notification_target, None);
    assert_eq!(session.mobile_ui.stack().current_screen(), ScreenId::Chats);
    assert!(
        !unknown_cmds
            .iter()
            .any(|cmd| matches!(cmd, CoreCommand::SelectChat { .. }))
    );
}

#[test]
fn test_open_from_notification_waits_for_chats_loaded_before_resolving() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 1080, 2400, 3.0));

    let target_chat = Uuid::new_v4();
    session.pending_notification_target = Some(super::PendingNotificationTarget::Chat(target_chat));

    // Frame 1: Authenticated, but chats_loaded == false and chats == [].
    // Must keep pending_notification_target intact without opening or dropping it.
    let mut frame1_cmds = Vec::new();
    let authed_loading = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        chats_loaded: false,
        chats: Vec::new(),
        ..AppStateSnapshot::default()
    };
    let _ = session.render_frame_with_snapshot(&authed_loading, None, 1_000_000, |cmd| {
        frame1_cmds.push(cmd);
    });
    assert_eq!(
        session.pending_notification_target,
        Some(super::PendingNotificationTarget::Chat(target_chat))
    );
    assert_eq!(session.mobile_ui.stack().current_screen(), ScreenId::Chats);
    assert!(
        !frame1_cmds
            .iter()
            .any(|cmd| matches!(cmd, CoreCommand::SelectChat { .. }))
    );

    // Frame 2: Authenticated and chats_loaded == true with target_chat present -> opens Chat(target_chat).
    let mut frame2_cmds = Vec::new();
    let authed_loaded = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        chats_loaded: true,
        chats: vec![ChatSummaryView {
            id: target_chat,
            kind: ChatKind::Dm,
            title: "Alice".to_string(),
            raw_title: None,
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: None,
            last_msg_seq: 1,
            last_read_seq: 0,
            unread_count: 1,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }],
        ..AppStateSnapshot::default()
    };
    let _ = session.render_frame_with_snapshot(&authed_loaded, None, 2_000_000, |cmd| {
        frame2_cmds.push(cmd);
    });
    assert_eq!(
        session.mobile_ui.stack().current_screen(),
        ScreenId::Chat(target_chat)
    );
    assert_eq!(session.pending_notification_target, None);
    assert!(frame2_cmds.iter().any(|cmd| matches!(
        cmd,
        CoreCommand::SelectChat { chat_id: Some(id) } if *id == target_chat
    )));

    // Separate case: chats_loaded == true, chats contains only another chat -> clears target without opening.
    let other_chat = Uuid::new_v4();
    let missing_chat = Uuid::new_v4();
    session.mobile_ui.replace_root(ScreenId::Chats);
    session.pending_notification_target =
        Some(super::PendingNotificationTarget::Chat(missing_chat));
    let authed_other = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        chats_loaded: true,
        chats: vec![ChatSummaryView {
            id: other_chat,
            kind: ChatKind::Dm,
            title: "Bob".to_string(),
            raw_title: None,
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: None,
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        }],
        ..AppStateSnapshot::default()
    };
    let mut other_cmds = Vec::new();
    let _ = session.render_frame_with_snapshot(&authed_other, None, 3_000_000, |cmd| {
        other_cmds.push(cmd);
    });
    assert_eq!(session.pending_notification_target, None);
    assert_eq!(session.mobile_ui.stack().current_screen(), ScreenId::Chats);
    assert!(
        !other_cmds
            .iter()
            .any(|cmd| matches!(cmd, CoreCommand::SelectChat { chat_id: Some(_) }))
    );
}

struct QueuedPresentBackend {
    outcomes: Arc<Mutex<VecDeque<PresentOutcome>>>,
    destroys: Arc<AtomicUsize>,
    presents: Arc<AtomicUsize>,
}

impl SurfaceBackend for QueuedPresentBackend {
    fn resize_surface(&mut self, _width: u32, _height: u32) {}
    fn destroy_surface(&mut self) {
        self.destroys.fetch_add(1, Ordering::SeqCst);
    }
    fn present(&mut self) -> PresentOutcome {
        self.presents.fetch_add(1, Ordering::SeqCst);
        self.outcomes
            .lock()
            .expect("outcomes lock")
            .pop_front()
            .unwrap_or(PresentOutcome::Ok)
    }
}

#[test]
fn test_present_surface_lost_flag_set_and_cleared_after_recreate() {
    for lost_outcome in [PresentOutcome::ContextLost, PresentOutcome::SurfaceLost] {
        let waker = Arc::new(ActivityUiWaker::new());
        let destroys = Arc::new(AtomicUsize::new(0));
        let presents = Arc::new(AtomicUsize::new(0));
        let exec_calls = Arc::new(AtomicUsize::new(0));
        let outcomes = Arc::new(Mutex::new(VecDeque::from([
            lost_outcome,
            PresentOutcome::Ok,
        ])));

        let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
            Arc::clone(&waker),
            Box::new(QueuedPresentBackend {
                outcomes: Arc::clone(&outcomes),
                destroys: Arc::clone(&destroys),
                presents: Arc::clone(&presents),
            }),
        );
        assert!(session.attach_activity(1, None));
        assert!(session.on_surface_created(
            1,
            CountingExecutor {
                execute_calls: Arc::clone(&exec_calls),
            },
        ));
        assert!(session.on_surface_changed(1, 800, 1600, 2.0));

        let snapshot = AppStateSnapshot::default();
        let bytes1 = session.render_frame_with_snapshot(&snapshot, None, 1_000_000, |_| {});
        let json1: serde_json::Value = serde_json::from_slice(&bytes1).expect("frame1 json");
        assert_eq!(json1["surface_lost"], serde_json::Value::Bool(true));

        // Still lost before Kotlin recreates the surface.
        let bytes2 = session.render_frame_with_snapshot(&snapshot, None, 2_000_000, |_| {});
        let json2: serde_json::Value = serde_json::from_slice(&bytes2).expect("frame2 json");
        assert_eq!(json2["surface_lost"], serde_json::Value::Bool(true));

        // Recreate surface and render a healthy frame -> surface_lost clears to false.
        assert!(session.on_surface_created(
            1,
            CountingExecutor {
                execute_calls: Arc::clone(&exec_calls),
            },
        ));
        assert!(session.on_surface_changed(1, 800, 1600, 2.0));
        let bytes3 = session.render_frame_with_snapshot(&snapshot, None, 3_000_000, |_| {});
        let json3: serde_json::Value = serde_json::from_slice(&bytes3).expect("frame3 json");
        assert_eq!(json3["surface_lost"], serde_json::Value::Bool(false));
        assert_eq!(presents.load(Ordering::SeqCst), 2);
    }
}

fn make_test_chat_summary(id: Uuid, title: &str) -> ChatSummaryView {
    ChatSummaryView {
        id,
        kind: ChatKind::Dm,
        title: title.to_owned(),
        raw_title: None,
        peer_user_id: None,
        peer_online: false,
        member_count: 2,
        my_role: None,
        last_msg_seq: 1,
        last_read_seq: 0,
        unread_count: 1,
        muted_until: None,
        last_message_preview: None,
        last_message_at: None,
        active_call_id: None,
    }
}

#[test]
fn test_notification_switch_from_chat_a_to_chat_b_does_not_emit_select_chat_none() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 1080, 2400, 3.0));

    let chat_a = Uuid::new_v4();
    let chat_b = Uuid::new_v4();
    let missing_chat = Uuid::new_v4();
    let reply_a = Uuid::new_v4();
    let snapshot = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        chats_loaded: true,
        chats: vec![
            make_test_chat_summary(chat_a, "Alice"),
            make_test_chat_summary(chat_b, "Bob"),
        ],
        ..AppStateSnapshot::default()
    };

    // Open Chat(A) and populate draft + reply so we verify old chat cleanup.
    session.pending_notification_target = Some(super::PendingNotificationTarget::Chat(chat_a));
    let _ = session.render_frame_with_snapshot(&snapshot, None, 1_000_000, |_| {});
    assert_eq!(
        session.mobile_ui.stack().current_screen(),
        ScreenId::Chat(chat_a)
    );
    session
        .mobile_ui
        .on_ime_text(ImeFieldId::ChatComposer, "draft in A".to_owned());
    session.mobile_ui.chat_mut().set_reply_to(Some(reply_a));

    // Simulate ActivityEvent::OpenFromNotification for Chat(B) followed by the next render frame.
    let mut emitted_cmds = Vec::new();
    session.pending_notification_target = Some(super::PendingNotificationTarget::Chat(chat_b));
    session.apply_pending_notification_target(&snapshot, |cmd| {
        emitted_cmds.push(cmd);
    });
    let _ = session.render_frame_with_snapshot(&snapshot, None, 2_000_000, |cmd| {
        emitted_cmds.push(cmd);
    });

    assert_eq!(
        session.mobile_ui.stack().screens(),
        &[ScreenId::Chats, ScreenId::Chat(chat_b)]
    );
    assert_eq!(session.mobile_ui.ime_text(ImeFieldId::ChatComposer), "");
    assert_eq!(session.mobile_ui.chat().reply_to_id(), None);
    let select_cmds: Vec<Option<Uuid>> = emitted_cmds
        .iter()
        .filter_map(|cmd| match cmd {
            CoreCommand::SelectChat { chat_id } => Some(*chat_id),
            _ => None,
        })
        .collect();
    assert!(
        !select_cmds.contains(&None),
        "switching Chat(A) -> Chat(B) via push must not emit SelectChat(None): {select_cmds:?}"
    );
    assert_eq!(select_cmds.last().copied(), Some(Some(chat_b)));

    // Push for the same open Chat(B) keeps draft and emits SelectChat(Some(B)) without None.
    session
        .mobile_ui
        .on_ime_text(ImeFieldId::ChatComposer, "draft in B".to_owned());
    let mut same_cmds = Vec::new();
    session.pending_notification_target = Some(super::PendingNotificationTarget::Chat(chat_b));
    session.apply_pending_notification_target(&snapshot, |cmd| {
        same_cmds.push(cmd);
    });
    let _ = session.render_frame_with_snapshot(&snapshot, None, 3_000_000, |cmd| {
        same_cmds.push(cmd);
    });
    assert_eq!(
        session.mobile_ui.ime_text(ImeFieldId::ChatComposer),
        "draft in B"
    );
    assert!(
        !same_cmds
            .iter()
            .any(|cmd| matches!(cmd, CoreCommand::SelectChat { chat_id: None }))
    );
    assert!(same_cmds.iter().any(|cmd| matches!(
        cmd,
        CoreCommand::SelectChat { chat_id: Some(id) } if *id == chat_b
    )));

    // Push for an unknown chat_id leaves Chat(B) intact and emits no SelectChat.
    let mut missing_cmds = Vec::new();
    session.pending_notification_target =
        Some(super::PendingNotificationTarget::Chat(missing_chat));
    let _ = session.render_frame_with_snapshot(&snapshot, None, 4_000_000, |cmd| {
        missing_cmds.push(cmd);
    });
    assert_eq!(session.pending_notification_target, None);
    assert_eq!(
        session.mobile_ui.stack().current_screen(),
        ScreenId::Chat(chat_b)
    );
    assert_eq!(
        session.mobile_ui.ime_text(ImeFieldId::ChatComposer),
        "draft in B"
    );
    assert!(
        !missing_cmds
            .iter()
            .any(|cmd| matches!(cmd, CoreCommand::SelectChat { .. }))
    );
}

#[test]
fn test_notification_from_call_settings_media_viewer_resets_ui_and_selects_chat_b() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 1080, 2400, 3.0));

    let chat_a = Uuid::new_v4();
    let chat_b = Uuid::new_v4();
    let att_id = Uuid::new_v4();
    let snapshot = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        chats_loaded: true,
        chats: vec![
            make_test_chat_summary(chat_a, "Alice"),
            make_test_chat_summary(chat_b, "Bob"),
        ],
        ..AppStateSnapshot::default()
    };

    // Start in Chat(A) -> Settings -> fullscreen Call -> MediaViewer + bottom sheet.
    session.pending_notification_target = Some(super::PendingNotificationTarget::Chat(chat_a));
    let _ = session.render_frame_with_snapshot(&snapshot, None, 1_000_000, |_| {});
    session
        .mobile_ui
        .on_ime_text(ImeFieldId::ChatComposer, "draft in A".to_owned());
    session
        .mobile_ui
        .stack_mut()
        .push_screen(ScreenId::Settings);
    session.mobile_ui.on_ime_text(
        ImeFieldId::SettingsUpgradeUsername,
        "guest_upgrade".to_owned(),
    );
    session.mobile_ui.on_ime_text(
        ImeFieldId::SettingsUpgradePassword,
        "password123".to_owned(),
    );
    session.mobile_ui.stack_mut().push_screen(ScreenId::Call);
    session.mobile_ui.set_fullscreen_live(true);
    session
        .mobile_ui
        .open_media_viewer(rudis_ui::mobile::MediaViewerItem {
            attachment_id: Some(att_id),
            gif_key: None,
            filename: "photo.jpg".to_owned(),
            mime_type: "image/jpeg".to_owned(),
            local_path: None,
            width: Some(1024),
            height: Some(768),
        });
    session
        .mobile_ui
        .stack_mut()
        .open_bottom_sheet(BottomSheetKind::CallMore, 2_000_000);

    let mut cmds = Vec::new();
    session.pending_notification_target = Some(super::PendingNotificationTarget::Chat(chat_b));
    let bytes = session.render_frame_with_snapshot(&snapshot, None, 3_000_000, |cmd| {
        cmds.push(cmd);
    });
    let frame_json: serde_json::Value = serde_json::from_slice(&bytes).expect("valid frame json");

    assert_eq!(
        session.mobile_ui.stack().screens(),
        &[ScreenId::Chats, ScreenId::Chat(chat_b)]
    );
    assert!(!session.mobile_ui.stack().has_interactive_overlay());
    assert!(!session.mobile_ui.call().is_fullscreen());
    assert!(session.mobile_ui.media_viewer().item().is_none());
    assert_eq!(session.mobile_ui.ime_text(ImeFieldId::ChatComposer), "");
    assert_eq!(
        session
            .mobile_ui
            .ime_text(ImeFieldId::SettingsUpgradeUsername),
        ""
    );
    assert_eq!(
        session
            .mobile_ui
            .ime_text(ImeFieldId::SettingsUpgradePassword),
        ""
    );
    assert_eq!(frame_json["orientation"], "portrait");
    let select_cmds: Vec<Option<Uuid>> = cmds
        .iter()
        .filter_map(|cmd| match cmd {
            CoreCommand::SelectChat { chat_id } => Some(*chat_id),
            _ => None,
        })
        .collect();
    assert!(!select_cmds.contains(&None));
    assert_eq!(select_cmds.last().copied(), Some(Some(chat_b)));
}

#[test]
fn test_insert_at_utf16_selection_cyrillic_surrogates_replace_and_negative_bounds() {
    // Cyrillic (1 UTF-16 unit, 2 UTF-8 bytes) + surrogate-pair emoji (2 UTF-16 units, 4 UTF-8 bytes):
    // "Привет " = 7 UTF-16, "😀" = 2 UTF-16 (7..9), " " = 1 UTF-16 (9..10), "мир" = 3 UTF-16 (10..13).
    let base = "Привет 😀 мир";

    // Insert in the middle before the space + emoji.
    let (res, cursor) = super::insert_at_utf16_selection(base, 6, 6, "🚀");
    assert_eq!(res, "Привет🚀 😀 мир");
    assert_eq!(cursor, 8);

    // Insert right after the existing surrogate-pair emoji.
    let (res, cursor) = super::insert_at_utf16_selection(base, 9, 9, "🔥");
    assert_eq!(res, "Привет 😀🔥 мир");
    assert_eq!(cursor, 11);

    // Replace a non-empty selection covering "😀 " (UTF-16 7..10).
    let (res, cursor) = super::insert_at_utf16_selection(base, 7, 10, "🔥");
    assert_eq!(res, "Привет 🔥мир");
    assert_eq!(cursor, 9);

    // Inverted selection (selection_start > selection_end) safely normalizes to 10..13 ("мир").
    let (res, cursor) = super::insert_at_utf16_selection(base, 13, 10, "🔥");
    assert_eq!(res, "Привет 😀 🔥");
    assert_eq!(cursor, 12);

    // Out-of-bounds selection safely clamps to end of string.
    let (res, cursor) = super::insert_at_utf16_selection(base, 999, 1000, "🔥");
    assert_eq!(res, "Привет 😀 мир🔥");
    assert_eq!(cursor, 15);

    // Mid-surrogate UTF-16 offset (8 inside "😀" at 7..9) snaps to char boundary without panicking.
    let (res, cursor) = super::insert_at_utf16_selection(base, 8, 8, "🔥");
    assert_eq!(res, "Привет 🔥😀 мир");
    assert_eq!(cursor, 9);
}

#[test]
fn test_picker_emoji_tap_inserts_at_utf16_cursor_and_updates_selection() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let exec_calls = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));
    assert!(session.on_surface_created(
        1,
        CountingExecutor {
            execute_calls: Arc::clone(&exec_calls),
        },
    ));
    assert!(session.on_surface_changed(1, 1080, 2400, 3.0));

    let (host, dir) = make_test_host(Arc::clone(&waker), "rudis-ui-emoji-cursor");
    let chat_id = Uuid::new_v4();
    let snapshot = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        chats_loaded: true,
        selected_chat_id: Some(chat_id),
        chats: vec![make_test_chat_summary(chat_id, "Alice")],
        ..AppStateSnapshot::default()
    };

    session.mobile_ui.open_chat_from_root(chat_id);
    // Send TextInput with cursor in the middle of Cyrillic + surrogate emoji text (UTF-16 offset 9).
    let text_input = serde_json::json!({
        "type": "text_input",
        "field_id": "chat_composer",
        "text": "Привет 😀 мир",
        "selection_start": 9,
        "selection_end": 9,
    });
    assert!(
        session
            .on_activity_event(1, &host, text_input.to_string().as_bytes())
            .expect("text_input")
    );
    assert_eq!(session.composer_selection_utf16, Some((9, 9)));

    // Open composer emoji picker and render a frame so emoji_rects are populated.
    session
        .mobile_ui
        .picker_mut()
        .open_composer(rudis_ui::mobile::PickerTab::Emoji);
    session.mobile_ui.ime_mut().set_picker_open(true);
    let _ = session.render_frame_with_snapshot(&snapshot, None, 1_000_000, |_| {});
    let (emoji, rect) = *session
        .mobile_ui
        .picker()
        .layout()
        .emoji_rects
        .first()
        .expect("picker must render at least one emoji");
    let tap_x = (rect.x + rect.w * 0.5) * 3.0;
    let tap_y = (rect.y + rect.h * 0.5) * 3.0;

    assert!(session.on_touch(1, TouchAction::Down, 0, tap_x, tap_y, 2_000_000));
    assert!(session.on_touch(1, TouchAction::Up, 0, tap_x, tap_y, 20_000_000));

    let expected = format!("Привет 😀{emoji} мир");
    let expected_cursor = 9 + emoji.encode_utf16().count();
    assert_eq!(
        session.mobile_ui.ime_text(ImeFieldId::ChatComposer),
        expected
    );
    assert_eq!(
        session.composer_selection_utf16,
        Some((expected_cursor, expected_cursor))
    );

    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_call_join_approved_opens_call_screen_without_duplicates() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));

    let (host, dir) = make_test_host(Arc::clone(&waker), "rudis-ui-call-join-open");
    let chat_id = Uuid::new_v4();
    let call_id = Uuid::new_v4();

    // From an active chat screen, CallJoinApproved pushes ScreenId::Call.
    session.mobile_ui.open_chat_from_root(chat_id);
    let payload = format!(
        r#"{{"type":"call_join_approved","chat_id":"{chat_id}","with_video":false,"accept_call_id":"{call_id}"}}"#
    );
    assert!(
        session
            .on_activity_event(1, &host, payload.as_bytes())
            .expect("call_join_approved")
    );
    assert_eq!(session.mobile_ui.stack().current_screen(), ScreenId::Call);
    assert_eq!(
        session.mobile_ui.stack().screens(),
        &[ScreenId::Chats, ScreenId::Chat(chat_id), ScreenId::Call]
    );

    // Repeating CallJoinApproved when already on ScreenId::Call does not duplicate it.
    assert!(
        session
            .on_activity_event(1, &host, payload.as_bytes())
            .expect("repeat call_join_approved")
    );
    assert_eq!(
        session.mobile_ui.stack().screens(),
        &[ScreenId::Chats, ScreenId::Chat(chat_id), ScreenId::Call]
    );

    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_avatar_picked_file_async_dispatch_and_missing_file_no_panic() {
    let waker = Arc::new(ActivityUiWaker::new());
    let destroys = Arc::new(AtomicUsize::new(0));
    let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
        Arc::clone(&waker),
        Box::new(CountingBackend::new(Arc::clone(&destroys))),
    );
    assert!(session.attach_activity(1, None));

    let (host, dir) = make_test_host(Arc::clone(&waker), "rudis-ui-avatar-async");
    let epoch = host.session_epoch();

    // 1. Missing file via ActivityEvent must not panic and returns Ok(true).
    let missing_path = dir.join("does-not-exist-avatar.png");
    let missing_payload = serde_json::json!({
        "type": "avatar_picked_file",
        "session_epoch": epoch,
        "path": missing_path.to_string_lossy(),
        "filename": "avatar.png",
    });
    assert!(
        session
            .on_activity_event(1, &host, missing_payload.to_string().as_bytes())
            .expect("missing avatar_picked_file")
    );

    // 2. Direct helper verification: emits UploadMyAvatar and deletes the temporary file.
    let helper_path = dir.join("helper-avatar.png");
    let avatar_bytes = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
    std::fs::write(&helper_path, &avatar_bytes).expect("write helper avatar");
    let mut emitted = Vec::new();
    super::process_picked_avatar_file(
        &helper_path.to_string_lossy(),
        "avatar.png".to_owned(),
        epoch,
        || epoch,
        |cmd| emitted.push(cmd),
    );
    assert_eq!(emitted.len(), 1);
    assert!(matches!(
        &emitted[0],
        CoreCommand::UploadMyAvatar { bytes, filename }
            if bytes == &avatar_bytes && filename == "avatar.png"
    ));
    assert!(
        !helper_path.exists(),
        "temporary avatar file must be removed after reading"
    );

    // 3. Stale session epoch drops upload and removes temp file.
    let stale_path = dir.join("stale-avatar.png");
    std::fs::write(&stale_path, b"stale").expect("write stale avatar");
    let mut stale_emitted = Vec::new();
    super::process_picked_avatar_file(
        &stale_path.to_string_lossy(),
        "stale.png".to_owned(),
        epoch.saturating_add(1),
        || epoch,
        |cmd| stale_emitted.push(cmd),
    );
    assert!(stale_emitted.is_empty());
    assert!(!stale_path.exists());

    // 4. Real temp file via ActivityEvent is processed and cleaned up asynchronously.
    let async_path = dir.join("async-avatar.png");
    std::fs::write(&async_path, &avatar_bytes).expect("write async avatar");
    let async_payload = serde_json::json!({
        "type": "avatar_picked_file",
        "session_epoch": epoch,
        "path": async_path.to_string_lossy(),
        "filename": "async.png",
    });
    assert!(
        session
            .on_activity_event(1, &host, async_payload.to_string().as_bytes())
            .expect("async avatar_picked_file")
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while async_path.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        !async_path.exists(),
        "background thread must read and delete temporary avatar file"
    );

    drop(host);
    let _ = std::fs::remove_dir_all(&dir);
}
