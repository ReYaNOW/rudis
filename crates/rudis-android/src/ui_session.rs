//! `Activity`-lifetime UI session (`UiSession`) and generation-guarded [`ActivityUiWaker`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rudis_core::{CoreCommand, FrameSink, MemoryTrimLevel, UiVideoFrame, UiWaker};
use rudis_draw::{DrawList, Executor, TextureIds};
use rudis_gl::GlExecutor;
use rudis_proto::AttachmentUploadMode;
use rudis_text::{BitmapEmojiRaster, SystemFallbackFonts, TextSystem};
use rudis_ui::mobile::{
    AutofillHint, ImeFieldId, ImeFieldSpec, ImeInputType, MobileFrameCtx, MobileInsets,
    MobileOrientation, MobileOutput, MobileUi, ShellEffect, TouchAction, TouchInput,
    safe_mobile_scale,
};
use rudis_ui::{AvatarTextureCache, VideoTexturePool};
use serde::Serialize;

use crate::RudisCoreHost;
use crate::protocol::{ActivityEvent, ProtocolError, TrimLevel, parse_activity_event};

/// Maximum avatar file size read from a temporary picked file (`16 MiB`).
const MAX_AVATAR_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Callback invoked by [`ActivityUiWaker::wake`] when an `Activity` is attached.
pub type WakeCallback = Arc<dyn Fn() + Send + Sync>;

/// Abstract EGL/surface backend so [`UiSession`] can be tested on Linux without Android EGL.
pub trait SurfaceBackend: Send {
    fn resize_surface(&mut self, width: u32, height: u32);
    fn destroy_surface(&mut self);
    fn present(&mut self);
}

/// Generation-guarded [`UiWaker`] holding an atomic/weak binding to the active `MainActivity`.
pub struct ActivityUiWaker {
    active_gen: AtomicU64,
    callback: Mutex<Option<(u64, WakeCallback)>>,
}

impl Default for ActivityUiWaker {
    fn default() -> Self {
        Self::new()
    }
}

impl ActivityUiWaker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active_gen: AtomicU64::new(0),
            callback: Mutex::new(None),
        }
    }

    /// Attaches a new `Activity` generation and optional wake callback.
    /// Rejects `activity_gen == 0` or generations older than the currently attached generation.
    pub fn attach(&self, activity_gen: u64, callback: Option<WakeCallback>) -> bool {
        if activity_gen == 0 {
            return false;
        }
        let mut guard = self.callback.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.active_gen.load(Ordering::Acquire);
        if activity_gen < current {
            return false;
        }
        self.active_gen.store(activity_gen, Ordering::Release);
        *guard = callback.map(|cb| (activity_gen, cb));
        true
    }

    /// Detaches only if `activity_gen` matches the currently active `Activity` generation.
    pub fn detach(&self, activity_gen: u64) -> bool {
        if activity_gen == 0 {
            return false;
        }
        let mut guard = self.callback.lock().unwrap_or_else(|e| e.into_inner());
        if self.active_gen.load(Ordering::Acquire) != activity_gen {
            return false;
        }
        self.active_gen.store(0, Ordering::Release);
        *guard = None;
        true
    }

    #[must_use]
    pub fn current_gen(&self) -> u64 {
        self.active_gen.load(Ordering::Acquire)
    }
}

impl UiWaker for ActivityUiWaker {
    fn wake(&self) {
        let current = self.active_gen.load(Ordering::Acquire);
        if current == 0 {
            return;
        }
        let cb = {
            let guard = self.callback.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some((cb_gen, cb)) if *cb_gen == current => Some(Arc::clone(cb)),
                _ => None,
            }
        };
        if let Some(cb) = cb {
            cb();
        }
    }
}

#[derive(Serialize)]
struct FrameJson<'a> {
    next_frame_ms: Option<u32>,
    orientation: &'static str,
    ime_fields: Vec<ImeFieldJson<'a>>,
    shell_effects: Vec<ShellEffectJson<'a>>,
}

