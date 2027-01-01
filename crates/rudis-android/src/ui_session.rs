//! `Activity`-lifetime UI session (`UiSession`) and generation-guarded [`ActivityUiWaker`].

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rudis_core::{
    AppStateSnapshot, CoreCommand, FrameSink, MemoryTrimLevel, StateStorage, UiVideoFrame, UiWaker,
};
use rudis_draw::{DrawList, Executor, TextureIds};
use rudis_gl::GlExecutor;
use rudis_proto::{AttachmentUploadMode, CallKind, CallStatus};
use rudis_text::{BitmapEmojiRaster, SystemFallbackFonts, TextSystem};
use rudis_ui::mobile::{
    AutofillHint, BackResult, ImeFieldId, ImeFieldSpec, MobileFrameCtx, MobileInsets,
    MobileOrientation, MobileOutput, MobileUi, ScreenId, ShellEffect, TouchAction, TouchInput,
    safe_mobile_scale,
};
use rudis_ui::{AvatarTextureCache, VideoTexturePool};
use serde::Serialize;
use uuid::Uuid;

use crate::RudisCoreHost;
use crate::protocol::{ActivityEvent, ProtocolError, TrimLevel, parse_activity_event};
use crate::storage::AndroidStateStorage;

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
    back_intercept: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    ime_fields: Option<Vec<ImeFieldJson<'a>>>,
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
    OpenPhotoPicker {
        #[serde(skip_serializing_if = "Option::is_none")]
        chat_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_attachment_bytes: Option<u64>,
    },
    OpenFilePicker {
        #[serde(skip_serializing_if = "Option::is_none")]
        chat_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_attachment_bytes: Option<u64>,
    },
    OpenAvatarPicker,
    SaveToDownloads {
        local_path: Cow<'a, str>,
        filename: &'a str,
        mime: &'a str,
    },
    CopyToClipboard {
        text: &'a str,
    },
    ExitApp,
}

pub(crate) fn serialize_frame_output(
    output: &MobileOutput,
    snapshot: Option<&AppStateSnapshot>,
    active_chat_id: Option<Uuid>,
    storage: Option<&AndroidStateStorage>,
    exit_app: bool,
    back_intercept: bool,
    include_ime_fields: bool,
) -> Vec<u8> {
    let orientation = match output.orientation {
        MobileOrientation::Portrait => "portrait",
        MobileOrientation::LandscapeAllowed => "landscape_allowed",
    };
    let ime_fields = if include_ime_fields {
        Some(
            output
                .ime_fields
                .iter()
                .map(ime_field_to_json)
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };
    let picker_chat_id = active_chat_id.or_else(|| snapshot.and_then(|s| s.selected_chat_id));
    let max_attachment_bytes = snapshot
        .and_then(|s| s.server_info.as_ref())
        .and_then(|info| u64::try_from(info.max_attachment_bytes).ok())
        .filter(|&bytes| bytes > 0);
    let mut shell_effects = output
        .shell_effects
        .iter()
        .map(|effect| shell_effect_to_json(effect, picker_chat_id, max_attachment_bytes, storage))
        .collect::<Vec<_>>();
    if exit_app {
        shell_effects.push(ShellEffectJson::ExitApp);
    }
    let payload = FrameJson {
        next_frame_ms: output.next_frame_ms,
        orientation,
        back_intercept,
        ime_fields,
        shell_effects,
    };
    serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec())
}

fn ime_field_to_json(field: &ImeFieldSpec) -> ImeFieldJson<'_> {
    let input_type = field.input_type.as_str();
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

fn shell_effect_to_json<'a>(
    effect: &'a ShellEffect,
    picker_chat_id: Option<Uuid>,
    max_attachment_bytes: Option<u64>,
    storage: Option<&AndroidStateStorage>,
) -> ShellEffectJson<'a> {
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
        ShellEffect::OpenPhotoPicker => ShellEffectJson::OpenPhotoPicker {
            chat_id: picker_chat_id.map(|id| id.to_string()),
            max_attachment_bytes,
        },
        ShellEffect::OpenFilePicker => ShellEffectJson::OpenFilePicker {
            chat_id: picker_chat_id.map(|id| id.to_string()),
            max_attachment_bytes,
        },
        ShellEffect::OpenAvatarPicker => ShellEffectJson::OpenAvatarPicker,
        ShellEffect::SaveToDownloads {
            local_path,
            filename,
            mime,
        } => {
            let resolved_path = if Path::new(local_path).is_absolute() {
                Cow::Borrowed(local_path.as_str())
            } else if let Some(resolved) = storage.and_then(|s| s.resolve_path(local_path)) {
                Cow::Owned(resolved.to_string_lossy().into_owned())
            } else {
                Cow::Borrowed(local_path.as_str())
            };
            ShellEffectJson::SaveToDownloads {
                local_path: resolved_path,
                filename,
                mime,
            }
        }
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
    prep_draw_list: DrawList,
    video_frames_scratch: Vec<UiVideoFrame>,
    viewport_px: (u32, u32),
    density: f32,
    pending_exit_app: bool,
    last_sent_ime_fields: Option<Vec<ImeFieldSpec>>,
}

