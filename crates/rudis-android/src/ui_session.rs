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
    AutofillHint, BackResult, ImeFieldId, ImeFieldSpec, ImeInputType, MobileFrameCtx, MobileInsets,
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
) -> Vec<u8> {
    let orientation = match output.orientation {
        MobileOrientation::Portrait => "portrait",
        MobileOrientation::LandscapeAllowed => "landscape_allowed",
    };
    let ime_fields = output
        .ime_fields
        .iter()
        .map(ime_field_to_json)
        .collect::<Vec<_>>();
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
        self.viewport_px = (0, 0);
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
            let exit_app = std::mem::take(&mut self.pending_exit_app);
            return Some(serialize_frame_output(
                &MobileOutput::default(),
                None,
                None,
                Some(host.storage().as_ref()),
                exit_app,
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
        Some(serialize_frame_output(
            &output,
            Some(&snapshot),
            active_chat_id,
            Some(host.storage().as_ref()),
            exit_app,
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
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use rudis_core::{
        CoreCommand, MediaDevice, MediaEngineError, SecretStoreError, UiVideoFrame, UiWaker,
        VideoSlot,
    };
    use rudis_draw::{Color, DrawCmd, DrawList, Executor, TextureIds};
    use rudis_text::{
        EmojiBitmap, EmojiRaster, Paragraph, SystemFallbackFonts, TextStyle, TextSystem, Wrap,
    };
    use rudis_ui::mobile::{MobileOutput, ShellEffect};
    use uuid::Uuid;

    use super::{ActivityUiWaker, SurfaceBackend, UiSession};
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

        let dir = std::env::temp_dir().join(format!("rudis-ui-session-{}", Uuid::new_v4()));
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
                waker: Arc::clone(&waker) as Arc<dyn UiWaker>,
            },
        )
        .expect("host init");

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

        let dir = std::env::temp_dir().join(format!("rudis-ui-call-join-{}", Uuid::new_v4()));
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
                waker: Arc::clone(&waker) as Arc<dyn UiWaker>,
            },
        )
        .expect("host init");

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

        let dir = std::env::temp_dir().join(format!("rudis-ui-exit-app-{}", Uuid::new_v4()));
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
                waker: Arc::clone(&waker) as Arc<dyn UiWaker>,
            },
        )
        .expect("host init");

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
}