#[derive(Serialize)]
struct ImeFieldJson<'a> {
    id: &'static str,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    text: &'a str,
    placeholder: &'a str,
    input_type: &'static str,
    autofill_hint: &'static str,
    focused: bool,
    multiline: bool,
    min_height_px: i32,
    max_height_px: i32,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ShellEffectJson<'a> {
    RequestCallJoin {
        chat_id: String,
        with_video: bool,
        accept_call_id: Option<String>,
    },
    RequestCameraEnable,
    OpenPhotoPicker,
    OpenFilePicker,
    OpenAvatarPicker,
    SaveToDownloads {
        local_path: &'a str,
        filename: &'a str,
        mime: &'a str,
    },
    CopyToClipboard {
        text: &'a str,
    },
}

fn serialize_frame_output(output: &MobileOutput) -> Vec<u8> {
    let orientation = match output.orientation {
        MobileOrientation::Portrait => "portrait",
        MobileOrientation::LandscapeAllowed => "landscape_allowed",
    };
    let ime_fields = output
        .ime_fields
        .iter()
        .map(ime_field_to_json)
        .collect::<Vec<_>>();
    let shell_effects = output
        .shell_effects
        .iter()
        .map(shell_effect_to_json)
        .collect::<Vec<_>>();
    let payload = FrameJson {
        next_frame_ms: output.next_frame_ms,
        orientation,
        ime_fields,
        shell_effects,
    };
    serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec())
}

fn ime_field_to_json(field: &ImeFieldSpec) -> ImeFieldJson<'_> {
    let input_type = match field.input_type {
        ImeInputType::Text => "text",
        ImeInputType::Url => "url",
        ImeInputType::Password => "password",
        ImeInputType::MultilineMessage => "multiline_message",
        ImeInputType::Search => "search",
    };
    let autofill_hint = match field.autofill_hint {
        AutofillHint::None => "none",
        AutofillHint::Username => "username",
        AutofillHint::Password => "password",
        AutofillHint::NewUsername => "new_username",
        AutofillHint::NewPassword => "new_password",
    };
    ImeFieldJson {
        id: field.id.as_str(),
        x: field.rect_px.x,
        y: field.rect_px.y,
        w: field.rect_px.w,
        h: field.rect_px.h,
        text: &field.text,
        placeholder: &field.placeholder,
        input_type,
        autofill_hint,
        focused: field.focused,
        multiline: field.multiline,
        min_height_px: field.min_height_px,
        max_height_px: field.max_height_px,
    }
}

fn shell_effect_to_json(effect: &ShellEffect) -> ShellEffectJson<'_> {
    match effect {
        ShellEffect::RequestCallJoin {
            chat_id,
            with_video,
            accept_call_id,
        } => ShellEffectJson::RequestCallJoin {
            chat_id: chat_id.to_string(),
            with_video: *with_video,
            accept_call_id: accept_call_id.map(|id| id.to_string()),
        },
        ShellEffect::RequestCameraEnable => ShellEffectJson::RequestCameraEnable,
        ShellEffect::OpenPhotoPicker => ShellEffectJson::OpenPhotoPicker,
        ShellEffect::OpenFilePicker => ShellEffectJson::OpenFilePicker,
        ShellEffect::OpenAvatarPicker => ShellEffectJson::OpenAvatarPicker,
        ShellEffect::SaveToDownloads {
            local_path,
            filename,
            mime,
        } => ShellEffectJson::SaveToDownloads {
            local_path,
            filename,
            mime,
        },
        ShellEffect::CopyToClipboard(text) => ShellEffectJson::CopyToClipboard { text },
    }
}

struct VecFrameSink<'a>(&'a mut Vec<UiVideoFrame>);

impl FrameSink for VecFrameSink<'_> {
    fn on_frame(&mut self, frame: &UiVideoFrame) {
        self.0.push(frame.clone());
    }
}