fn resolve_call_join_command(
    snapshot: &AppStateSnapshot,
    chat_id: Uuid,
    with_video: bool,
    accept_call_id: Option<Uuid>,
) -> CoreCommand {
    if let Some(call_id) = accept_call_id {
        return CoreCommand::AcceptCall {
            call_id,
            with_video,
        };
    }
    if let Some(summary) = snapshot.active_calls_by_chat.get(&chat_id)
        && summary.kind == CallKind::Group
        && summary.status == CallStatus::Active
    {
        return CoreCommand::JoinCall {
            call_id: summary.id,
            with_video,
        };
    }
    CoreCommand::StartCall {
        chat_id,
        with_video,
    }
}

impl<E: Executor> UiSession<E> {
    #[must_use]
    pub fn new(
        waker: Arc<ActivityUiWaker>,
        surface_backend: Box<dyn SurfaceBackend>,
        text: TextSystem,
    ) -> Self {
        let mut mobile_ui = MobileUi::new();
        mobile_ui.set_native_ime_overlay(true);
        Self {
            activity_gen: 0,
            waker,
            surface_backend,
            executor: None,
            text,
            mobile_ui,
            avatars: AvatarTextureCache::new(),
            videos: VideoTexturePool::new(),
            draw_list: DrawList::new(),
            prep_draw_list: DrawList::new(),
            video_frames_scratch: Vec::with_capacity(8),
            viewport_px: (0, 0),
            density: 2.0,
            pending_exit_app: false,
            last_sent_ime_fields: None,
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
        if self.activity_gen != 0 && activity_gen > self.activity_gen {
            if self.executor.is_some() {
                self.mobile_ui
                    .on_gpu_lost(&mut self.text, &mut self.avatars, &mut self.videos);
                self.executor = None;
                self.surface_backend.destroy_surface();
            }
            self.viewport_px = (0, 0);
            self.pending_exit_app = false;
            self.last_sent_ime_fields = None;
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
        self.pending_exit_app = false;
        self.last_sent_ime_fields = None;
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
        self.last_sent_ime_fields = None;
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
        self.viewport_px = (0, 0);
        self.last_sent_ime_fields = None;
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
        true
    }

    pub fn on_insets(
        &mut self,
        activity_gen: u64,
        top_px: i32,
        bottom_px: i32,
        left_px: i32,
        right_px: i32,
        ime_px: i32,
    ) -> bool {
        if !self.is_active_gen(activity_gen) {
            return false;
        }
        self.mobile_ui.on_insets(
            MobileInsets::new(top_px, bottom_px, ime_px).with_horizontal(left_px, right_px),
        );
        true
    }

    pub fn on_field_height(&mut self, activity_gen: u64, field_id: &str, height_px: f32) -> bool {
        if !self.is_active_gen(activity_gen) || !height_px.is_finite() || height_px <= 0.0 {
            return false;
        }
        let Some(id) = ImeFieldId::parse(field_id) else {
            return false;
        };
        self.mobile_ui.on_field_height(id, height_px);
        true
    }

    pub fn on_field_focus(&mut self, activity_gen: u64, field_id: &str, focused: bool) -> bool {
        if !self.is_active_gen(activity_gen) {
            return false;
        }
        let Some(id) = ImeFieldId::parse(field_id) else {
            return false;
        };
        self.mobile_ui.on_field_focus(id, focused);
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
                if foreground {
                    self.last_sent_ime_fields = None;
                } else {
                    self.mobile_ui.on_app_background();
                }
                let _ = host
                    .runtime()
                    .send_command(CoreCommand::SetAppForeground(foreground));
            }
            ActivityEvent::BackPressed => {
                if self.mobile_ui.on_back() == BackResult::ExitApp {
                    self.pending_exit_app = true;
                }
            }
            ActivityEvent::TextInput { field_id, text, .. } => {
                if let Some(id) = ImeFieldId::parse(&field_id) {
                    self.mobile_ui.on_ime_text(id, text);
                }
            }
            ActivityEvent::TextSubmit { field_id } => {
                if let Some(id) = ImeFieldId::parse(&field_id) {
                    self.mobile_ui.on_ime_submit(id);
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
            ActivityEvent::CallJoinApproved {
                chat_id,
                with_video,
                accept_call_id,
            } => {
                let snapshot = host.runtime().snapshot();
                let cmd = resolve_call_join_command(&snapshot, chat_id, with_video, accept_call_id);
                let _ = host.runtime().send_command(cmd);
            }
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
            ActivityEvent::OpenFromNotification { chat_id, open_call } => {
                let snapshot = host.runtime().snapshot();
                if open_call {
                    if snapshot.active_call.is_some()
                        && self.mobile_ui.stack().current_screen() != ScreenId::Auth
                        && self.mobile_ui.stack().current_screen() != ScreenId::Call
                    {
                        while self.mobile_ui.stack().has_interactive_overlay() {
                            let _ = self.mobile_ui.on_back();
                        }
                        if self.mobile_ui.ime().is_picker_open() {
                            let _ = self.mobile_ui.on_back();
                        }
                        self.mobile_ui.ime_mut().set_focused_field(None);
                        self.mobile_ui.stack_mut().push_screen(ScreenId::Call);
                    }
                } else if let Some(target_chat_id) = chat_id
                    && snapshot.auth_phase == rudis_core::AuthPhase::Authenticated
                {
                    if self.mobile_ui.stack().current_screen() != ScreenId::Chat(target_chat_id) {
                        self.mobile_ui.ime_mut().set_picker_open(false);
                        self.mobile_ui.ime_mut().set_focused_field(None);
                        self.mobile_ui.stack_mut().replace_root(ScreenId::Chats);
                        self.mobile_ui
                            .stack_mut()
                            .push_screen(ScreenId::Chat(target_chat_id));
                    }
                    let _ = host.runtime().send_command(CoreCommand::SelectChat {
                        chat_id: Some(target_chat_id),
                    });
                }
            }
        }
    }

    fn execute_frame_passes<F>(&mut self, mut render_pass: F) -> MobileOutput
    where
        F: FnMut(FramePassCtx<'_>) -> MobileOutput,
    {
        self.prep_draw_list
            .begin(self.viewport_px.0, self.viewport_px.1, self.density, None);
        let _ = self.text.begin_frame(&mut self.prep_draw_list);

        let mut output = render_pass(FramePassCtx {
            mobile_ui: &mut self.mobile_ui,
            list: &mut self.draw_list,
            text: &mut self.text,
            avatars: &mut self.avatars,
            videos: &mut self.videos,
            video_frames: &self.video_frames_scratch,
            viewport_px: self.viewport_px,
            scale: self.density,
        });

        if self.text.atlas_overflowed() {
            self.prep_draw_list
                .begin(self.viewport_px.0, self.viewport_px.1, self.density, None);
            let _ = self.text.begin_frame(&mut self.prep_draw_list);
            let retry = render_pass(FramePassCtx {
                mobile_ui: &mut self.mobile_ui,
                list: &mut self.draw_list,
                text: &mut self.text,
                avatars: &mut self.avatars,
                videos: &mut self.videos,
                video_frames: &self.video_frames_scratch,
                viewport_px: self.viewport_px,
                scale: self.density,
            });
            output.commands.extend(retry.commands);
            output.shell_effects.extend(retry.shell_effects);
            output.ime_fields = retry.ime_fields;
            output.next_frame_ms = retry.next_frame_ms;
            output.orientation = retry.orientation;
        }

        if let Some(executor) = self.executor.as_mut() {
            if !self.prep_draw_list.cmds().is_empty() {
                executor.execute(&self.prep_draw_list);
            }
            executor.execute(&self.draw_list);
            self.surface_backend.present();
        }

        output
    }

    /// Renders one frame for `activity_gen`, executes GPU commands, presents, dispatches core commands,
    /// and returns UTF-8 JSON `{ next_frame_ms, orientation, back_intercept, ime_fields?, shell_effects }`.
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
            let exit_app = std::mem::take(&mut self.pending_exit_app);
            return Some(serialize_frame_output(
                &MobileOutput::default(),
                None,
                None,
                Some(host.storage().as_ref()),
                exit_app,
                self.mobile_ui.back_intercept(),
                false,
            ));
        }

        let snapshot = host.runtime().snapshot();
        self.video_frames_scratch.clear();
        {
            let mut sink = VecFrameSink(&mut self.video_frames_scratch);
            host.runtime().poll_video_frames(&mut sink);
        }

        let output = self.execute_frame_passes(|ctx| {
            ctx.mobile_ui.frame(MobileFrameCtx {
                snapshot: &snapshot,
                video_frames: ctx.video_frames,
                list: ctx.list,
                text: ctx.text,
                avatars: ctx.avatars,
                videos: ctx.videos,
                viewport_px: ctx.viewport_px,
                scale: ctx.scale,
                frame_time_nanos,
            })
        });

        for cmd in &output.commands {
            let _ = host.runtime().send_command(cmd.clone());
        }

        let active_chat_id = match self.mobile_ui.stack().current_screen() {
            ScreenId::Chat(chat_id) => Some(chat_id),
            _ => snapshot.selected_chat_id,
        };
        let exit_app = std::mem::take(&mut self.pending_exit_app);
        let include_ime_fields = self.last_sent_ime_fields.as_ref() != Some(&output.ime_fields);
        if include_ime_fields {
            self.last_sent_ime_fields = Some(output.ime_fields.clone());
        }
        Some(serialize_frame_output(
            &output,
            Some(&snapshot),
            active_chat_id,
            Some(host.storage().as_ref()),
            exit_app,
            self.mobile_ui.back_intercept(),
            include_ime_fields,
        ))
    }
}

struct FramePassCtx<'a> {
    mobile_ui: &'a mut MobileUi,
    list: &'a mut DrawList,
    text: &'a mut TextSystem,
    avatars: &'a mut AvatarTextureCache,
    videos: &'a mut VideoTexturePool,
    video_frames: &'a [UiVideoFrame],
    viewport_px: (u32, u32),
    scale: f32,
}

#[cfg(test)]
#[path = "ui_session_tests.rs"]
mod tests;
