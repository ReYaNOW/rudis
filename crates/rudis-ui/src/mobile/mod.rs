//! Mobile UI engine (`MobileUi`) for the Stage 3 Android client and headless tests.
//!
//! Coordinates:
//! - Touch gesture recognition and `OverScroller` fling physics ([`gesture`]).
//! - Virtualized feed layout window ([`window`]).
//! - Screen & overlay navigation stack ([`stack`]).
//! - Layer-scoped native `EditText` / IME controller ([`ime`]).
//! - Bounded 16 MiB LRU [`ImageTextureCache`] for attachments & GIFs.
//! - Unified [`MobileUi::on_gpu_lost`] resetting all GPU texture pools and text atlas.
//! - Damage-driven frame scheduling (`next_frame_ms == None` in idle = 0 FPS).

pub mod auth;
pub mod call;
pub mod chat;
pub mod chats;
pub mod gesture;
pub(crate) mod icons;
pub mod image_cache;
pub mod ime;
mod ime_dispatch;
pub mod media_viewer;
pub mod picker;
pub mod settings;
pub mod stack;
pub mod window;

use std::collections::{HashMap, HashSet};

use rudis_core::traits::UiVideoFrame;
use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase, CoreCommand};
use rudis_draw::DrawList;
use rudis_text::{IconRasterizer, TextSystem};
use uuid::Uuid;

use crate::avatar_cache::AvatarTextureCache;
use crate::call_panel::VideoTexturePool;

pub use auth::{MobileAuthLayout, MobileAuthScreen, ServerProbeStatus};
pub use call::{MobileCallLayout, MobileCallScreen, RenderedCallTile};
pub use chat::{
    ChatSheetState, ChatSheetTab, MobileChatLayout, MobileChatScreen, RenderedMessageRow,
};
pub use chats::{
    MobileChatsLayout, MobileChatsScreen, NewChatSheetMode, NewChatSheetState,
    RenderedDmAcceptButton, RenderedGroupCallTree,
};
pub use gesture::{
    Gesture, GestureDrag, GestureNodeId, GestureRecognizer, GestureTarget, OverScroller,
    PinchZoomState, Spline, TouchAction, TouchInput, VelocityTracker, safe_mobile_scale,
};
pub use image_cache::{
    ImageCacheKey, ImageTextureCache, MOBILE_IMAGE_GPU_BUDGET_BYTES, THUMB_PX, VIEWER_PX,
};
pub use ime::{
    AuthImeLayout, AutofillHint, COMPOSER_MAX_HEIGHT_DP, COMPOSER_MIN_HEIGHT_DP,
    DEFAULT_IME_HEIGHT_DP, ImeAction, ImeController, ImeFieldId, ImeFieldSpec, ImeInputType,
    ImeLayer,
};
pub use media_viewer::{MediaViewerItem, MobileMediaViewer, MobileMediaViewerLayout};
pub use picker::{
    GifSubtab, MobilePicker, MobilePickerLayout, PICKER_SEARCH_DEBOUNCE_NS, PickerMode, PickerTab,
};
pub use settings::{MobileSettingsLayout, MobileSettingsScreen};
pub use stack::{
    BOTTOM_SHEET_DEADZONE_NS, BackResult, BottomSheetKind, OverlayKind, OverlayLayer, ScreenId,
    ScreenStack,
};
pub use window::{WORK_BUDGET_NS, Window, WindowItem};

/// Synthetic tap target for empty-background taps on `Auth` and `Settings`
/// so `Gesture::Tap` clears active IME focus without disturbing scroll drags.
const NODE_DISMISS_IME: GestureNodeId = GestureNodeId(90_000);

/// Allowed screen orientation requested from the Android `Activity`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MobileOrientation {
    #[default]
    Portrait,
    LandscapeAllowed,
}

/// Closed set of Android shell side-effects requested by `MobileUi`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellEffect {
    RequestCallJoin {
        chat_id: Uuid,
        with_video: bool,
        accept_call_id: Option<Uuid>,
    },
    RequestCameraEnable,
    OpenPhotoPicker,
    OpenFilePicker,
    OpenAvatarPicker,
    SaveToDownloads {
        local_path: String,
        filename: String,
        mime: String,
    },
    OpenFile {
        local_path: String,
        mime: String,
    },
    CopyToClipboard(String),
}

/// System bar, display cutout, and IME insets in physical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MobileInsets {
    pub top_px: i32,
    pub bottom_px: i32,
    pub left_px: i32,
    pub right_px: i32,
    pub ime_px: i32,
}

impl MobileInsets {
    #[must_use]
    pub const fn new(top_px: i32, bottom_px: i32, ime_px: i32) -> Self {
        Self {
            top_px,
            bottom_px,
            left_px: 0,
            right_px: 0,
            ime_px,
        }
    }

    #[must_use]
    pub const fn with_horizontal(mut self, left_px: i32, right_px: i32) -> Self {
        self.left_px = left_px;
        self.right_px = right_px;
        self
    }
}

/// Per-frame context passed into [`MobileUi::frame`].
pub struct MobileFrameCtx<'a> {
    pub snapshot: &'a AppStateSnapshot,
    pub video_frames: &'a [UiVideoFrame],
    pub list: &'a mut DrawList,
    pub text: &'a mut TextSystem,
    pub avatars: &'a mut AvatarTextureCache,
    pub videos: &'a mut VideoTexturePool,
    pub viewport_px: (u32, u32),
    pub scale: f32,
    pub frame_time_nanos: u64,
}

/// Per-frame output returned by [`MobileUi::frame`] to the Android shell.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MobileOutput {
    pub commands: Vec<CoreCommand>,
    pub shell_effects: Vec<ShellEffect>,
    pub ime_fields: Vec<ImeFieldSpec>,
    /// Next frame delay in ms: `None` in idle (0 FPS), `Some(33)` for spinners,
    /// `Some(0)` for active fling/video animations.
    pub next_frame_ms: Option<u32>,
    pub orientation: MobileOrientation,
}

const PENDING_CREATED_CHAT_TIMEOUT_NS: u64 = 15_000_000_000;

#[derive(Clone, Debug)]
struct PendingCreatedChat {
    prev_selected_chat_id: Option<Uuid>,
    known_chat_ids: HashSet<Uuid>,
    armed_at_ns: u64,
}

/// Root mobile UI state machine and dispatcher.
pub struct MobileUi {
    stack: ScreenStack,
    ime: ImeController,
    recognizer: GestureRecognizer,
    scroller: OverScroller,
    fling_in_picker: bool,
    pinch_zoom: PinchZoomState,
    images: ImageTextureCache,
    icons: IconRasterizer,
    auth: MobileAuthScreen,
    chats: MobileChatsScreen,
    chat: MobileChatScreen,
    call: MobileCallScreen,
    settings: MobileSettingsScreen,
    picker: MobilePicker,
    media_viewer: MobileMediaViewer,
    insets: MobileInsets,
    viewport_px: (u32, u32),
    scale: f32,
    last_frame_time_nanos: u64,
    fullscreen_live: bool,
    had_active_call: bool,
    active_chat_id: Option<Uuid>,
    pending_created_chat: Option<PendingCreatedChat>,
    last_selected_chat_id: Option<Uuid>,
    last_known_chat_ids: HashSet<Uuid>,
    native_ime_overlay: bool,
    pending_commands: Vec<CoreCommand>,
    pending_shell_effects: Vec<ShellEffect>,
    ime_texts: HashMap<ImeFieldId, String>,
    pinned_avatars: HashSet<Uuid>,
    pinned_images: HashSet<Uuid>,
    gesture_scratch: Vec<Gesture>,
}

impl Default for MobileUi {
    fn default() -> Self {
        Self::new()
    }
}

impl MobileUi {
    #[must_use]
    pub fn new() -> Self {
        Self {
            stack: ScreenStack::new(ScreenId::Auth),
            ime: ImeController::new(),
            recognizer: GestureRecognizer::new(2.0),
            scroller: OverScroller::new(2.0),
            fling_in_picker: false,
            pinch_zoom: PinchZoomState::default(),
            images: ImageTextureCache::new(),
            icons: IconRasterizer::new(2.0),
            auth: MobileAuthScreen::new(),
            chats: MobileChatsScreen::new(),
            chat: MobileChatScreen::new(),
            call: MobileCallScreen::new(),
            settings: MobileSettingsScreen::new(),
            picker: MobilePicker::new(),
            media_viewer: MobileMediaViewer::new(),
            insets: MobileInsets::default(),
            viewport_px: (0, 0),
            scale: 2.0,
            last_frame_time_nanos: 0,
            fullscreen_live: false,
            had_active_call: false,
            active_chat_id: None,
            pending_created_chat: None,
            last_selected_chat_id: None,
            last_known_chat_ids: HashSet::new(),
            native_ime_overlay: false,
            pending_commands: Vec::new(),
            pending_shell_effects: Vec::new(),
            ime_texts: HashMap::new(),
            pinned_avatars: HashSet::new(),
            pinned_images: HashSet::new(),
            gesture_scratch: Vec::with_capacity(8),
        }
    }

    #[must_use]
    pub fn stack(&self) -> &ScreenStack {
        &self.stack
    }

    pub fn stack_mut(&mut self) -> &mut ScreenStack {
        &mut self.stack
    }

    /// Replaces the root screen on the stack and cleans up transient state
    /// from any exited screens, overlays, or active chats.
    pub fn replace_root(&mut self, root: ScreenId) {
        self.pending_created_chat = None;
        self.sync_active_chat();
        let next_screens = [root];
        self.cleanup_exited_ui_state(&next_screens);
        self.stack.replace_root(root);
        self.sync_active_chat();
    }