/// `MainActivity`-lifetime UI session owning EGL surface state, executor, and GPU caches.
pub struct UiSession<E: Executor = GlExecutor> {
    activity_gen: u64,
    waker: Arc<ActivityUiWaker>,
    surface_backend: Box<dyn SurfaceBackend>,
    executor: Option<E>,
    text: TextSystem,
    mobile_ui: MobileUi,
    avatars: AvatarTextureCache,
    videos: VideoTexturePool,
    draw_list: DrawList,
    video_frames_scratch: Vec<UiVideoFrame>,
    viewport_px: (u32, u32),
    density: f32,
}

impl<E: Executor> UiSession<E> {
    #[must_use]
    pub fn new(
        waker: Arc<ActivityUiWaker>,
        surface_backend: Box<dyn SurfaceBackend>,
        text: TextSystem,
    ) -> Self {
        Self {
            activity_gen: 0,
            waker,
            surface_backend,
            executor: None,
            text,
            mobile_ui: MobileUi::new(),
            avatars: AvatarTextureCache::new(),
            videos: VideoTexturePool::new(),
            draw_list: DrawList::new(),
            video_frames_scratch: Vec::with_capacity(8),
            viewport_px: (0, 0),
            density: 2.0,
        }
    }

    #[must_use]
    pub fn with_headless_defaults(
        waker: Arc<ActivityUiWaker>,
        surface_backend: Box<dyn SurfaceBackend>,
    ) -> Self {
        let text = TextSystem::new(
            Box::new(SystemFallbackFonts::headless()),
            Box::new(BitmapEmojiRaster::bundled_only()),
            TextureIds::new(),
        );
        Self::new(waker, surface_backend, text)
    }

    #[must_use]
    pub fn activity_gen(&self) -> u64 {
        self.activity_gen
    }

    #[must_use]
    pub fn is_active_gen(&self, activity_gen: u64) -> bool {
        activity_gen != 0 && self.activity_gen == activity_gen
    }

    #[must_use]
    pub fn has_executor(&self) -> bool {
        self.executor.is_some()
    }

    pub fn videos_mut(&mut self) -> &mut VideoTexturePool {
        &mut self.videos
    }

    pub fn attach_activity(&mut self, activity_gen: u64, wake_cb: Option<WakeCallback>) -> bool {
        if activity_gen == 0 || activity_gen < self.activity_gen {
            return false;
        }
        self.activity_gen = activity_gen;
        let _ = self.waker.attach(activity_gen, wake_cb);
        true
    }

    pub fn detach_activity(&mut self, activity_gen: u64) -> bool {
        if !self.is_active_gen(activity_gen) {
            return false;
        }
        if self.executor.is_some() {
            let _ = self.on_surface_destroyed(activity_gen);
        }
        let _ = self.waker.detach(activity_gen);
        self.activity_gen = 0;
        true
    }

    pub fn on_surface_created(&mut self, activity_gen: u64, executor: E) -> bool {
        if !self.is_active_gen(activity_gen) {
            return false;
        }
        if self.executor.is_some() {
            self.mobile_ui
                .on_gpu_lost(&mut self.text, &mut self.avatars, &mut self.videos);
            self.executor = None;
        }
        self.executor = Some(executor);
        true
    }

    pub fn on_surface_changed(
        &mut self,
        activity_gen: u64,
        width: u32,
        height: u32,
        density: f32,
    ) -> bool {
        if !self.is_active_gen(activity_gen) {
            return false;
        }
        self.viewport_px = (width, height);
        self.density = safe_mobile_scale(density);
        self.surface_backend.resize_surface(width, height);
        true
    }

    /// Handles `surfaceDestroyed`: resets all GPU caches via [`MobileUi::on_gpu_lost`] and
    /// drops the executor without issuing any GL calls, then releases the EGL surface.
    pub fn on_surface_destroyed(&mut self, activity_gen: u64) -> bool {
        if !self.is_active_gen(activity_gen) {
            return false;
        }
        self.mobile_ui
            .on_gpu_lost(&mut self.text, &mut self.avatars, &mut self.videos);
        self.executor = None;
        self.surface_backend.destroy_surface();
        true
    }

