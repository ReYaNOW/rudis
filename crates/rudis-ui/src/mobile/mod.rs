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
pub mod chats;
pub mod gesture;
pub mod ime;
pub mod stack;
pub mod window;

use std::collections::{HashMap, HashSet};

use rudis_core::traits::UiVideoFrame;
use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, TextureId, palette};
use rudis_text::TextSystem;
use uuid::Uuid;

use crate::avatar_cache::AvatarTextureCache;
use crate::call_panel::VideoTexturePool;

pub use auth::{MobileAuthLayout, MobileAuthScreen, ServerProbeStatus};
pub use chats::{
    MobileChatsLayout, MobileChatsScreen, NewChatSheetMode, NewChatSheetState,
    RenderedDmAcceptButton, RenderedGroupCallTree,
};
pub use gesture::{
    Gesture, GestureDrag, GestureNodeId, GestureRecognizer, GestureTarget, OverScroller,
    PinchZoomState, Spline, TouchAction, TouchInput, VelocityTracker, safe_mobile_scale,
};
pub use ime::{
    AuthImeLayout, AutofillHint, COMPOSER_MAX_HEIGHT_DP, COMPOSER_MIN_HEIGHT_DP,
    DEFAULT_IME_HEIGHT_DP, ImeController, ImeFieldId, ImeFieldSpec, ImeInputType, ImeLayer,
};
pub use stack::{
    BOTTOM_SHEET_DEADZONE_NS, BackResult, BottomSheetKind, OverlayKind, OverlayLayer, ScreenId,
    ScreenStack,
};
pub use window::{WORK_BUDGET_NS, Window, WindowItem};

/// Maximum GPU texture memory budget for mobile attachment/GIF previews (16 MiB).
pub const MOBILE_IMAGE_GPU_BUDGET_BYTES: usize = 16 * 1024 * 1024;
/// Target thumbnail dimension for chat feed attachment previews (px).
pub const THUMB_PX: u32 = 480;
/// Target max dimension for full-screen `MediaViewer` textures (px).
pub const VIEWER_PX: u32 = 1600;
/// Disjoint `TextureId` base for mobile image cache (`0x8000_0000`).
const MOBILE_IMAGE_TEX_BASE: u32 = 0x8000_0000;

/// Cache key for [`ImageTextureCache`].
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ImageCacheKey {
    Attachment { id: Uuid, max_dim: u32 },
    Gif { id: String, frame_index: u32 },
}

struct ImageCacheEntry {
    tex_id: TextureId,
    width: u32,
    height: u32,
    bytes: usize,
    last_used_tick: u64,
}

/// Bounded LRU GPU texture cache (≤ 16 MiB) for mobile attachments and GIFs.
pub struct ImageTextureCache {
    entries: HashMap<ImageCacheKey, ImageCacheEntry>,
    pending_frees: Vec<TextureId>,
    total_bytes: usize,
    max_bytes: usize,
    tick: u64,
    next_id: u32,
}

impl Default for ImageTextureCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageTextureCache {
    #[must_use]
    pub fn new() -> Self {
        Self::with_budget(MOBILE_IMAGE_GPU_BUDGET_BYTES)
    }