    /// Atomically replaces the stack with `[ScreenId::Chats, ScreenId::Chat(chat_id)]`,
    /// cleaning up exited screens/overlays and any previously active different chat
    /// without queuing a stale `SelectChat { chat_id: None }`.
    pub fn open_chat_from_root(&mut self, chat_id: Uuid) {
        self.pending_created_chat = None;
        self.sync_active_chat();
        let next_screens = [ScreenId::Chats, ScreenId::Chat(chat_id)];
        self.cleanup_exited_ui_state(&next_screens);
        self.stack.replace_root(ScreenId::Chats);
        self.stack.push_screen(ScreenId::Chat(chat_id));
        if self.active_chat_id.is_some_and(|prev| prev != chat_id) {
            self.cleanup_chat_exit_state();
        }
        self.pending_commands
            .retain(|cmd| !matches!(cmd, CoreCommand::SelectChat { .. }));
        self.active_chat_id = Some(chat_id);
    }

    #[must_use]
    pub fn ime(&self) -> &ImeController {
        &self.ime
    }

    pub fn ime_mut(&mut self) -> &mut ImeController {
        &mut self.ime
    }

    #[must_use]
    pub fn images(&self) -> &ImageTextureCache {
        &self.images
    }

    pub fn images_mut(&mut self) -> &mut ImageTextureCache {
        &mut self.images
    }

    #[must_use]
    pub fn insets(&self) -> MobileInsets {
        self.insets
    }

    #[must_use]
    pub const fn native_ime_overlay(&self) -> bool {
        self.native_ime_overlay
    }

    pub fn set_native_ime_overlay(&mut self, enabled: bool) {
        self.native_ime_overlay = enabled;
    }

    #[must_use]
    pub fn scroller(&self) -> &OverScroller {
        &self.scroller
    }

    #[must_use]
    pub fn pinch_zoom(&self) -> &PinchZoomState {
        &self.pinch_zoom
    }

    #[must_use]
    pub fn auth(&self) -> &MobileAuthScreen {
        &self.auth
    }

    pub fn auth_mut(&mut self) -> &mut MobileAuthScreen {
        &mut self.auth
    }

    #[must_use]
    pub fn chats(&self) -> &MobileChatsScreen {
        &self.chats
    }

    pub fn chats_mut(&mut self) -> &mut MobileChatsScreen {
        &mut self.chats
    }

    #[must_use]
    pub fn chat(&self) -> &MobileChatScreen {
        &self.chat
    }

    pub fn chat_mut(&mut self) -> &mut MobileChatScreen {
        &mut self.chat
    }

    #[must_use]
    pub fn call(&self) -> &MobileCallScreen {
        &self.call
    }

    pub fn call_mut(&mut self) -> &mut MobileCallScreen {
        &mut self.call
    }

    #[must_use]
    pub fn settings(&self) -> &MobileSettingsScreen {
        &self.settings
    }

    pub fn settings_mut(&mut self) -> &mut MobileSettingsScreen {
        &mut self.settings
    }

    #[must_use]
    pub fn picker(&self) -> &MobilePicker {
        &self.picker
    }

    pub fn picker_mut(&mut self) -> &mut MobilePicker {
        &mut self.picker
    }

    #[must_use]
    pub fn media_viewer(&self) -> &MobileMediaViewer {
        &self.media_viewer
    }

    pub fn media_viewer_mut(&mut self) -> &mut MobileMediaViewer {
        &mut self.media_viewer
    }

    pub fn open_media_viewer(&mut self, item: MediaViewerItem) {
        self.close_picker();
        self.pinch_zoom.reset();
        self.media_viewer.open(item);
        self.ime.set_focused_field(None);
        self.stack.push_screen(ScreenId::MediaViewer);
    }

    pub fn set_fullscreen_live(&mut self, fullscreen: bool) {
        self.fullscreen_live = fullscreen;
        self.call.set_fullscreen(fullscreen);
    }

    fn is_call_fullscreen(&self) -> bool {
        self.fullscreen_live || self.call.is_fullscreen()
    }

    pub fn push_command(&mut self, cmd: CoreCommand) {
        self.pending_commands.push(cmd);
    }

    pub fn push_shell_effect(&mut self, effect: ShellEffect) {
        self.pending_shell_effects.push(effect);
    }

    /// Processes a raw touch event from Android `MotionEvent` or headless tests.
    pub fn on_touch(&mut self, input: TouchInput) {
        self.gesture_scratch.clear();
        match input.action {
            TouchAction::Down => {
                self.scroller.abort();
                self.fling_in_picker = false;
                let target = self.hit_test_stub(input.x, input.y);
                self.recognizer
                    .down(input.pointer_id, input.x, input.y, input.time_nanos, target);
            }
            TouchAction::Move => {
                self.recognizer.moved(
                    input.pointer_id,
                    input.x,
                    input.y,
                    input.time_nanos,
                    &mut self.gesture_scratch,
                );
            }
            TouchAction::Up => {
                self.recognizer.up(
                    input.pointer_id,
                    input.x,
                    input.y,
                    input.time_nanos,
                    &mut self.gesture_scratch,
                );
            }
            TouchAction::Cancel => {
                self.recognizer
                    .cancel(input.pointer_id, &mut self.gesture_scratch);
            }
        }
        self.apply_gestures(input.time_nanos);
    }

    /// Updates system bar, cutout, and IME insets (physical pixels).
    pub fn on_insets(&mut self, insets: MobileInsets) {
        let prev_ime = self.insets.ime_px;
        self.insets = MobileInsets {
            top_px: insets.top_px.max(0),
            bottom_px: insets.bottom_px.max(0),
            left_px: insets.left_px.max(0),
            right_px: insets.right_px.max(0),
            ime_px: insets.ime_px.max(0),
        };
        self.ime.on_ime_inset(self.insets.ime_px);
        if self.insets.ime_px > 0 && self.insets.ime_px != prev_ime {
            self.scroll_focused_field_into_view();
        }
    }

    /// Resets in-flight touch gestures, active scroll flings, and partial sheet
    /// / viewer dismiss drags when the app moves to the background.
    pub fn on_app_background(&mut self) {
        self.recognizer.reset();
        self.scroller.abort();
        self.fling_in_picker = false;
        self.stack.reset_sheet_drag();
        self.media_viewer.set_dismiss_drag_px(0.0);
    }

    /// Returns `true` when Android predictive/system `Back` should be
    /// intercepted by [`MobileUi::on_back`] instead of leaving the app.
    #[must_use]
    pub fn back_intercept(&self) -> bool {
        if self.stack.has_interactive_overlay() || self.ime.is_picker_open() {
            return true;
        }
        if self.stack.screens().len() > 1 {
            return true;
        }
        match self.stack.current_screen() {
            ScreenId::Chats => self.chats.is_search_open(),
            ScreenId::Call => self.is_call_fullscreen(),
            ScreenId::MediaViewer => true,
            _ => false,
        }
    }

    /// Returns the last text recorded for `field_id`, if any.
    #[must_use]
    pub fn ime_text(&self, field_id: ImeFieldId) -> &str {
        self.ime_texts
            .get(&field_id)
            .map(String::as_str)
            .unwrap_or("")
    }

    /// Dispatches Android system `Back`.
    pub fn on_back(&mut self) -> BackResult {
        if self.ime.is_picker_open() && !self.stack.has_interactive_overlay() {
            self.close_picker();
            return BackResult::DismissedOverlay;
        }
        if !self.stack.has_interactive_overlay()
            && self.stack.current_screen() == ScreenId::Call
            && self.is_call_fullscreen()
        {
            self.fullscreen_live = false;
            self.call.set_fullscreen(false);
            self.pinch_zoom.reset();
            return BackResult::DismissedOverlay;
        }
        if !self.stack.has_interactive_overlay()
            && self.stack.current_screen() == ScreenId::Chats
            && self.chats.is_search_open()
        {
            self.chats.set_search_open(false);
            self.ime_texts.remove(&ImeFieldId::ChatsSearch);
            if self.ime.focused_field() == Some(ImeFieldId::ChatsSearch) {
                self.ime.set_focused_field(None);
            }
            return BackResult::DismissedOverlay;
        }
        let result = self.dismiss_top_overlay();
        match result {
            BackResult::PoppedScreen(ScreenId::MediaViewer) => {
                self.pinch_zoom.reset();
                self.media_viewer.reset();
                self.ime.set_focused_field(None);
            }
            BackResult::PoppedScreen(ScreenId::Chat(_)) => {
                self.cleanup_chat_exit();
            }
            BackResult::PoppedScreen(ScreenId::Call) => {
                self.fullscreen_live = false;
                self.call.reset();
                self.pinch_zoom.reset();
            }
            BackResult::PoppedScreen(ScreenId::Settings) => {
                self.cleanup_settings_exit();
            }
            _ => {}
        }
        result
    }

    /// Unified EGL/GL context loss handler: resets all GPU texture caches and
    /// the glyph atlas without emitting GL `FreeTexture` commands.
    pub fn on_gpu_lost(
        &mut self,
        text: &mut TextSystem,
        avatars: &mut AvatarTextureCache,
        videos: &mut VideoTexturePool,
    ) {
        self.images.reset_gpu();
        avatars.reset_gpu();
        videos.reset_gpu();
        text.reset_atlas();
    }

    /// Evicts invisible GPU textures under Android memory pressure, queuing
    /// freed texture IDs into `pending_frees` for the next frame.
    pub fn on_trim_memory(
        &mut self,
        critical: bool,
        avatars: &mut AvatarTextureCache,
        snapshot: &AppStateSnapshot,
    ) {
        self.images.trim_unpinned(&self.pinned_images, critical);
        avatars.prune_unused(snapshot);
        if critical {
            avatars.prune_unpinned(&self.pinned_avatars);
        }
    }

