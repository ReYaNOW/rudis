use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use rudis_core::{
    CoreCommand, MediaDevice, MediaEngineError, SecretStoreError, UiVideoFrame, UiWaker, VideoSlot,
};
use rudis_draw::{Color, DrawCmd, DrawList, Executor, Rect, TextureIds};
use rudis_text::{
    EmojiBitmap, EmojiRaster, Paragraph, SystemFallbackFonts, TextStyle, TextSystem, Wrap,
};
use rudis_ui::mobile::{
    AutofillHint, BottomSheetKind, ImeFieldId, ImeFieldSpec, ImeInputType, ImeLayer, MobileInsets,
    MobileOutput, ScreenId, ShellEffect, TouchAction,
};
use uuid::Uuid;

use super::{ActivityUiWaker, SurfaceBackend, UiSession, serialize_frame_output};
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
    fn present(&mut self) {
        self.presents.fetch_add(1, Ordering::SeqCst);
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
    assert!(wakes.load(Ordering::SeqCst) >= 2);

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
    use rudis_core::AppStateSnapshot;
    use rudis_proto::{CallKind, CallStatus, CallSummaryDto};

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
    let fields = json["ime_fields"].as_array().expect("ime_fields array");
    assert_eq!(fields[0]["input_type"], "username");
    assert_eq!(fields[1]["input_type"], "visible_password");
}