    pub fn on_touch(
        &mut self,
        activity_gen: u64,
        action: TouchAction,
        pointer_id: i32,
        x: f32,
        y: f32,
        time_nanos: u64,
    ) -> bool {
        if !self.is_active_gen(activity_gen) {
            return false;
        }
        self.mobile_ui.on_touch(TouchInput {
            action,
            pointer_id,
            x,
            y,
            time_nanos,
        });
        self.waker.wake();
        true
    }

    pub fn on_insets(
        &mut self,
        activity_gen: u64,
        top_px: i32,
        bottom_px: i32,
        ime_px: i32,
    ) -> bool {
        if !self.is_active_gen(activity_gen) {
            return false;
        }
        self.mobile_ui.on_insets(MobileInsets {
            top_px,
            bottom_px,
            ime_px,
        });
        self.waker.wake();
        true
    }

    /// Parses and dispatches an `Activity`-scope JSON event (`nativeActivityEvent`).
    pub fn on_activity_event(
        &mut self,
        activity_gen: u64,
        host: &RudisCoreHost,
        bytes: &[u8],
    ) -> Result<bool, ProtocolError> {
        if !self.is_active_gen(activity_gen) {
            return Ok(false);
        }
        let event = parse_activity_event(bytes)?;
        self.dispatch_activity_event(host, event);
        self.waker.wake();
        Ok(true)
    }

    fn dispatch_activity_event(&mut self, host: &RudisCoreHost, event: ActivityEvent) {
        match event {
            ActivityEvent::SetAppForeground { foreground } => {
                let _ = host
                    .runtime()
                    .send_command(CoreCommand::SetAppForeground(foreground));
            }
            ActivityEvent::BackPressed => {
                let _ = self.mobile_ui.on_back();
            }
            ActivityEvent::TextInput { field_id, text, .. } => {
                if let Some(id) = ImeFieldId::parse(&field_id) {
                    self.mobile_ui.on_ime_text(id, text);
                }
            }
            ActivityEvent::TextSubmit { field_id } => {
                if let Some(id) = ImeFieldId::parse(&field_id) {
                    // Keep focus synchronized; screen-specific submit actions run via touch/UI.
                    self.mobile_ui.ime_mut().set_focused_field(Some(id));
                }
            }
            ActivityEvent::UploadPickedFile {
                session_epoch,
                chat_id,
                path,
                filename,
                mime_type,
                mode,
            } => {
                if session_epoch != host.session_epoch() {
                    let _ = std::fs::remove_file(&path);
                    return;
                }
                let upload_mode = if mode == "image" || mode == "media" {
                    AttachmentUploadMode::Image
                } else {
                    AttachmentUploadMode::File
                };
                let _ = host
                    .runtime()
                    .send_command(CoreCommand::UploadAttachmentFromPath {
                        chat_id,
                        path: PathBuf::from(path),
                        filename,
                        mime_type,
                        mode: upload_mode,
                        delete_source: true,
                    });
            }
            ActivityEvent::AvatarPickedFile {
                session_epoch,
                path,
                filename,
            } => {
                if session_epoch != host.session_epoch() {
                    let _ = std::fs::remove_file(&path);
                    return;
                }
                if let Ok(meta) = std::fs::metadata(&path)
                    && meta.len() <= MAX_AVATAR_FILE_BYTES
                    && let Ok(bytes) = std::fs::read(&path)
                {
                    let _ = host
                        .runtime()
                        .send_command(CoreCommand::UploadMyAvatar { bytes, filename });
                }
                let _ = std::fs::remove_file(&path);
            }
            ActivityEvent::PermissionResult { .. } => {}
            ActivityEvent::SetCameraEnabled { enabled } => {
                let _ = host
                    .runtime()
                    .send_command(CoreCommand::SetCameraEnabled(enabled));
            }
            ActivityEvent::TrimMemory { level } => {
                let core_level = match level {
                    TrimLevel::Moderate => MemoryTrimLevel::Moderate,
                    TrimLevel::Critical => MemoryTrimLevel::Critical,
                };
                if core_level == MemoryTrimLevel::Critical
                    && host.media().current_call_session_id() == 0
                {
                    rudis_denoise::FE_SLOT.free_if_idle();
                }
                let _ = host.runtime().send_command(CoreCommand::TrimMemory {
                    level: core_level,
                    pinned_image_ids: self.mobile_ui.pinned_image_ids(),
                    pinned_avatar_ids: self.mobile_ui.pinned_avatar_ids(),
                });
            }
        }
    }