    /// Releases all session-bound GPU image and avatar textures on logout,
    /// queuing freed texture IDs into `pending_frees`.
    pub fn on_logout(&mut self, avatars: &mut AvatarTextureCache) {
        avatars.reset_session();
        self.images.clear_all();
    }

    /// Attachment IDs currently pinned on screen (protected during `TrimMemory`).
    #[must_use]
    pub fn pinned_image_ids(&self) -> HashSet<Uuid> {
        self.pinned_images.clone()
    }

    /// User avatar IDs currently pinned on screen (protected during `TrimMemory`).
    #[must_use]
    pub fn pinned_avatar_ids(&self) -> HashSet<Uuid> {
        self.pinned_avatars.clone()
    }

    /// Renders one mobile frame and computes commands, shell effects, IME specs,
    /// orientation, and damage-driven redraw scheduling.
    pub fn frame(&mut self, mut ctx: MobileFrameCtx<'_>) -> MobileOutput {
        let scale = safe_mobile_scale(ctx.scale);
        self.viewport_px = ctx.viewport_px;
        self.scale = scale;
        self.last_frame_time_nanos = ctx.frame_time_nanos;
        self.recognizer.set_scale(scale);
        self.scroller.set_scale(scale);
        self.icons.set_scale(scale);

        ctx.list
            .begin(ctx.viewport_px.0, ctx.viewport_px.1, scale, None);
        self.sync_auth_root(ctx.snapshot.auth_phase, ctx.avatars, ctx.videos, ctx.list);
        self.sync_call_lifecycle(ctx.snapshot, ctx.videos, ctx.list);
        self.sync_chat_lifecycle(ctx.snapshot);
        if ctx
            .snapshot
            .me
            .as_ref()
            .is_none_or(|u| u.kind != rudis_proto::UserKind::Guest)
        {
            self.settings.clear_guest_upgrade();
            self.clear_settings_upgrade_ime();
        }
        if let Some(cmd) = self.picker.tick(ctx.frame_time_nanos) {
            self.pending_commands.push(cmd);
        }
        if let Some(eff) = self.media_viewer.sync_pending_save(ctx.snapshot) {
            self.pending_shell_effects.push(eff);
        }
        if let Some(eff) = self.chat.sync_pending_open(ctx.snapshot) {
            self.pending_shell_effects.push(eff);
        }
        if self.stack.current_screen() == ScreenId::Auth
            && let Some(cmd) = self
                .auth
                .sync_from_snapshot(ctx.snapshot, &mut self.ime_texts)
        {
            self.pending_commands.push(cmd);
        }
        ctx.avatars.prune_unused(ctx.snapshot);
        self.images.flush_pending_frees(ctx.list);
        ctx.avatars.flush_pending_frees(ctx.list);

        let was_flinging = self.scroller.is_active();
        let (scroll_pos_px, fling_active) = self.scroller.advance(ctx.frame_time_nanos);
        if was_flinging {
            self.set_scroll_position_px(scroll_pos_px as f32);
        }
        if !fling_active {
            self.fling_in_picker = false;
        }
        self.stack.expire_toasts(ctx.frame_time_nanos);
        self.gesture_scratch.clear();
        self.recognizer
            .tick(ctx.frame_time_nanos, &mut self.gesture_scratch);
        self.apply_gestures(ctx.frame_time_nanos);
        if self.stack.current_screen() == ScreenId::MediaViewer
            && let Some(cmd) = self.media_viewer.sync_original_request(ctx.snapshot)
        {
            self.pending_commands.push(cmd);
        }

        self.render_active_screen(&mut ctx);
        self.pending_commands
            .extend(ctx.avatars.drain_pending_commands());
        let scroll_redraw = self.auth.take_scroll_redraw_needed()
            | self.settings.take_scroll_redraw_needed()
            | self.chats.take_scroll_redraw_needed();

        let orientation =
            if self.is_call_fullscreen() && self.stack.current_screen() == ScreenId::Call {
                MobileOrientation::LandscapeAllowed
            } else {
                MobileOrientation::Portrait
            };

        let ime_candidates = self.collect_ime_fields(ctx.snapshot, scale);
        let ime_fields = self
            .ime
            .filter_fields_for_top_layer(&self.stack, ime_candidates);

        let next_frame_ms = self.compute_next_frame_ms(
            ctx.snapshot,
            ctx.video_frames,
            fling_active || scroll_redraw,
            ctx.frame_time_nanos,
        );

        MobileOutput {
            commands: std::mem::take(&mut self.pending_commands),
            shell_effects: std::mem::take(&mut self.pending_shell_effects),
            ime_fields,
            next_frame_ms,
            orientation,
        }
    }

    fn sync_auth_root(
        &mut self,
        phase: AuthPhase,
        avatars: &mut AvatarTextureCache,
        videos: &mut VideoTexturePool,
        list: &mut DrawList,
    ) {
        match phase {
            AuthPhase::LoggedOut | AuthPhase::Authenticating => {
                videos.clear_all(list);
                if self.stack.current_screen() != ScreenId::Auth {
                    self.stack.replace_root(ScreenId::Auth);
                    self.ime.set_picker_open(false);
                    self.ime.set_focused_field(None);
                    self.fullscreen_live = false;
                    self.ime_texts
                        .retain(|id, _| *id == ImeFieldId::AuthServerUrl);
                    self.pinned_images.clear();
                    self.pinned_avatars.clear();
                    self.scroller.abort();
                    self.fling_in_picker = false;
                    self.recognizer.reset();
                    self.pinch_zoom.reset();
                    self.on_logout(avatars);
                    self.auth.on_logout();
                    self.chats.on_logout();
                    self.chat.reset();
                    self.call.reset();
                    self.settings.reset();
                    self.picker.reset();
                    self.media_viewer.reset();
                    self.had_active_call = false;
                    self.active_chat_id = None;
                    self.pending_created_chat = None;
                }
            }
            AuthPhase::Authenticated => {
                if self.stack.current_screen() == ScreenId::Auth {
                    videos.clear_all(list);
                    self.stack.replace_root(ScreenId::Chats);
                    self.ime.set_focused_field(None);
                    self.auth.clear_sensitive_fields();
                }
                self.ime_texts.remove(&ImeFieldId::AuthPassword);
            }
        }
    }

    fn sync_call_lifecycle(
        &mut self,
        snapshot: &AppStateSnapshot,
        videos: &mut VideoTexturePool,
        list: &mut DrawList,
    ) {
        let has_active_call = snapshot.active_call.is_some();
        if self.had_active_call && !has_active_call {
            self.fullscreen_live = false;
            self.call.reset();
            self.pinch_zoom.reset();
            while matches!(
                self.top_sheet_kind(),
                Some(BottomSheetKind::CallMore | BottomSheetKind::AudioOutputPicker)
            ) {
                let _ = self.dismiss_top_overlay();
            }
            if self.stack.screens().contains(&ScreenId::Call) {
                let was_on_call = self.stack.current_screen() == ScreenId::Call;
                self.stack
                    .retain_screens(|s| s != ScreenId::Call, ScreenId::Chats);
                if was_on_call {
                    self.ime.set_focused_field(None);
                }
            }
            videos.clear_all(list);
        } else if !has_active_call && !snapshot.camera_preview_active {
            videos.clear_all(list);
        } else {
            let active_slots = crate::active_video_slots(snapshot);
            videos.reclaim_inactive(list, &active_slots);
        }
        self.had_active_call = has_active_call;
    }

    fn sync_chat_lifecycle(&mut self, snapshot: &AppStateSnapshot) {
        if snapshot.chats_loaded {
            let has_missing_chat = self.stack.screens().iter().any(|s| match s {
                ScreenId::Chat(id) => !snapshot.chats.iter().any(|c| c.id == *id),
                _ => false,
            });
            if has_missing_chat {
                let prev_top_chat = self.stack.screens().iter().rev().find_map(|s| match s {
                    ScreenId::Chat(id) => Some(*id),
                    _ => None,
                });
                self.stack.retain_screens(
                    |s| match s {
                        ScreenId::Chat(id) => snapshot.chats.iter().any(|c| c.id == id),
                        _ => true,
                    },
                    ScreenId::Chats,
                );
                let next_top_chat = self.stack.screens().iter().rev().find_map(|s| match s {
                    ScreenId::Chat(id) => Some(*id),
                    _ => None,
                });
                if prev_top_chat != next_top_chat {
                    while self.is_chat_sheet_open() {
                        let _ = self.dismiss_top_overlay();
                    }
                    self.cleanup_chat_exit();
                    self.active_chat_id = next_top_chat;
                    self.last_selected_chat_id = snapshot.selected_chat_id;
                    self.last_known_chat_ids.clear();
                    self.last_known_chat_ids
                        .extend(snapshot.chats.iter().map(|c| c.id));
                    return;
                }
            }
        }
        self.sync_pending_created_chat(snapshot);
        self.last_selected_chat_id = snapshot.selected_chat_id;
        self.last_known_chat_ids.clear();
        self.last_known_chat_ids
            .extend(snapshot.chats.iter().map(|c| c.id));
        self.sync_active_chat();
    }

    pub(super) fn arm_pending_created_chat(&mut self, commands: &[CoreCommand], now_ns: u64) {
        let creating_chat = commands.iter().any(|c| {
            matches!(
                c,
                CoreCommand::CreateDm { .. } | CoreCommand::CreateGroup { .. }
            )
        });
        if creating_chat {
            self.pending_created_chat = Some(PendingCreatedChat {
                prev_selected_chat_id: self.last_selected_chat_id,
                known_chat_ids: self.last_known_chat_ids.clone(),
                armed_at_ns: now_ns,
            });
        }
    }