    #[must_use]
    pub fn with_budget(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            pending_frees: Vec::new(),
            total_bytes: 0,
            max_bytes,
            tick: 0,
            next_id: MOBILE_IMAGE_TEX_BASE,
        }
    }

    #[must_use]
    pub fn bytes_used(&self) -> usize {
        self.total_bytes
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn pending_free_count(&self) -> usize {
        self.pending_frees.len()
    }

    /// Emits `DrawCmd::FreeTexture` for any evicted textures.
    pub fn flush_pending_frees(&mut self, list: &mut DrawList) {
        for tid in self.pending_frees.drain(..) {
            list.free_texture(tid);
        }
    }

    /// Drops all tracked GPU handles and `pending_frees` without emitting GL
    /// `FreeTexture` commands (used on EGL context loss).
    pub fn reset_gpu(&mut self) {
        self.entries.clear();
        self.pending_frees.clear();
        self.total_bytes = 0;
    }

    /// Returns cached `TextureId` if present, otherwise uploads premultiplied
    /// RGBA pixels after evicting LRU entries to stay within `max_bytes`.
    pub fn get_or_upload(
        &mut self,
        key: ImageCacheKey,
        width: u32,
        height: u32,
        rgba_premul: &[u8],
        list: &mut DrawList,
    ) -> Option<TextureId> {
        self.tick = self.tick.saturating_add(1);
        let now_tick = self.tick;

        if let Some(entry) = self.entries.get_mut(&key) {
            if entry.width == width && entry.height == height {
                entry.last_used_tick = now_tick;
                return Some(entry.tex_id);
            }
            let old_tid = entry.tex_id;
            self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            self.entries.remove(&key);
            self.pending_frees.push(old_tid);
        }

        if width == 0 || height == 0 {
            return None;
        }
        let bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))?;
        if rgba_premul.len() != bytes || bytes > self.max_bytes {
            return None;
        }

        while self.total_bytes.saturating_add(bytes) > self.max_bytes {
            if !self.evict_lru() {
                break;
            }
        }

        let tex_id = TextureId(self.next_id);
        self.next_id = self.next_id.wrapping_add(1);
        if self.next_id < MOBILE_IMAGE_TEX_BASE {
            self.next_id = MOBILE_IMAGE_TEX_BASE;
        }
        list.upload_texture(tex_id, width, height, rgba_premul);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            ImageCacheEntry {
                tex_id,
                width,
                height,
                bytes,
                last_used_tick: now_tick,
            },
        );
        Some(tex_id)
    }

    fn evict_lru(&mut self) -> bool {
        let Some(victim_key) = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used_tick)
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        if let Some(entry) = self.entries.remove(&victim_key) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.bytes);
            self.pending_frees.push(entry.tex_id);
            true
        } else {
            false
        }
    }

    /// Returns attachment UUIDs currently resident in GPU cache.
    #[must_use]
    pub fn pinned_attachment_ids(&self) -> HashSet<Uuid> {
        self.entries
            .keys()
            .filter_map(|k| match k {
                ImageCacheKey::Attachment { id, .. } => Some(*id),
                ImageCacheKey::Gif { .. } => None,
            })
            .collect()
    }
}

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
    CopyToClipboard(String),
}

/// System bar and IME insets in physical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MobileInsets {
    pub top_px: i32,
    pub bottom_px: i32,
    pub ime_px: i32,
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

/// Root mobile UI state machine and dispatcher.
pub struct MobileUi {
    stack: ScreenStack,
    ime: ImeController,
    recognizer: GestureRecognizer,
    scroller: OverScroller,
    pinch_zoom: PinchZoomState,
    images: ImageTextureCache,
    auth: MobileAuthScreen,
    chats: MobileChatsScreen,
    insets: MobileInsets,
    viewport_px: (u32, u32),
    scale: f32,
    fullscreen_live: bool,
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
            pinch_zoom: PinchZoomState::default(),
            images: ImageTextureCache::new(),
            auth: MobileAuthScreen::new(),
            chats: MobileChatsScreen::new(),
            insets: MobileInsets::default(),
            viewport_px: (0, 0),
            scale: 2.0,
            fullscreen_live: false,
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