    /// Renders one frame for `activity_gen`, executes GPU commands, presents, dispatches core commands,
    /// and returns UTF-8 JSON `{ next_frame_ms, orientation, ime_fields, shell_effects }`.
    pub fn render_frame(
        &mut self,
        activity_gen: u64,
        host: &RudisCoreHost,
        frame_time_nanos: u64,
    ) -> Option<Vec<u8>> {
        if !self.is_active_gen(activity_gen) {
            return None;
        }
        if self.viewport_px.0 == 0 || self.viewport_px.1 == 0 {
            return Some(serialize_frame_output(&MobileOutput::default()));
        }

        let snapshot = host.runtime().snapshot();
        self.video_frames_scratch.clear();
        {
            let mut sink = VecFrameSink(&mut self.video_frames_scratch);
            host.runtime().poll_video_frames(&mut sink);
        }

        let mut output = self.mobile_ui.frame(MobileFrameCtx {
            snapshot: &snapshot,
            video_frames: &self.video_frames_scratch,
            list: &mut self.draw_list,
            text: &mut self.text,
            avatars: &mut self.avatars,
            videos: &mut self.videos,
            viewport_px: self.viewport_px,
            scale: self.density,
            frame_time_nanos,
        });

        if self.text.atlas_overflowed() {
            let _ = self.text.begin_frame(&mut self.draw_list);
            output = self.mobile_ui.frame(MobileFrameCtx {
                snapshot: &snapshot,
                video_frames: &self.video_frames_scratch,
                list: &mut self.draw_list,
                text: &mut self.text,
                avatars: &mut self.avatars,
                videos: &mut self.videos,
                viewport_px: self.viewport_px,
                scale: self.density,
                frame_time_nanos,
            });
        }
        let _ = self.text.begin_frame(&mut self.draw_list);

        if let Some(executor) = self.executor.as_mut() {
            executor.execute(&self.draw_list);
            self.surface_backend.present();
        }

        for cmd in &output.commands {
            let _ = host.runtime().send_command(cmd.clone());
        }

        Some(serialize_frame_output(&output))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rudis_core::{UiVideoFrame, UiWaker, VideoSlot};
    use rudis_draw::{DrawCmd, DrawList, Executor};

    use super::{ActivityUiWaker, SurfaceBackend, UiSession};

    struct CountingBackend {
        destroys: Arc<AtomicUsize>,
    }

    impl SurfaceBackend for CountingBackend {
        fn resize_surface(&mut self, _width: u32, _height: u32) {}
        fn destroy_surface(&mut self) {
            self.destroys.fetch_add(1, Ordering::SeqCst);
        }
        fn present(&mut self) {}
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

    #[test]
    fn test_ui_session_activity_gen_drops_stale_detach_and_waker_noop_when_detached() {
        let waker = Arc::new(ActivityUiWaker::new());
        let destroys = Arc::new(AtomicUsize::new(0));
        let mut session = UiSession::<CountingExecutor>::with_headless_defaults(
            Arc::clone(&waker),
            Box::new(CountingBackend {
                destroys: Arc::clone(&destroys),
            }),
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
            Box::new(CountingBackend {
                destroys: Arc::clone(&destroys),
            }),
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
}