    fn sync_pending_created_chat(&mut self, snapshot: &AppStateSnapshot) {
        let Some(pending) = self.pending_created_chat.as_ref() else {
            return;
        };
        if self.stack.current_screen() != ScreenId::Chats
            || self
                .last_frame_time_nanos
                .saturating_sub(pending.armed_at_ns)
                > PENDING_CREATED_CHAT_TIMEOUT_NS
        {
            self.pending_created_chat = None;
            return;
        }
        let target_chat_id = snapshot
            .selected_chat_id
            .filter(|id| {
                Some(*id) != pending.prev_selected_chat_id
                    && snapshot.chats.iter().any(|c| c.id == *id)
            })
            .or_else(|| {
                snapshot
                    .chats
                    .iter()
                    .find(|c| !pending.known_chat_ids.contains(&c.id))
                    .map(|c| c.id)
            });
        if let Some(chat_id) = target_chat_id {
            self.pending_created_chat = None;
            self.stack.push_screen(ScreenId::Chat(chat_id));
            self.pending_commands.push(CoreCommand::SelectChat {
                chat_id: Some(chat_id),
            });
        }
    }

    fn sync_active_chat(&mut self) {
        let top_chat_id = self.stack.screens().iter().rev().find_map(|s| match s {
            ScreenId::Chat(id) => Some(*id),
            _ => None,
        });
        if self.active_chat_id != top_chat_id {
            if self.active_chat_id.is_some() {
                self.cleanup_chat_exit();
            }
            self.active_chat_id = top_chat_id;
        }
    }

    fn is_call_sheet_open(&self) -> bool {
        matches!(
            self.top_sheet_kind(),
            Some(BottomSheetKind::CallMore | BottomSheetKind::AudioOutputPicker)
        )
    }

    fn top_sheet_kind(&self) -> Option<BottomSheetKind> {
        self.stack
            .top_interactive_overlay()
            .and_then(|o| match o.kind {
                OverlayKind::BottomSheet { kind, .. } => Some(kind),
                _ => None,
            })
    }

    fn is_new_chat_sheet_open(&self) -> bool {
        self.top_sheet_kind() == Some(BottomSheetKind::NewChatOrGroup)
    }

    fn is_chat_sheet_open(&self) -> bool {
        matches!(
            self.top_sheet_kind(),
            Some(BottomSheetKind::ChatMembersAndSearch | BottomSheetKind::ChatAttachPicker)
        )
    }

    fn close_picker(&mut self) {
        if self.fling_in_picker {
            self.scroller.abort();
            self.fling_in_picker = false;
        }
        self.ime.set_picker_open(false);
        self.picker.reset();
        self.ime_texts.remove(&ImeFieldId::PickerSearch);
        if self.ime.focused_field() == Some(ImeFieldId::PickerSearch) {
            self.ime.set_focused_field(None);
        }
    }

    fn cleanup_chat_exit_state(&mut self) {
        self.close_picker();
        self.chat.reset();
        self.pinned_images.clear();
        self.ime_texts.remove(&ImeFieldId::ChatComposer);
        self.ime_texts.remove(&ImeFieldId::SheetChatSearch);
        self.ime.set_focused_field(None);
        self.active_chat_id = None;
    }

    fn cleanup_chat_exit(&mut self) {
        self.cleanup_chat_exit_state();
        let next_chat_id = self.stack.screens().iter().rev().find_map(|s| match s {
            ScreenId::Chat(id) => Some(*id),
            _ => None,
        });
        self.pending_commands.push(CoreCommand::SelectChat {
            chat_id: next_chat_id,
        });
    }

    fn cleanup_exited_ui_state(&mut self, next_screens: &[ScreenId]) {
        let mut had_new_chat_sheet = false;
        let mut had_chat_sheet = false;
        for overlay in self.stack.overlays() {
            if let OverlayKind::BottomSheet { kind, .. } = &overlay.kind {
                match kind {
                    BottomSheetKind::NewChatOrGroup => had_new_chat_sheet = true,
                    BottomSheetKind::ChatMembersAndSearch => had_chat_sheet = true,
                    _ => {}
                }
            }
        }
        let had_interactive_overlay = self.stack.has_interactive_overlay();
        let had_call = self.stack.screens().contains(&ScreenId::Call);
        let had_settings = self.stack.screens().contains(&ScreenId::Settings);
        let had_media_viewer = self.stack.screens().contains(&ScreenId::MediaViewer);
        let prev_screen = self.stack.current_screen();

        if had_new_chat_sheet {
            self.cleanup_sheet(BottomSheetKind::NewChatOrGroup);
        }
        if had_chat_sheet {
            self.cleanup_sheet(BottomSheetKind::ChatMembersAndSearch);
        }
        if had_interactive_overlay {
            self.ime.set_focused_field(None);
        }
        if self.ime.is_picker_open() {
            self.close_picker();
        }
        self.scroller.abort();
        self.fling_in_picker = false;
        self.recognizer.reset();

        if !next_screens.contains(&ScreenId::Call)
            && (had_call || self.fullscreen_live || self.call.is_fullscreen())
        {
            self.fullscreen_live = false;
            self.call.reset();
            self.pinch_zoom.reset();
        }
        if !next_screens.contains(&ScreenId::Settings) && had_settings {
            self.cleanup_settings_exit();
        }
        if !next_screens.contains(&ScreenId::MediaViewer)
            && (had_media_viewer || self.media_viewer.item().is_some())
        {
            self.pinch_zoom.reset();
            self.media_viewer.reset();
            self.ime.set_focused_field(None);
        }
        if !next_screens.contains(&ScreenId::Chats) && self.chats.is_search_open() {
            self.chats.set_search_open(false);
            self.ime_texts.remove(&ImeFieldId::ChatsSearch);
        }
        if next_screens.last().copied() != Some(prev_screen) {
            self.ime.set_focused_field(None);
        }
    }

    fn clear_settings_upgrade_ime(&mut self) {
        self.ime_texts.remove(&ImeFieldId::SettingsUpgradeUsername);
        self.ime_texts.remove(&ImeFieldId::SettingsUpgradePassword);
        if matches!(
            self.ime.focused_field(),
            Some(ImeFieldId::SettingsUpgradeUsername | ImeFieldId::SettingsUpgradePassword)
        ) {
            self.ime.set_focused_field(None);
        }
    }

    fn cleanup_settings_exit(&mut self) {
        self.settings.reset();
        self.clear_settings_upgrade_ime();
        self.ime.set_focused_field(None);
    }

    fn cleanup_sheet(&mut self, kind: BottomSheetKind) {
        match kind {
            BottomSheetKind::NewChatOrGroup => {
                self.chats.sheet_mut().reset();
                self.ime_texts.remove(&ImeFieldId::SheetNewChatSearch);
                self.ime_texts.remove(&ImeFieldId::SheetNewGroupTitle);
                self.ime.set_focused_field(None);
            }
            BottomSheetKind::ChatMembersAndSearch => {
                self.chat.sheet_mut().reset();
                self.ime_texts.remove(&ImeFieldId::SheetChatSearch);
                self.ime.set_focused_field(None);
            }
            _ => self.ime.set_focused_field(None),
        }
    }

    fn dismiss_top_overlay(&mut self) -> BackResult {
        let sheet_kind = self.top_sheet_kind();
        let result = self.stack.on_back();
        if result == BackResult::DismissedOverlay
            && let Some(kind) = sheet_kind
        {
            self.cleanup_sheet(kind);
        }
        result
    }

    fn hit_test_stub(&self, x: f32, y: f32) -> GestureTarget {
        if self.is_new_chat_sheet_open() {
            return self.chats.hit_test(x, y, self.scale, true);
        }
        if self.is_chat_sheet_open() {
            return self.chat.hit_test(x, y, self.scale, true);
        }
        if self.is_call_sheet_open() {
            return self.call.hit_test(x, y, self.scale, true);
        }
        if self.top_sheet_kind().is_some() {
            return GestureTarget {
                drag: GestureDrag::Sheet(1),
                ..GestureTarget::default()
            };
        }
        match self.stack.current_screen() {
            ScreenId::Auth => {
                let mut target = self.auth.hit_test(x, y, self.scale);
                if target.tap.is_none() {
                    target.tap = Some(NODE_DISMISS_IME);
                }
                target
            }
            ScreenId::Chats => self.chats.hit_test(x, y, self.scale, false),
            ScreenId::Chat(_) => {
                if self.ime.is_picker_open()
                    && let Some(t) = self.picker.hit_test(x, y, self.scale)
                {
                    return t;
                }
                self.chat.hit_test(x, y, self.scale, false)
            }
            ScreenId::Call => self.call.hit_test(x, y, self.scale, false),
            ScreenId::Settings => {
                let mut target = self.settings.hit_test(x, y, self.scale);
                if target.tap.is_none() {
                    target.tap = Some(NODE_DISMISS_IME);
                }
                target
            }
            ScreenId::MediaViewer => {
                self.media_viewer
                    .hit_test(x, y, self.scale, self.pinch_zoom.scale)
            }
        }
    }

    fn apply_scroll_delta(&mut self, dy_px: f32, drag_id: u64) {
        match self.stack.current_screen() {
            ScreenId::Auth => self.auth.scroll_by_px(dy_px),
            ScreenId::Chats if !self.is_new_chat_sheet_open() => self.chats.scroll_by_px(dy_px),
            ScreenId::Chat(_) if !self.is_chat_sheet_open() => {
                if (picker::PICKER_NODE_MIN..=picker::PICKER_NODE_MAX).contains(&drag_id) {
                    self.picker.scroll_by_px(dy_px);
                } else {
                    self.chat.scroll_by_px(dy_px);
                }
            }
            ScreenId::Settings => self.settings.scroll_by_px(dy_px),
            ScreenId::Call if self.is_call_fullscreen() && self.pinch_zoom.scale > 1.01 => {
                self.pinch_zoom.apply_pan(
                    0.0,
                    -dy_px,
                    self.viewport_px.0 as f32,
                    self.viewport_px.1 as f32,
                );
            }
            ScreenId::MediaViewer if self.pinch_zoom.scale > 1.01 => {
                let (bw, bh) = self.pinch_pan_bounds_px();
                self.pinch_zoom.apply_pan(0.0, -dy_px, bw, bh);
            }
            _ => {}
        }
    }