    pub fn set_fullscreen_live(&mut self, fullscreen: bool) {
        self.fullscreen_live = fullscreen;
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

    /// Updates system bar and IME insets (physical pixels).
    pub fn on_insets(&mut self, insets: MobileInsets) {
        self.insets = MobileInsets {
            top_px: insets.top_px.max(0),
            bottom_px: insets.bottom_px.max(0),
            ime_px: insets.ime_px.max(0),
        };
        self.ime.on_ime_inset(self.insets.ime_px);
    }

    /// Applies edited text coming back from a native Android `EditText`.
    pub fn on_ime_text(&mut self, field_id: ImeFieldId, text: String) {
        if field_id == ImeFieldId::AuthServerUrl
            && let Some(cmd) = self.auth.on_server_url_edited(&text)
        {
            self.pending_commands.push(cmd);
        }
        self.ime_texts.insert(field_id, text);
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
            self.ime.set_picker_open(false);
            return BackResult::DismissedOverlay;
        }
        if !self.stack.has_interactive_overlay()
            && self.stack.current_screen() == ScreenId::Call
            && self.fullscreen_live
        {
            self.fullscreen_live = false;
            self.pinch_zoom.reset();
            return BackResult::DismissedOverlay;
        }
        let result = self.dismiss_top_overlay();
        match result {
            BackResult::PoppedScreen(ScreenId::MediaViewer) => {
                self.pinch_zoom.reset();
            }
            BackResult::PoppedScreen(ScreenId::Call) => {
                self.fullscreen_live = false;
                self.pinch_zoom.reset();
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

    /// Attachment IDs currently pinned on screen (protected during `TrimMemory`).
    #[must_use]
    pub fn pinned_image_ids(&self) -> HashSet<Uuid> {
        let mut ids = self.images.pinned_attachment_ids();
        ids.extend(self.pinned_images.iter().copied());
        ids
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
        self.recognizer.set_scale(scale);
        self.scroller.set_scale(scale);

        self.sync_auth_root(ctx.snapshot.auth_phase);
        ctx.list
            .begin(ctx.viewport_px.0, ctx.viewport_px.1, scale, None);
        if self.stack.current_screen() == ScreenId::Auth
            && let Some(cmd) = self
                .auth
                .sync_from_snapshot(ctx.snapshot, &mut self.ime_texts)
        {
            self.pending_commands.push(cmd);
        }
        self.images.flush_pending_frees(ctx.list);
        ctx.avatars.flush_pending_frees(ctx.list);

        let was_flinging = self.scroller.is_active();
        let (scroll_pos_px, fling_active) = self.scroller.advance(ctx.frame_time_nanos);
        if was_flinging {
            self.set_scroll_position_px(scroll_pos_px as f32);
        }
        self.stack.expire_toasts(ctx.frame_time_nanos);
        self.gesture_scratch.clear();
        self.recognizer
            .tick(ctx.frame_time_nanos, &mut self.gesture_scratch);
        self.apply_gestures(ctx.frame_time_nanos);

        self.render_active_screen(&mut ctx);
        self.pending_commands
            .extend(ctx.avatars.drain_pending_commands());

        let orientation = if self.fullscreen_live && self.stack.current_screen() == ScreenId::Call {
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
            fling_active,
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

    fn sync_auth_root(&mut self, phase: AuthPhase) {
        match phase {
            AuthPhase::LoggedOut | AuthPhase::Authenticating => {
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
                    self.recognizer.reset();
                    self.pinch_zoom.reset();
                    self.auth.on_logout();
                    self.chats.on_logout();
                }
            }
            AuthPhase::Authenticated => {
                if self.stack.current_screen() == ScreenId::Auth {
                    self.stack.replace_root(ScreenId::Chats);
                    self.ime.set_focused_field(None);
                    self.auth.clear_sensitive_fields();
                }
                self.ime_texts.remove(&ImeFieldId::AuthPassword);
            }
        }
    }

    fn is_new_chat_sheet_open(&self) -> bool {
        self.stack.top_interactive_overlay().is_some_and(|o| {
            matches!(
                o.kind,
                OverlayKind::BottomSheet {
                    kind: BottomSheetKind::NewChatOrGroup,
                    ..
                }
            )
        })
    }

    fn reset_new_chat_sheet(&mut self) {
        self.chats.sheet_mut().reset();
        self.ime_texts.remove(&ImeFieldId::SheetNewChatSearch);
        self.ime_texts.remove(&ImeFieldId::SheetNewGroupTitle);
        self.ime.set_focused_field(None);
    }

    fn dismiss_top_overlay(&mut self) -> BackResult {
        let was_new_chat_sheet = self.is_new_chat_sheet_open();
        let result = self.stack.on_back();
        if result == BackResult::DismissedOverlay && was_new_chat_sheet {
            self.reset_new_chat_sheet();
        }
        result
    }

    fn hit_test_stub(&self, x: f32, y: f32) -> GestureTarget {
        if self.is_new_chat_sheet_open() {
            return self.chats.hit_test(x, y, self.scale, true);
        }
        if let Some(overlay) = self.stack.top_interactive_overlay()
            && matches!(overlay.kind, OverlayKind::BottomSheet { .. })
        {
            return GestureTarget {
                drag: GestureDrag::Sheet(1),
                ..GestureTarget::default()
            };
        }
        match self.stack.current_screen() {
            ScreenId::Auth => self.auth.hit_test(x, y, self.scale),
            ScreenId::Chats => self.chats.hit_test(x, y, self.scale, false),
            _ => GestureTarget::default(),
        }
    }

    fn apply_scroll_delta(&mut self, dy_px: f32) {
        match self.stack.current_screen() {
            ScreenId::Auth => self.auth.scroll_by_px(dy_px),
            ScreenId::Chats if !self.is_new_chat_sheet_open() => self.chats.scroll_by_px(dy_px),
            _ => {}
        }
    }

    fn set_scroll_position_px(&mut self, pos_px: f32) {
        match self.stack.current_screen() {
            ScreenId::Auth => self.auth.set_scroll_y_px(pos_px),
            ScreenId::Chats if !self.is_new_chat_sheet_open() => {
                self.chats.set_scroll_y_px(pos_px);
            }
            _ => {}
        }
    }

    fn apply_gestures(&mut self, now_ns: u64) {
        let gestures = std::mem::take(&mut self.gesture_scratch);
        for g in gestures {
            match g {
                Gesture::SheetDrag { offset_px, .. } => {
                    self.stack.update_sheet_drag(offset_px);
                }
                Gesture::SheetRelease { close, .. } => {
                    let was_new_chat_sheet = self.is_new_chat_sheet_open();
                    if self.stack.release_sheet_drag(close, now_ns) && was_new_chat_sheet {
                        self.reset_new_chat_sheet();
                    }
                }
                Gesture::Pinch { factor, x_px, y_px } => {
                    let screen = self.stack.current_screen();
                    if screen == ScreenId::MediaViewer
                        || (screen == ScreenId::Call && self.fullscreen_live)
                    {
                        self.pinch_zoom.apply_pinch(
                            factor,
                            x_px,
                            y_px,
                            self.viewport_px.0 as f32,
                            self.viewport_px.1 as f32,
                        );
                    }
                }
                Gesture::Tap(node_id) => self.handle_tap(node_id, now_ns),
                Gesture::Scroll { dy_px, .. } => self.apply_scroll_delta(-dy_px),
                Gesture::Fling { v_px_s, .. } => {
                    let (pos, max_y) = match self.stack.current_screen() {
                        ScreenId::Auth => (self.auth.scroll_y_px(), self.auth.max_scroll_px()),
                        ScreenId::Chats if !self.is_new_chat_sheet_open() => {
                            (self.chats.scroll_y_px(), self.chats.max_scroll_px())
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
                    }
                }
                Gesture::LongPress(_) | Gesture::ScrollX { .. } | Gesture::ScrollXEnd { .. } => {}
            }
        }
    }

    fn handle_tap(&mut self, node_id: GestureNodeId, now_ns: u64) {
        if (auth::AUTH_NODE_MIN..=auth::AUTH_NODE_MAX).contains(&node_id.0)
            && self.stack.current_screen() == ScreenId::Auth
        {
            let outcome = self.auth.handle_tap(node_id, &self.ime_texts);
            if let Some(cmd) = outcome.command {
                self.pending_commands.push(cmd);
            }
            if let Some(focus) = outcome.focus_field {
                self.ime.set_focused_field(focus);
            }
            return;
        }
        if (chats::CHATS_NODE_MIN..=chats::CHATS_NODE_MAX).contains(&node_id.0) {
            let sheet_open = self.is_new_chat_sheet_open();
            let outcome = self.chats.handle_tap(node_id, &self.ime_texts, sheet_open);
            self.pending_commands.extend(outcome.commands);
            self.pending_shell_effects.extend(outcome.shell_effects);
            if let Some(screen) = outcome.push_screen {
                self.stack.push_screen(screen);
            }
            if let Some(kind) = outcome.open_sheet {
                self.stack.open_bottom_sheet(kind, now_ns);
            }
            if outcome.dismiss_sheet_scrim {
                let was_new_chat_sheet = self.is_new_chat_sheet_open();
                if self.stack.try_dismiss_scrim_tap(now_ns) && was_new_chat_sheet {
                    self.reset_new_chat_sheet();
                }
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
            }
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
                    insets: self.insets,
                    viewport_px: ctx.viewport_px,
                    scale,
                });
            }
            ScreenId::Chats => {
                self.chats.render(chats::ChatsRenderArgs {
                    list: ctx.list,
                    text: ctx.text,
                    avatars: ctx.avatars,
                    snapshot: ctx.snapshot,
                    stack: &self.stack,
                    ime_texts: &self.ime_texts,
                    focused_field: self.ime.focused_field(),
                    insets: self.insets,
                    viewport_px: ctx.viewport_px,
                    scale,
                });
                self.pinned_avatars
                    .extend(self.chats.rendered_avatar_ids().iter().copied());
            }
            screen => {
                let vw_dp = ctx.viewport_px.0 as f32 / scale;
                let vh_dp = ctx.viewport_px.1 as f32 / scale;
                let full = Rect::new(0.0, 0.0, vw_dp, vh_dp);
                let bg = match screen {
                    ScreenId::Call | ScreenId::MediaViewer => palette::CODE_BG,
                    ScreenId::Auth | ScreenId::Chats | ScreenId::Chat(_) | ScreenId::Settings => {
                        palette::BG
                    }
                };
                ctx.list.rounded_rect(full, [0.0; 4], bg);
                if self.stack.has_interactive_overlay() {
                    ctx.list
                        .rounded_rect(full, [0.0; 4], Color::hex(0x000000).with_alpha(0.55));
                }
            }
        }
    }

    fn collect_ime_fields(&self, snapshot: &AppStateSnapshot, scale: f32) -> Vec<ImeFieldSpec> {
        match self.stack.current_screen() {
            ScreenId::Auth => self.auth.collect_ime_fields(
                snapshot,
                &self.ime_texts,
                self.ime.focused_field(),
                scale,
            ),
            ScreenId::Chats => {
                self.chats
                    .collect_ime_fields(&self.ime_texts, self.ime.focused_field(), scale)
            }
            _ => Vec::new(),
        }
    }

    fn compute_next_frame_ms(
        &self,
        snapshot: &AppStateSnapshot,
        video_frames: &[UiVideoFrame],
        fling_active: bool,
        now_ns: u64,
    ) -> Option<u32> {
        if fling_active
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
        if let Some(deadline) = self.recognizer.deadline() {
            let rem_ms = deadline.saturating_sub(now_ns).div_ceil(1_000_000);
            soonest_ms = Some(rem_ms.clamp(1, u64::from(u32::MAX)) as u32);
        }
        if let Some(expiry) = self.stack.next_toast_expiry_ns() {
            let rem_ms = expiry.saturating_sub(now_ns).div_ceil(1_000_000);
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
mod tests {
    use std::sync::Arc;

    use rudis_core::traits::VideoSlot;
    use rudis_draw::DrawCmd;

    use super::*;

    #[test]
    fn test_mobile_ui_idle_returns_zero_fps_redraw_none() {
        let mut ui = MobileUi::new();
        let snapshot = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            ..AppStateSnapshot::default()
        };
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();

        let out = ui.frame(MobileFrameCtx {
            snapshot: &snapshot,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (824, 1830),
            scale: 2.0,
            frame_time_nanos: 10_000_000,
        });

        assert_eq!(out.next_frame_ms, None, "idle mobile UI must request 0 FPS");
        assert_eq!(out.orientation, MobileOrientation::Portrait);
        assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
    }

    #[test]
    fn test_image_texture_cache_enforces_16mb_budget_and_gpu_reset() {
        let mut cache = ImageTextureCache::new();
        let mut list = DrawList::new();

        // Each 1024x1024 RGBA texture is 4 MiB; 5 uploads => 20 MiB > 16 MiB budget.
        let pixels = vec![0xFF_u8; 1024 * 1024 * 4];
        let mut ids = Vec::new();
        for _ in 0..5 {
            let id = Uuid::new_v4();
            ids.push(id);
            let tid = cache.get_or_upload(
                ImageCacheKey::Attachment {
                    id,
                    max_dim: VIEWER_PX,
                },
                1024,
                1024,
                &pixels,
                &mut list,
            );
            assert!(tid.is_some());
        }

        assert!(cache.bytes_used() <= MOBILE_IMAGE_GPU_BUDGET_BYTES);
        assert_eq!(cache.len(), 4);
        assert_eq!(cache.pending_free_count(), 1);

        // Flush emits FreeTexture and clears pending_frees.
        cache.flush_pending_frees(&mut list);
        assert_eq!(cache.pending_free_count(), 0);
        assert!(
            list.cmds()
                .iter()
                .any(|c| matches!(c, DrawCmd::FreeTexture(_)))
        );

        // Evict one more, then reset_gpu drops pending_frees without emitting FreeTexture.
        let extra = Uuid::new_v4();
        let _ = cache.get_or_upload(
            ImageCacheKey::Attachment {
                id: extra,
                max_dim: VIEWER_PX,
            },
            1024,
            1024,
            &pixels,
            &mut list,
        );
        assert_eq!(cache.pending_free_count(), 1);

        cache.reset_gpu();
        assert!(cache.is_empty());
        assert_eq!(cache.bytes_used(), 0);
        assert_eq!(cache.pending_free_count(), 0);
    }

    #[test]
    fn test_mobile_ui_on_gpu_lost_resets_all_gpu_caches() {
        let mut ui = MobileUi::new();
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();

        // Populate ImageTextureCache.
        let att_id = Uuid::new_v4();
        let rgba = vec![255_u8; 4 * 4 * 4];
        let _ = ui.images_mut().get_or_upload(
            ImageCacheKey::Attachment {
                id: att_id,
                max_dim: THUMB_PX,
            },
            4,
            4,
            &rgba,
            &mut list,
        );
        assert_eq!(ui.images().len(), 1);

        // Populate VideoTexturePool with a frame at version 1.
        let frame = UiVideoFrame {
            slot: VideoSlot::LocalPreview,
            version: 1,
            width: 2,
            height: 2,
            premul_rgba: Arc::from([255_u8; 16]),
            yuv_i420: None,
            rotation_deg: 0,
            mirror: true,
        };
        let _ = videos.bind_frame(&mut list, &frame);

        // Simulate EGL context loss: must reset all caches without panic and
        // force video re-upload even on the same frame.version == 1.
        ui.on_gpu_lost(&mut text, &mut avatars, &mut videos);
        assert!(ui.images().is_empty());
        assert_eq!(ui.images().pending_free_count(), 0);

        let mut list2 = DrawList::new();
        let _ = videos.bind_frame(&mut list2, &frame);
        assert!(
            list2
                .cmds()
                .iter()
                .any(|c| matches!(c, DrawCmd::UploadTexture(_))),
            "after on_gpu_lost, VideoTexturePool must re-upload even with unchanged version"
        );
    }

    fn send_pinch_2x(ui: &mut MobileUi, t0: u64) {
        ui.on_touch(TouchInput {
            action: TouchAction::Down,
            pointer_id: 0,
            x: 100.0,
            y: 200.0,
            time_nanos: t0,
        });
        ui.on_touch(TouchInput {
            action: TouchAction::Down,
            pointer_id: 1,
            x: 200.0,
            y: 200.0,
            time_nanos: t0 + 1_000_000,
        });
        ui.on_touch(TouchInput {
            action: TouchAction::Move,
            pointer_id: 1,
            x: 300.0,
            y: 200.0,
            time_nanos: t0 + 2_000_000,
        });
        ui.on_touch(TouchInput {
            action: TouchAction::Up,
            pointer_id: 1,
            x: 300.0,
            y: 200.0,
            time_nanos: t0 + 3_000_000,
        });
        ui.on_touch(TouchInput {
            action: TouchAction::Up,
            pointer_id: 0,
            x: 100.0,
            y: 200.0,
            time_nanos: t0 + 4_000_000,
        });
    }

    #[test]
    fn test_pinch_uses_viewport_and_only_applies_on_viewer_or_fullscreen_call() {
        let mut ui = MobileUi::new();
        let snapshot = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            ..AppStateSnapshot::default()
        };
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();

        let _ = ui.frame(MobileFrameCtx {
            snapshot: &snapshot,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (1000, 2000),
            scale: 2.0,
            frame_time_nanos: 1_000_000,
        });
        assert_eq!(ui.stack().current_screen(), ScreenId::Chats);

        // Pinch on Chats must be ignored.
        send_pinch_2x(&mut ui, 10_000_000);
        assert_eq!(ui.pinch_zoom().scale, 1.0);
        assert_eq!(ui.pinch_zoom().pan_x_px, 0.0);

        // Pinch on Call without fullscreen_live must be ignored.
        ui.stack_mut().push_screen(ScreenId::Call);
        send_pinch_2x(&mut ui, 20_000_000);
        assert_eq!(ui.pinch_zoom().scale, 1.0);

        // Pinch on fullscreen Call must zoom with non-zero focal pan.
        ui.set_fullscreen_live(true);
        send_pinch_2x(&mut ui, 30_000_000);
        assert!((ui.pinch_zoom().scale - 2.0).abs() < 1e-3);
        assert!(
            ui.pinch_zoom().pan_x_px.abs() > 0.0 && ui.pinch_zoom().pan_y_px.abs() > 0.0,
            "pinch must compute focal pan using real viewport dimensions"
        );

        // Pinch on MediaViewer must also zoom with non-zero focal pan.
        let _ = ui.on_back(); // exits fullscreen_live and resets pinch_zoom
        ui.stack_mut().push_screen(ScreenId::MediaViewer);
        send_pinch_2x(&mut ui, 40_000_000);
        assert!((ui.pinch_zoom().scale - 2.0).abs() < 1e-3);
        assert!(
            ui.pinch_zoom().pan_x_px.abs() > 0.0 && ui.pinch_zoom().pan_y_px.abs() > 0.0,
            "MediaViewer pinch must compute focal pan using real viewport dimensions"
        );
    }

    #[test]
    fn test_o2_orientation_and_back_reset_for_fullscreen_live() {
        let mut ui = MobileUi::new();
        let snapshot = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            ..AppStateSnapshot::default()
        };
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();

        let mut run_frame = |ui: &mut MobileUi, t: u64| {
            ui.frame(MobileFrameCtx {
                snapshot: &snapshot,
                video_frames: &[],
                list: &mut list,
                text: &mut text,
                avatars: &mut avatars,
                videos: &mut videos,
                viewport_px: (1000, 2000),
                scale: 2.0,
                frame_time_nanos: t,
            })
        };

        let out = run_frame(&mut ui, 1_000_000);
        assert_eq!(out.orientation, MobileOrientation::Portrait);

        // Fullscreen LIVE on Call allows landscape.
        ui.stack_mut().push_screen(ScreenId::Call);
        ui.set_fullscreen_live(true);
        let out = run_frame(&mut ui, 2_000_000);
        assert_eq!(out.orientation, MobileOrientation::LandscapeAllowed);

        // Zoom in while fullscreen LIVE, then press Back: exits fullscreen and resets pinch.
        send_pinch_2x(&mut ui, 10_000_000);
        assert!(ui.pinch_zoom().scale > 1.0);
        assert_eq!(ui.on_back(), BackResult::DismissedOverlay);
        assert_eq!(ui.stack().current_screen(), ScreenId::Call);
        assert_eq!(ui.pinch_zoom().scale, 1.0);
        let out = run_frame(&mut ui, 20_000_000);
        assert_eq!(out.orientation, MobileOrientation::Portrait);

        // Second Back pops Call.
        assert_eq!(ui.on_back(), BackResult::PoppedScreen(ScreenId::Call));
        assert_eq!(ui.stack().current_screen(), ScreenId::Chats);

        // Even if fullscreen_live is true on a non-Call screen, orientation stays Portrait.
        ui.set_fullscreen_live(true);
        let out = run_frame(&mut ui, 30_000_000);
        assert_eq!(out.orientation, MobileOrientation::Portrait);
    }

    #[test]
    fn test_image_texture_cache_default_has_budget_and_disjoint_id() {
        let mut cache = ImageTextureCache::default();
        let mut list = DrawList::new();
        let rgba = vec![0xFF_u8; 4 * 4 * 4];
        let tid = cache.get_or_upload(
            ImageCacheKey::Attachment {
                id: Uuid::new_v4(),
                max_dim: THUMB_PX,
            },
            4,
            4,
            &rgba,
            &mut list,
        );
        assert_eq!(tid, Some(TextureId(MOBILE_IMAGE_TEX_BASE)));
    }

    #[test]
    fn test_idle_zero_fps_when_video_call_minimized() {
        let mut ui = MobileUi::new();
        let snapshot = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            ..AppStateSnapshot::default()
        };
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();
        let video_frame = UiVideoFrame {
            slot: VideoSlot::LocalPreview,
            version: 1,
            width: 2,
            height: 2,
            premul_rgba: Arc::from([255_u8; 16]),
            yuv_i420: None,
            rotation_deg: 0,
            mirror: true,
        };

        // Transition to Chats and render with active video frames while call is minimized.
        let out = ui.frame(MobileFrameCtx {
            snapshot: &snapshot,
            video_frames: std::slice::from_ref(&video_frame),
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (824, 1830),
            scale: 2.0,
            frame_time_nanos: 10_000_000,
        });
        assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
        assert_eq!(
            out.next_frame_ms, None,
            "minimized video call on non-Call screen must stay at 0 FPS"
        );

        // On Call screen with video frames, immediate redraw is requested.
        ui.stack_mut().push_screen(ScreenId::Call);
        let out = ui.frame(MobileFrameCtx {
            snapshot: &snapshot,
            video_frames: std::slice::from_ref(&video_frame),
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (824, 1830),
            scale: 2.0,
            frame_time_nanos: 20_000_000,
        });
        assert_eq!(out.next_frame_ms, Some(0));

        // On Call screen without video frames in idle, stay at 0 FPS.
        let out = ui.frame(MobileFrameCtx {
            snapshot: &snapshot,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (824, 1830),
            scale: 2.0,
            frame_time_nanos: 30_000_000,
        });
        assert_eq!(out.next_frame_ms, None);
    }

    #[test]
    fn test_sync_auth_root_clears_ram_on_logout_and_password_on_login() {
        let mut ui = MobileUi::new();
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();

        // Populate auth fields before login.
        ui.on_ime_text(
            ImeFieldId::AuthServerUrl,
            "https://chat.example".to_string(),
        );
        ui.on_ime_text(ImeFieldId::AuthUsername, "alice".to_string());
        ui.on_ime_text(ImeFieldId::AuthPassword, "s3cr3t".to_string());
        ui.ime_mut()
            .set_focused_field(Some(ImeFieldId::AuthPassword));

        let authed = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            ..AppStateSnapshot::default()
        };
        let _ = ui.frame(MobileFrameCtx {
            snapshot: &authed,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (1000, 2000),
            scale: 2.0,
            frame_time_nanos: 1_000_000,
        });
        assert_eq!(ui.stack().current_screen(), ScreenId::Chats);
        assert_eq!(
            ui.ime_text(ImeFieldId::AuthPassword),
            "",
            "AuthPassword must be cleared from RAM upon Authenticated"
        );
        assert_eq!(
            ui.ime_text(ImeFieldId::AuthServerUrl),
            "https://chat.example"
        );

        // Populate session RAM state while authenticated.
        ui.on_ime_text(ImeFieldId::ChatComposer, "secret draft".to_string());
        ui.on_ime_text(ImeFieldId::ChatsSearch, "private query".to_string());
        ui.ime_mut()
            .set_focused_field(Some(ImeFieldId::ChatComposer));
        ui.ime_mut().set_picker_open(true);
        ui.pinned_images.insert(Uuid::new_v4());
        ui.pinned_avatars.insert(Uuid::new_v4());
        ui.stack_mut().push_screen(ScreenId::Call);
        ui.set_fullscreen_live(true);
        send_pinch_2x(&mut ui, 10_000_000);
        assert!(ui.pinch_zoom().scale > 1.0);
        ui.recognizer.down(
            0,
            100.0,
            200.0,
            20_000_000,
            GestureTarget {
                long: Some(GestureNodeId(1)),
                ..GestureTarget::default()
            },
        );
        assert!(ui.recognizer.deadline().is_some());
        ui.scroller.fling(20_000_000, 0.0, 4000.0, 0, 10_000);
        assert!(ui.scroller().is_active());

        // Transition to LoggedOut (Logout / SessionRevoked) must clear RAM state.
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
            frame_time_nanos: 25_000_000,
        });
        assert_eq!(ui.stack().current_screen(), ScreenId::Auth);
        assert_eq!(ui.ime_text(ImeFieldId::ChatComposer), "");
        assert_eq!(ui.ime_text(ImeFieldId::ChatsSearch), "");
        assert_eq!(ui.ime_text(ImeFieldId::AuthUsername), "");
        assert_eq!(
            ui.ime_text(ImeFieldId::AuthServerUrl),
            "https://chat.example"
        );
        assert_eq!(ui.ime().focused_field(), None);
        assert!(!ui.ime().is_picker_open());
        assert!(ui.pinned_images.is_empty());
        assert!(ui.pinned_avatars.is_empty());
        assert!(!ui.fullscreen_live);
        assert_eq!(ui.pinch_zoom().scale, 1.0);
        assert!(!ui.scroller().is_active());
        assert_eq!(ui.recognizer.deadline(), None);
    }
}