    fn pinch_pan_bounds_px(&self) -> (f32, f32) {
        if self.stack.current_screen() == ScreenId::MediaViewer {
            self.media_viewer
                .fitted_size_px(self.viewport_px, self.insets, self.scale)
        } else {
            (self.viewport_px.0 as f32, self.viewport_px.1 as f32)
        }
    }

    fn set_scroll_position_px(&mut self, pos_px: f32) {
        match self.stack.current_screen() {
            ScreenId::Auth => self.auth.set_scroll_y_px(pos_px),
            ScreenId::Chats if !self.is_new_chat_sheet_open() => {
                self.chats.set_scroll_y_px(pos_px);
            }
            ScreenId::Chat(_) if !self.is_chat_sheet_open() => {
                if self.fling_in_picker {
                    if self.ime.is_picker_open() {
                        self.picker.set_scroll_y_px(pos_px);
                    }
                } else {
                    self.chat.set_scroll_y_px(pos_px);
                }
            }
            ScreenId::Settings => self.settings.set_scroll_y_px(pos_px),
            _ => {}
        }
    }

    fn apply_gestures(&mut self, now_ns: u64) {
        let gestures = std::mem::take(&mut self.gesture_scratch);
        for g in gestures {
            match g {
                Gesture::SheetDrag { offset_px, .. } => {
                    if self.stack.current_screen() == ScreenId::MediaViewer
                        && !self.stack.has_interactive_overlay()
                    {
                        self.media_viewer.set_dismiss_drag_px(offset_px);
                    } else {
                        self.stack.update_sheet_drag(offset_px);
                    }
                }
                Gesture::SheetRelease { close, .. } => {
                    if self.stack.current_screen() == ScreenId::MediaViewer
                        && !self.stack.has_interactive_overlay()
                    {
                        if self.media_viewer.release_swipe_drag(close, self.scale) {
                            let _ = self.stack.pop_screen();
                            self.pinch_zoom.reset();
                            self.media_viewer.reset();
                            self.ime.set_focused_field(None);
                        }
                    } else {
                        let sheet_kind = self.top_sheet_kind();
                        if self.stack.release_sheet_drag(close, now_ns)
                            && let Some(kind) = sheet_kind
                        {
                            self.cleanup_sheet(kind);
                        }
                    }
                }
                Gesture::Pinch { factor, x_px, y_px } => {
                    let screen = self.stack.current_screen();
                    if screen == ScreenId::MediaViewer
                        || (screen == ScreenId::Call && self.is_call_fullscreen())
                    {
                        self.pinch_zoom.apply_pinch(
                            factor,
                            x_px,
                            y_px,
                            self.viewport_px.0 as f32,
                            self.viewport_px.1 as f32,
                        );
                        if screen == ScreenId::MediaViewer {
                            let (bw, bh) = self.pinch_pan_bounds_px();
                            self.pinch_zoom.clamp_pan(bw, bh);
                        }
                    }
                }
                Gesture::Tap(node_id) => {
                    if !(picker::PICKER_NODE_MIN..=picker::PICKER_NODE_MAX).contains(&node_id.0) {
                        self.fling_in_picker = false;
                    }
                    self.handle_tap(node_id, now_ns);
                }
                Gesture::Scroll { node, dy_px } => {
                    if !(picker::PICKER_NODE_MIN..=picker::PICKER_NODE_MAX).contains(&node.0) {
                        self.fling_in_picker = false;
                    }
                    self.apply_scroll_delta(-dy_px, node.0);
                }
                Gesture::Fling { node, v_px_s } => {
                    let in_picker = matches!(self.stack.current_screen(), ScreenId::Chat(_))
                        && !self.is_chat_sheet_open()
                        && self.ime.is_picker_open()
                        && (picker::PICKER_NODE_MIN..=picker::PICKER_NODE_MAX).contains(&node.0);
                    self.fling_in_picker = in_picker;
                    let (pos, max_y) = match self.stack.current_screen() {
                        ScreenId::Auth => (self.auth.scroll_y_px(), self.auth.max_scroll_px()),
                        ScreenId::Chats if !self.is_new_chat_sheet_open() => {
                            (self.chats.scroll_y_px(), self.chats.max_scroll_px())
                        }
                        ScreenId::Chat(_) if !self.is_chat_sheet_open() => {
                            if in_picker {
                                (self.picker.scroll_y_px(), self.picker.max_scroll_px())
                            } else {
                                (self.chat.scroll_y_px(), self.chat.max_scroll_px())
                            }
                        }
                        ScreenId::Settings => {
                            (self.settings.scroll_y_px(), self.settings.max_scroll_px())
                        }
                        _ => (0.0, 0),
                    };
                    if max_y > 0 {
                        self.scroller.fling(
                            now_ns,
                            f64::from(pos),
                            f64::from(-v_px_s),
                            0,
                            i64::from(max_y),
                        );
                    } else {
                        self.fling_in_picker = false;
                    }
                }
                Gesture::LongPress(node_id) => {
                    if !(picker::PICKER_NODE_MIN..=picker::PICKER_NODE_MAX).contains(&node_id.0) {
                        self.fling_in_picker = false;
                    }
                    self.handle_long_press(node_id);
                }
                Gesture::Pan { dx_px, dy_px, .. } => {
                    if !self.stack.has_interactive_overlay() && self.pinch_zoom.scale > 1.01 {
                        let screen = self.stack.current_screen();
                        if screen == ScreenId::MediaViewer
                            || (screen == ScreenId::Call && self.is_call_fullscreen())
                        {
                            let (bw, bh) = self.pinch_pan_bounds_px();
                            self.pinch_zoom.apply_pan(dx_px, dy_px, bw, bh);
                        }
                    }
                }
                Gesture::ScrollX { dx_px, .. } => {
                    if !self.stack.has_interactive_overlay() && self.pinch_zoom.scale > 1.01 {
                        let screen = self.stack.current_screen();
                        if screen == ScreenId::MediaViewer
                            || (screen == ScreenId::Call && self.is_call_fullscreen())
                        {
                            let (bw, bh) = self.pinch_pan_bounds_px();
                            self.pinch_zoom.apply_pan(dx_px, 0.0, bw, bh);
                        }
                    }
                }
                Gesture::ScrollXEnd { .. } => {}
            }
        }
    }

    fn handle_long_press(&mut self, node_id: GestureNodeId) {
        if (chat::CHAT_NODE_MIN..=chat::CHAT_NODE_MAX).contains(&node_id.0)
            && matches!(self.stack.current_screen(), ScreenId::Chat(_))
            && !self.stack.has_interactive_overlay()
        {
            let sheet_open = self.is_chat_sheet_open();
            let out = self.chat.handle_long_press(node_id, sheet_open);
            if let Some(msg_id) = out.open_reaction {
                self.picker.open_reaction(msg_id);
                self.ime.set_picker_open(true);
                self.ime.set_focused_field(None);
                self.ime_texts.remove(&ImeFieldId::PickerSearch);
            }
        }
    }

    fn handle_tap(&mut self, node_id: GestureNodeId, now_ns: u64) {
        if node_id == NODE_DISMISS_IME
            && matches!(
                self.stack.current_screen(),
                ScreenId::Auth | ScreenId::Settings
            )
        {
            self.ime.set_focused_field(None);
            return;
        }
        if (auth::AUTH_NODE_MIN..=auth::AUTH_NODE_MAX).contains(&node_id.0)
            && self.stack.current_screen() == ScreenId::Auth
        {
            let outcome = self.auth.handle_tap(node_id, &self.ime_texts);
            if let Some(cmd) = outcome.command {
                self.pending_commands.push(cmd);
            }
            if let Some(focus) = outcome.focus_field {
                self.ime.set_focused_field(focus);
                if focus.is_some() && self.insets.ime_px > 0 {
                    self.scroll_focused_field_into_view();
                }
            }
            return;
        }
        if (chats::CHATS_NODE_MIN..=chats::CHATS_NODE_MAX).contains(&node_id.0) {
            let sheet_open = self.is_new_chat_sheet_open();
            let outcome = self.chats.handle_tap(node_id, &self.ime_texts, sheet_open);
            self.arm_pending_created_chat(&outcome.commands, now_ns);
            self.pending_commands.extend(outcome.commands);
            self.pending_shell_effects.extend(outcome.shell_effects);
            if let Some(screen) = outcome.push_screen {
                self.pending_created_chat = None;
                self.stack.push_screen(screen);
            }
            if let Some(kind) = outcome.open_sheet {
                self.stack.open_bottom_sheet(kind, now_ns);
            }
            if outcome.dismiss_sheet_scrim && self.stack.try_dismiss_scrim_tap(now_ns) {
                self.cleanup_sheet(BottomSheetKind::NewChatOrGroup);
            }
            if outcome.close_sheet {
                let _ = self.dismiss_top_overlay();
            }
            if outcome.clear_sheet_fields {
                self.ime_texts.remove(&ImeFieldId::SheetNewChatSearch);
                self.ime_texts.remove(&ImeFieldId::SheetNewGroupTitle);
            }
            if let Some(focus) = outcome.focus_field {
                self.ime.set_focused_field(focus);
                if focus.is_some() && self.insets.ime_px > 0 {
                    self.scroll_focused_field_into_view();
                }
            }
            return;
        }
        if (chat::CHAT_NODE_MIN..=chat::CHAT_NODE_MAX).contains(&node_id.0)
            && let ScreenId::Chat(chat_id) = self.stack.current_screen()
        {
            self.handle_chat_tap(node_id, chat_id, now_ns);
            return;
        }
        if (picker::PICKER_NODE_MIN..=picker::PICKER_NODE_MAX).contains(&node_id.0)
            && let ScreenId::Chat(chat_id) = self.stack.current_screen()
            && self.ime.is_picker_open()
        {
            let out = self
                .picker
                .handle_tap(node_id, chat_id, self.chat.reply_to_id());
            self.pending_commands.extend(out.commands);
            if let Some(emoji) = out.append_composer_text {
                self.ime_texts
                    .entry(ImeFieldId::ChatComposer)
                    .or_default()
                    .push_str(&emoji);
            }
            if let Some(q) = out.set_picker_search_text {
                self.ime_texts.insert(ImeFieldId::PickerSearch, q);
            }
            if out.close_picker {
                self.close_picker();
            }
            if let Some(focus) = out.focus_field {
                self.ime.set_focused_field(focus);
            }
            return;
        }
        if (media_viewer::VIEWER_NODE_MIN..=media_viewer::VIEWER_NODE_MAX).contains(&node_id.0)
            && self.stack.current_screen() == ScreenId::MediaViewer
        {
            let out = self.media_viewer.handle_tap(node_id);
            self.pending_commands.extend(out.commands);
            self.pending_shell_effects.extend(out.shell_effects);
            if out.close_viewer {
                let _ = self.stack.pop_screen();
                self.pinch_zoom.reset();
                self.media_viewer.reset();
                self.ime.set_focused_field(None);
            }
            return;
        }
        if (call::CALL_NODE_MIN..=call::CALL_NODE_MAX).contains(&node_id.0)
            && self.stack.current_screen() == ScreenId::Call
        {
            self.handle_call_tap(node_id, now_ns);
            return;
        }
        if (settings::SETTINGS_NODE_MIN..=settings::SETTINGS_NODE_MAX).contains(&node_id.0)
            && self.stack.current_screen() == ScreenId::Settings
        {
            let out = self.settings.handle_tap(node_id, &self.ime_texts);
            self.pending_commands.extend(out.commands);
            self.pending_shell_effects.extend(out.shell_effects);
            if out.clear_upgrade_fields {
                self.clear_settings_upgrade_ime();
            }
            if let Some(focus) = out.focus_field {
                self.ime.set_focused_field(focus);
                if focus.is_some() && self.insets.ime_px > 0 {
                    self.scroll_focused_field_into_view();
                }
            }
            if out.pop_settings {
                let _ = self.stack.pop_screen();
                self.cleanup_settings_exit();
            }
        }
    }

    fn handle_call_tap(&mut self, node_id: GestureNodeId, now_ns: u64) {
        let sheet_open = self.is_call_sheet_open();
        let out = self.call.handle_tap(node_id, sheet_open);
        self.pending_commands.extend(out.commands);
        self.pending_shell_effects.extend(out.shell_effects);
        if out.reset_pinch {
            self.fullscreen_live = self.call.is_fullscreen();
            self.pinch_zoom.reset();
        }
        if let Some(kind) = out.open_sheet {
            self.stack.open_bottom_sheet(kind, now_ns);
        }
        if out.dismiss_sheet_scrim {
            let _ = self.stack.try_dismiss_scrim_tap(now_ns);
        }
        if out.close_sheet {
            let _ = self.dismiss_top_overlay();
        }
        if let Some(screen) = out.push_screen {
            self.stack.push_screen(screen);
        }
        if out.pop_call {
            let _ = self.stack.pop_screen();
            self.fullscreen_live = false;
            self.call.reset();
            self.pinch_zoom.reset();
        }
    }

    fn handle_chat_tap(&mut self, node_id: GestureNodeId, chat_id: Uuid, now_ns: u64) {
        let sheet_open = self.is_chat_sheet_open();
        let out = self
            .chat
            .handle_tap(node_id, chat_id, &self.ime_texts, sheet_open);
        self.pending_commands.extend(out.commands);
        self.pending_shell_effects.extend(out.shell_effects);
        if out.clear_composer {
            self.ime_texts.remove(&ImeFieldId::ChatComposer);
        }
        if out.toggle_picker {
            if self.ime.is_picker_open() {
                self.close_picker();
            } else {
                self.picker.open_composer(PickerTab::Gifs);
                self.ime.set_picker_open(true);
                self.ime.set_focused_field(None);
            }
        }
        if let Some(item) = out.open_media {
            self.open_media_viewer(item);
        }
        if let Some(kind) = out.open_sheet {
            self.close_picker();
            self.stack.open_bottom_sheet(kind, now_ns);
        }
        if out.dismiss_sheet_scrim {
            let sheet_kind = self.top_sheet_kind();
            if self.stack.try_dismiss_scrim_tap(now_ns)
                && let Some(kind) = sheet_kind
            {
                self.cleanup_sheet(kind);
            }
        }
        if out.close_sheet {
            let _ = self.dismiss_top_overlay();
        }
        if out.clear_sheet_fields {
            self.ime_texts.remove(&ImeFieldId::SheetChatSearch);
        }
        if out.pop_chat {
            let _ = self.stack.pop_screen();
            self.cleanup_chat_exit();
        }
        if let Some(focus) = out.focus_field {
            self.ime.set_focused_field(focus);
        }
    }

    fn render_active_screen(&mut self, ctx: &mut MobileFrameCtx<'_>) {
        let scale = self.scale;
        match self.stack.current_screen() {
            ScreenId::Auth => {
                self.auth.render(auth::AuthRenderArgs {
                    list: ctx.list,
                    text: ctx.text,
                    snapshot: ctx.snapshot,
                    ime_texts: &self.ime_texts,
                    focused_field: self.ime.focused_field(),
                    native_ime_overlay: self.native_ime_overlay
                        && !self.stack.has_interactive_overlay(),
                    insets: self.insets,
                    viewport_px: ctx.viewport_px,
                    scale,
                });
                self.pinned_images.clear();
                self.pinned_avatars.clear();
            }
            ScreenId::Chats => {
                self.chats.render(chats::ChatsRenderArgs {
                    list: ctx.list,
                    text: ctx.text,
                    icons: &mut self.icons,
                    avatars: ctx.avatars,
                    snapshot: ctx.snapshot,
                    stack: &self.stack,
                    ime_texts: &self.ime_texts,
                    focused_field: self.ime.focused_field(),
                    native_ime_overlay: self.native_ime_overlay,
                    insets: self.insets,
                    viewport_px: ctx.viewport_px,
                    scale,
                });
                self.pinned_images.clear();
                self.pinned_avatars.clear();
                self.pinned_avatars
                    .extend(self.chats.rendered_avatar_ids().iter().copied());
            }
            ScreenId::Chat(chat_id) => {
                let picker_open =
                    self.ime.is_picker_open() && !self.stack.has_interactive_overlay();
                let picker_rect_px = if picker_open {
                    Some(self.ime.picker_panel_rect_px(
                        ctx.viewport_px.0,
                        ctx.viewport_px.1,
                        self.insets.bottom_px,
                        scale,
                    ))
                } else {
                    None
                };
                let bottom_reserved_px = picker_rect_px
                    .map(|r| (ctx.viewport_px.1 as f32 - r.y).max(0.0).round() as i32)
                    .unwrap_or_else(|| self.insets.ime_px.max(self.insets.bottom_px));
                let chat_cmds = self.chat.render(chat::ChatRenderArgs {
                    list: ctx.list,
                    text: ctx.text,
                    icons: &mut self.icons,
                    avatars: ctx.avatars,
                    images: &mut self.images,
                    snapshot: ctx.snapshot,
                    stack: &self.stack,
                    chat_id,
                    ime_texts: &self.ime_texts,
                    focused_field: self.ime.focused_field(),
                    native_ime_overlay: self.native_ime_overlay,
                    bottom_reserved_px,
                    insets: self.insets,
                    viewport_px: ctx.viewport_px,
                    scale,
                });
                self.pending_commands.extend(chat_cmds);
                let scroll_shift_px = self.chat.take_scroll_origin_shift_px();
                if scroll_shift_px != 0 && !self.fling_in_picker {
                    self.scroller.shift_origin_px(scroll_shift_px);
                }
                self.pinned_images = self.chat.pinned_image_ids().clone();
                self.pinned_avatars = self.chat.pinned_avatar_ids().clone();
                if let Some(pr) = picker_rect_px {
                    let q = self.ime_text(ImeFieldId::PickerSearch).to_owned();
                    let picker_cmds = self.picker.render(picker::PickerRenderArgs {
                        list: ctx.list,
                        text: ctx.text,
                        images: &mut self.images,
                        snapshot: ctx.snapshot,
                        panel_rect_px: pr,
                        search_text: &q,
                        focused_field: self.ime.focused_field(),
                        native_ime_overlay: self.native_ime_overlay,
                        scale,
                    });
                    self.pending_commands.extend(picker_cmds);
                }
            }
            ScreenId::Call => {
                self.call.render(call::CallRenderArgs {
                    list: ctx.list,
                    text: ctx.text,
                    icons: &mut self.icons,
                    avatars: ctx.avatars,
                    videos: ctx.videos,
                    snapshot: ctx.snapshot,
                    video_frames: ctx.video_frames,
                    stack: &self.stack,
                    pinch_zoom: self.pinch_zoom,
                    insets: self.insets,
                    viewport_px: ctx.viewport_px,
                    scale,
                });
                self.pinned_images.clear();
            }
            ScreenId::Settings => {
                self.settings.render(settings::SettingsRenderArgs {
                    list: ctx.list,
                    text: ctx.text,
                    icons: &mut self.icons,
                    avatars: ctx.avatars,
                    snapshot: ctx.snapshot,
                    ime_texts: &self.ime_texts,
                    focused_field: self.ime.focused_field(),
                    native_ime_overlay: self.native_ime_overlay
                        && !self.stack.has_interactive_overlay(),
                    insets: self.insets,
                    viewport_px: ctx.viewport_px,
                    scale,
                });
                self.pinned_images.clear();
            }
            ScreenId::MediaViewer => {
                self.media_viewer
                    .render(media_viewer::MediaViewerRenderArgs {
                        list: ctx.list,
                        text: ctx.text,
                        images: &mut self.images,
                        snapshot: ctx.snapshot,
                        pinch_zoom: self.pinch_zoom,
                        insets: self.insets,
                        viewport_px: ctx.viewport_px,
                        scale,
                    });
                self.pinned_images.clear();
                if let Some(att_id) = self.media_viewer.item().and_then(|i| i.attachment_id) {
                    self.pinned_images.insert(att_id);
                }
            }
        }
    }

    fn compute_next_frame_ms(
        &self,
        snapshot: &AppStateSnapshot,
        video_frames: &[UiVideoFrame],
        fling_active: bool,
        now_ns: u64,
    ) -> Option<u32> {
        let chat_window_busy = matches!(self.stack.current_screen(), ScreenId::Chat(_))
            && self.chat.needs_background_frame();
        if fling_active
            || chat_window_busy
            || (self.stack.current_screen() == ScreenId::Call && !video_frames.is_empty())
        {
            return Some(0);
        }
        let spinner_active = snapshot.restoring_session
            || snapshot.auth_phase == AuthPhase::Authenticating
            || snapshot.gif_loading
            || snapshot.sticker_loading
            || snapshot.avatar_uploading;
        if spinner_active {
            return Some(33);
        }
        let mut soonest_ms: Option<u32> = None;
        if snapshot.active_call.is_some()
            && matches!(
                self.stack.current_screen(),
                ScreenId::Call | ScreenId::Chats
            )
        {
            let rem_ms = 1_000_u32.saturating_sub(((now_ns / 1_000_000) % 1_000) as u32);
            soonest_ms = Some(rem_ms.clamp(1, 1_000));
        }
        for deadline in [
            self.recognizer.deadline(),
            self.stack.next_toast_expiry_ns(),
            self.picker.next_deadline_ns(),
        ]
        .into_iter()
        .flatten()
        {
            let rem_ms = deadline.saturating_sub(now_ns).div_ceil(1_000_000);
            let clamped = rem_ms.clamp(1, u64::from(u32::MAX)) as u32;
            soonest_ms = Some(match soonest_ms {
                Some(prev) => prev.min(clamped),
                None => clamped,
            });
        }
        soonest_ms
    }
}

#[cfg(test)]
#[path = "mod_tests.rs"]
mod tests;

#[cfg(test)]
mod wave7_tests {
    use super::*;

    #[test]
    fn test_back_from_chat_emits_select_chat_none_when_no_chat_remains() {
        let mut ui = MobileUi::new();
        let chat_id = Uuid::new_v4();
        let snap = AppStateSnapshot::default();
        ui.stack.replace_root(ScreenId::Chats);
        ui.stack.push_screen(ScreenId::Chat(chat_id));
        ui.sync_chat_lifecycle(&snap);
        ui.pending_commands.clear();

        assert_eq!(
            ui.on_back(),
            BackResult::PoppedScreen(ScreenId::Chat(chat_id))
        );
        assert!(
            ui.pending_commands
                .iter()
                .any(|cmd| matches!(cmd, CoreCommand::SelectChat { chat_id: None }))
        );
    }

    #[test]
    fn test_back_from_nested_chat_keeps_selection_when_another_chat_in_stack() {
        let mut ui = MobileUi::new();
        let chat_a = Uuid::new_v4();
        let chat_b = Uuid::new_v4();
        let snap = AppStateSnapshot::default();
        ui.stack.replace_root(ScreenId::Chats);
        ui.stack.push_screen(ScreenId::Chat(chat_a));
        ui.stack.push_screen(ScreenId::Call);
        ui.stack.push_screen(ScreenId::Chat(chat_b));
        ui.sync_chat_lifecycle(&snap);
        ui.pending_commands.clear();

        assert_eq!(
            ui.on_back(),
            BackResult::PoppedScreen(ScreenId::Chat(chat_b))
        );
        assert!(
            !ui.pending_commands
                .iter()
                .any(|cmd| matches!(cmd, CoreCommand::SelectChat { chat_id: None }))
        );
    }

    #[test]
    fn test_back_from_nested_chat_restores_underlying_chat_selection() {
        let mut ui = MobileUi::new();
        let chat_a = Uuid::new_v4();
        let chat_b = Uuid::new_v4();
        let snap = AppStateSnapshot::default();
        ui.stack.replace_root(ScreenId::Chats);
        ui.stack.push_screen(ScreenId::Chat(chat_a));
        ui.stack.push_screen(ScreenId::Call);
        ui.stack.push_screen(ScreenId::Chat(chat_b));
        ui.sync_chat_lifecycle(&snap);
        ui.pending_commands.clear();

        assert_eq!(
            ui.on_back(),
            BackResult::PoppedScreen(ScreenId::Chat(chat_b))
        );
        assert!(ui.pending_commands.iter().any(
            |cmd| matches!(cmd, CoreCommand::SelectChat { chat_id: Some(id) } if *id == chat_a)
        ));
    }
}

#[cfg(test)]
mod wave8_tests {
    use std::sync::Arc;

    use chrono::Utc;
    use rudis_core::traits::VideoSlot;
    use rudis_core::ui_contract::{ActiveCallState, CallParticipantView};
    use rudis_proto::{CallKind, CallParticipantState, CallStatus};

    use super::*;

    fn dummy_video_frame(slot: VideoSlot) -> UiVideoFrame {
        UiVideoFrame {
            slot,
            version: 1,
            width: 2,
            height: 2,
            premul_rgba: Arc::from([255_u8; 16]),
            yuv_i420: None,
            rotation_deg: 0,
            mirror: false,
        }
    }

    #[test]
    fn test_kicked_from_group_removes_chat_from_stack_and_cleans_up() {
        let mut ui = MobileUi::new();
        let kicked_id = Uuid::new_v4();
        ui.stack.replace_root(ScreenId::Chats);
        ui.stack.push_screen(ScreenId::Chat(kicked_id));
        ui.stack
            .open_bottom_sheet(BottomSheetKind::ChatMembersAndSearch, 1_000_000);
        ui.ime.set_picker_open(true);
        ui.on_ime_text(ImeFieldId::ChatComposer, "unsent draft".to_owned());

        // Before chats_loaded == true, chat must stay on the stack.
        let unloaded = AppStateSnapshot {
            chats_loaded: false,
            ..AppStateSnapshot::default()
        };
        ui.sync_chat_lifecycle(&unloaded);
        assert_eq!(ui.stack.current_screen(), ScreenId::Chat(kicked_id));
        ui.pending_commands.clear();

        // Once chats_loaded == true and kicked_id is absent, prune and clean up.
        let loaded_without_chat = AppStateSnapshot {
            chats_loaded: true,
            ..AppStateSnapshot::default()
        };
        ui.sync_chat_lifecycle(&loaded_without_chat);

        assert_eq!(ui.stack.current_screen(), ScreenId::Chats);
        assert!(!ui.stack.has_interactive_overlay());
        assert!(!ui.ime.is_picker_open());
        assert_eq!(ui.ime_text(ImeFieldId::ChatComposer), "");
        assert!(
            ui.pending_commands
                .iter()
                .any(|cmd| matches!(cmd, CoreCommand::SelectChat { chat_id: None }))
        );
    }

    #[test]
    fn test_kicked_from_only_chat_on_stack_falls_back_to_chats_root() {
        let mut ui = MobileUi::new();
        let kicked_id = Uuid::new_v4();
        ui.stack.replace_root(ScreenId::Chat(kicked_id));

        let snap = AppStateSnapshot {
            chats_loaded: true,
            ..AppStateSnapshot::default()
        };
        ui.sync_chat_lifecycle(&snap);

        assert_eq!(ui.stack.screens(), &[ScreenId::Chats]);
        assert!(
            ui.pending_commands
                .iter()
                .any(|cmd| matches!(cmd, CoreCommand::SelectChat { chat_id: None }))
        );
    }

    #[test]
    fn test_kicked_from_background_chat_preserves_active_chat_draft_and_sheet() {
        use rudis_core::ui_contract::ChatSummaryView;
        use rudis_proto::ChatKind;

        let chat_a = Uuid::new_v4();
        let chat_b = Uuid::new_v4();
        let snap_only_b = AppStateSnapshot {
            chats_loaded: true,
            chats: vec![ChatSummaryView {
                id: chat_b,
                kind: ChatKind::Group,
                title: "Chat B".to_owned(),
                raw_title: Some("Chat B".to_owned()),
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

        for stack_with_call in [true, false] {
            let mut ui = MobileUi::new();
            ui.stack.replace_root(ScreenId::Chats);
            ui.stack.push_screen(ScreenId::Chat(chat_a));
            if stack_with_call {
                ui.stack.push_screen(ScreenId::Call);
            }
            ui.stack.push_screen(ScreenId::Chat(chat_b));
            ui.sync_active_chat();
            ui.pending_commands.clear();

            ui.stack
                .open_bottom_sheet(BottomSheetKind::ChatMembersAndSearch, 1_000_000);
            ui.ime.set_picker_open(true);
            ui.on_ime_text(ImeFieldId::ChatComposer, "draft in B".to_owned());

            ui.sync_chat_lifecycle(&snap_only_b);

            if stack_with_call {
                assert_eq!(
                    ui.stack.screens(),
                    &[ScreenId::Chats, ScreenId::Call, ScreenId::Chat(chat_b)]
                );
            } else {
                assert_eq!(
                    ui.stack.screens(),
                    &[ScreenId::Chats, ScreenId::Chat(chat_b)]
                );
            }
            assert_eq!(ui.ime_text(ImeFieldId::ChatComposer), "draft in B");
            assert_eq!(
                ui.top_sheet_kind(),
                Some(BottomSheetKind::ChatMembersAndSearch)
            );
            assert!(ui.ime.is_picker_open());
            assert!(
                !ui.pending_commands
                    .iter()
                    .any(|cmd| matches!(cmd, CoreCommand::SelectChat { .. }))
            );
        }
    }

    #[test]
    fn test_kicked_from_background_chat_under_call_preserves_call_sheet() {
        for sheet_kind in [
            BottomSheetKind::CallMore,
            BottomSheetKind::AudioOutputPicker,
        ] {
            let mut ui = MobileUi::new();
            let kicked_id = Uuid::new_v4();
            ui.stack.replace_root(ScreenId::Chats);
            ui.stack.push_screen(ScreenId::Chat(kicked_id));
            ui.stack.push_screen(ScreenId::Call);
            ui.sync_active_chat();
            ui.pending_commands.clear();
            ui.stack.open_bottom_sheet(sheet_kind, 1_000_000);

            let snap = AppStateSnapshot {
                chats_loaded: true,
                ..AppStateSnapshot::default()
            };
            ui.sync_chat_lifecycle(&snap);

            assert_eq!(ui.stack.screens(), &[ScreenId::Chats, ScreenId::Call]);
            assert_eq!(ui.top_sheet_kind(), Some(sheet_kind));
            assert!(
                ui.pending_commands
                    .iter()
                    .any(|cmd| matches!(cmd, CoreCommand::SelectChat { chat_id: None }))
            );
        }
    }

    #[test]
    fn test_video_textures_reclaimed_and_cleared_on_call_end_and_logout() {
        let mut ui = MobileUi::new();
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();

        let peer_active = Uuid::new_v4();
        let peer_stale = Uuid::new_v4();

        // Transition past initial Auth screen before binding active-call textures.
        let authed_idle = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            ..AppStateSnapshot::default()
        };
        let _ = ui.frame(MobileFrameCtx {
            snapshot: &authed_idle,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (1000, 2000),
            scale: 2.0,
            frame_time_nanos: 500_000,
        });

        let _ = videos.bind_frame(&mut list, &dummy_video_frame(VideoSlot::LocalPreview));
        let _ = videos.bind_frame(
            &mut list,
            &dummy_video_frame(VideoSlot::Remote(peer_active)),
        );
        let _ = videos.bind_frame(&mut list, &dummy_video_frame(VideoSlot::Remote(peer_stale)));

        let in_call = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            active_call: Some(ActiveCallState {
                call_id: Uuid::new_v4(),
                chat_id: Uuid::new_v4(),
                kind: CallKind::Group,
                status: CallStatus::Active,
                started_at: Utc::now(),
                connected: true,
                reconnecting: false,
                muted: false,
                deafened: false,
                camera_on: true,
                local_screen_share: None,
                participants: vec![CallParticipantView {
                    user_id: peer_active,
                    display_name: "Active Peer".to_owned(),
                    state: CallParticipantState::Joined,
                    muted: false,
                    deafened: false,
                    camera_on: true,
                    speaking: false,
                    local_volume: 1.0,
                    screen_sharing: false,
                    screen_width: 0,
                    screen_height: 0,
                    screen_fps: 0,
                    screen_audio_active: false,
                    screen_local_volume: 1.0,
                    rtt_ms: None,
                    vad_threshold_db: None,
                    mic_gain: None,
                }],
            }),
            ..AppStateSnapshot::default()
        };

        let _ = ui.frame(MobileFrameCtx {
            snapshot: &in_call,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (1000, 2000),
            scale: 2.0,
            frame_time_nanos: 1_000_000,
        });
        assert!(videos.texture_id(VideoSlot::LocalPreview).is_some());
        assert!(videos.texture_id(VideoSlot::Remote(peer_active)).is_some());
        assert!(
            videos.texture_id(VideoSlot::Remote(peer_stale)).is_none(),
            "inactive remote slot must be reclaimed during active call"
        );

        // Call ends -> all remaining video textures must be cleared.
        let after_call = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            active_call: None,
            ..AppStateSnapshot::default()
        };
        let _ = ui.frame(MobileFrameCtx {
            snapshot: &after_call,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (1000, 2000),
            scale: 2.0,
            frame_time_nanos: 2_000_000,
        });
        assert!(videos.texture_id(VideoSlot::LocalPreview).is_none());
        assert!(videos.texture_id(VideoSlot::Remote(peer_active)).is_none());

        // Logout while textures are bound -> all textures must be cleared.
        let _ = videos.bind_frame(&mut list, &dummy_video_frame(VideoSlot::LocalPreview));
        let logged_out = AppStateSnapshot {
            auth_phase: AuthPhase::LoggedOut,
            ..AppStateSnapshot::default()
        };
        let _ = ui.frame(MobileFrameCtx {
            snapshot: &logged_out,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (1000, 2000),
            scale: 2.0,
            frame_time_nanos: 3_000_000,
        });
        assert!(videos.texture_id(VideoSlot::LocalPreview).is_none());
    }

    #[test]
    fn test_remote_call_end_removes_call_screen_and_clears_ime_focus() {
        let mut ui = MobileUi::new();
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();
        let chat_id = Uuid::new_v4();

        let in_call = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            chats_loaded: true,
            chats: vec![rudis_core::ui_contract::ChatSummaryView {
                id: chat_id,
                kind: rudis_proto::ChatKind::Dm,
                title: "Алиса".to_owned(),
                raw_title: None,
                peer_user_id: None,
                peer_online: false,
                member_count: 2,
                my_role: None,
                last_msg_seq: 0,
                last_read_seq: 0,
                unread_count: 0,
                muted_until: None,
                last_message_preview: None,
                last_message_at: None,
                active_call_id: None,
            }],
            active_call: Some(ActiveCallState {
                call_id: Uuid::new_v4(),
                chat_id,
                kind: CallKind::Dm,
                status: CallStatus::Active,
                started_at: Utc::now(),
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

        let _ = ui.frame(MobileFrameCtx {
            snapshot: &in_call,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (1000, 2000),
            scale: 2.0,
            frame_time_nanos: 1_000_000,
        });
        ui.stack.push_screen(ScreenId::Chat(chat_id));
        ui.stack.push_screen(ScreenId::Call);
        ui.ime.set_focused_field(Some(ImeFieldId::ChatComposer));
        assert_eq!(ui.stack.current_screen(), ScreenId::Call);

        // Remote hangup: active_call transitions Some -> None.
        let mut ended = in_call;
        ended.active_call = None;
        let _ = ui.frame(MobileFrameCtx {
            snapshot: &ended,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (1000, 2000),
            scale: 2.0,
            frame_time_nanos: 2_000_000,
        });

        assert!(
            !ui.stack.screens().contains(&ScreenId::Call),
            "ScreenId::Call must be removed when call ends remotely, stack={:?}",
            ui.stack.screens()
        );
        assert_eq!(ui.stack.current_screen(), ScreenId::Chat(chat_id));
        assert_eq!(ui.ime.focused_field(), None);
    }

    #[test]
    fn test_created_chat_auto_opens_when_selected_in_snapshot() {
        let mut ui = MobileUi::new();
        let existing_id = Uuid::new_v4();
        let new_chat_id = Uuid::new_v4();
        ui.stack.replace_root(ScreenId::Chats);

        let before = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            chats_loaded: true,
            chats: vec![rudis_core::ui_contract::ChatSummaryView {
                id: existing_id,
                kind: rudis_proto::ChatKind::Dm,
                title: "Старый".to_owned(),
                raw_title: None,
                peer_user_id: None,
                peer_online: false,
                member_count: 2,
                my_role: None,
                last_msg_seq: 0,
                last_read_seq: 0,
                unread_count: 0,
                muted_until: None,
                last_message_preview: None,
                last_message_at: None,
                active_call_id: None,
            }],
            selected_chat_id: None,
            ..AppStateSnapshot::default()
        };
        ui.last_frame_time_nanos = 1_000_000;
        ui.sync_chat_lifecycle(&before);

        ui.arm_pending_created_chat(
            &[CoreCommand::CreateGroup {
                title: "Новая группа".to_owned(),
                member_ids: Vec::new(),
            }],
            1_000_000,
        );

        // Same snapshot before server responds: stays on Chats.
        ui.last_frame_time_nanos = 2_000_000;
        ui.sync_chat_lifecycle(&before);
        assert_eq!(ui.stack.current_screen(), ScreenId::Chats);

        // Server responds and CoreRuntime inserts + selects the new chat.
        let mut after = before;
        after.chats.push(rudis_core::ui_contract::ChatSummaryView {
            id: new_chat_id,
            kind: rudis_proto::ChatKind::Group,
            title: "Новая группа".to_owned(),
            raw_title: Some("Новая группа".to_owned()),
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: None,
            last_msg_seq: 0,
            last_read_seq: 0,
            unread_count: 0,
            muted_until: None,
            last_message_preview: None,
            last_message_at: None,
            active_call_id: None,
        });
        after.selected_chat_id = Some(new_chat_id);
        ui.last_frame_time_nanos = 3_000_000;
        ui.sync_chat_lifecycle(&after);

        assert_eq!(ui.stack.current_screen(), ScreenId::Chat(new_chat_id));
        assert!(ui.pending_commands.iter().any(|cmd| matches!(
            cmd,
            CoreCommand::SelectChat { chat_id: Some(id) } if *id == new_chat_id
        )));
        assert!(ui.pending_created_chat.is_none());
    }
}
