//! Platform-independent UI state, layout, widgets, and rendering for Rudis.
//!
//! `rudis-ui` consumes [`AppStateSnapshot`] from `rudis-core`, translates
//! [`UiInputEvent`] into [`UiAction`], and records drawing commands into
//! [`rudis_draw::DrawList`] using [`rudis_text`]. It has zero dependencies on
//! windowing, OpenGL, LiveKit, disk I/O, or networking.

pub mod auth_screen;
pub mod avatar_cache;
pub mod call_context_menu;
pub mod call_panel;
pub mod call_panel_screen;
pub mod chat_feed;
pub mod chat_mentions;
pub mod chat_overlays;
pub(crate) mod chat_selection;
pub mod chat_social;
pub mod emoji_catalog;
pub mod gif_emoji_picker;
pub mod members_search;
pub mod mobile;
pub mod screen_share_picker;
mod screen_share_picker_render;
pub mod scroll;
mod settings_audio_tab;
pub mod settings_hotkeys_tab;
mod settings_metrics_tab;
pub mod settings_modal;
mod settings_network_tab;
mod settings_tabs;
pub mod sidebar;
pub mod sidebar_voice;
pub mod update_modal;
mod welcome_card;
pub mod widgets;

use std::collections::{HashMap, HashSet};

use rudis_core::traits::{HotkeyKey, VoiceMode};
use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase, CoreCommand, WsConnectionState};
use rudis_draw::{DrawList, Rect, palette};
use rudis_proto::CallParticipantState;
use rudis_text::{IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use call_panel_screen::{CALL_SPLITTER_HEIGHT_DP, render_call_splitter};

pub use auth_screen::{AuthScreenLayout, AuthScreenState, AuthTab};
pub use avatar_cache::{
    AvatarTextureCache, RenderCtx, UserAvatarSpec, draw_user_avatar, resolve_dm_peer_avatar,
    resolve_user_avatar_hash,
};
pub use call_context_menu::{
    CallContextMenuLayout, CallContextMenuState, ContextMenuSliderKind,
    format_route_breakdown_line, format_route_ping_line, format_self_rtt_line,
    is_admin_remote_mic_visible, local_rtt_ms, route_ping_color, route_ping_ms,
};
pub use call_panel::{
    CallPanelLayout, CallPanelOutcome, CallPanelState, CallRenderCtx, CallTile, CallViewMode,
    GroupCallBannerLayout, IncomingCallLayout, VideoTexturePool, VolumePopoverState, VolumeTarget,
    active_group_banner_summary, effective_mic_gain, is_visible_call_participant,
};
use call_panel::{call_panel_incoming_cursor, call_panel_overlay_cursor, call_panel_top_cursor};
pub use chat_feed::{
    ChatFeedLayout, ChatFeedOutcome, ChatFeedState, EmojiPickerTarget, GifAttachmentStarHit,
    HoverActionHit, HoverActionKind, InlineToken, MESSAGE_GROUP_WINDOW_SECS, MessageBlock,
    ReplyHeaderHit, VENDORED_EMOJIS, can_delete_message, can_edit_message, is_message_grouped,
    is_safe_http_url, parse_message_blocks,
};
pub use chat_selection::{ChatTextSelection, RenderedTextBlock, TextAnchor};
pub use gif_emoji_picker::{
    EMOJI_CATALOG, EmojiCategory, EmojiMeta, GifCardHit, GifEmojiPickerLayout, GifEmojiPickerState,
    GifSubTab, PickerTab, RECENT_EMOJIS_MAX, update_recent_emojis,
};
pub use members_search::{
    ActiveModal, MEMBERS_PANEL_WIDTH_DP, MemberRowAction, MembersPanelLayout, MembersSearchState,
    ModalLayout, can_kick_member, can_leave_group, can_manage_group,
};
pub use rudis_core::traits::{FrameSink, UiVideoFrame, VideoSlot};
pub use screen_share_picker::{
    AudioMenuItemLayout, AudioMenuOption, ScreenSharePickerLayout, ScreenSharePickerModal,
    ScreenSharePickerMode, ScreenSourceTab,
};
pub use scroll::{ScrollState, ScrollbarGeometry, ScrollbarThumb};
pub use settings_hotkeys_tab::{
    HotkeyActionRowLayout, HotkeysTabLayout, InFocusHotkeysState, dispatch_in_focus_hotkey_release,
    dispatch_in_focus_hotkeys,
};
pub use settings_modal::{
    AdminUserAction, DeviceDropdownKind, SettingsModalLayout, SettingsModalState, SettingsTab,
    is_admin_user, synced_settings_with_vad,
};
pub use sidebar::{
    PROFILE_BAR_HEIGHT_DP, SIDEBAR_WIDTH_DP, SidebarLayout, SidebarOutcome, SidebarState,
};
pub use sidebar_voice::{VoiceClickAction, VoiceRowHit};
pub use update_modal::{
    UpdateModalButtonKind, UpdateModalButtonLayout, UpdateModalLayout, UpdateModalState,
    truncate_path_middle,
};
pub use welcome_card::draw_welcome_card;
pub use widgets::{
    Button, ButtonState, ButtonStyle, ScrollArea, TextInput, TextInputGeometry, TextInputOutcome,
    apply_button_cursor, apply_pointer_cursor, apply_text_cursor, draw_button, draw_card,
    draw_card_with_fill, measure_button_width, rect_contains, round_px, safe_scale, snap_dp,
    snap_rect,
};

/// Minimum logical width of the left sidebar column during drag-resize.
pub const SIDEBAR_MIN_W: f32 = 180.0;
/// Maximum logical width of the left sidebar column during drag-resize.
pub const SIDEBAR_MAX_W: f32 = 480.0;
/// Minimum logical width of the right members panel during drag-resize.
pub const MEMBERS_MIN_W: f32 = 180.0;
/// Maximum logical width of the right members panel during drag-resize.
pub const MEMBERS_MAX_W: f32 = 420.0;
/// Minimum logical width preserved for the center chat column.
pub const CENTER_MIN_W: f32 = 280.0;
const RESIZE_HIT_HALF_W: f32 = 4.0;

/// Desired OS mouse cursor shape for the current frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiCursor {
    #[default]
    Default,
    Pointer,
    Text,
    EwResize,
    NsResize,
}

/// Render target viewport dimensions and HiDPI scale factor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    pub width_px: u32,
    pub height_px: u32,
    pub scale: f32,
}

impl Viewport {
    pub fn new(width_px: u32, height_px: u32, scale: f32) -> Self {
        Self {
            width_px,
            height_px,
            scale: safe_scale(scale),
        }
    }

    pub fn width_dp(&self) -> f32 {
        self.width_px as f32 / safe_scale(self.scale)
    }

    pub fn height_dp(&self) -> f32 {
        self.height_px as f32 / safe_scale(self.scale)
    }
}

/// Pointer button identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButtonKind {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Press/release state of a mouse button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ElementState {
    Pressed,
    Released,
}

/// Active keyboard modifier flags.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

impl Modifiers {
    pub fn primary(&self) -> bool {
        self.ctrl || self.meta
    }
}

/// Logical key identifiers consumed by [`UiApp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyCode {
    Enter,
    Backspace,
    Delete,
    Tab,
    Escape,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
    A,
    C,
    M,
    V,
    X,
    Space,
    F1,
    Other(u32),
}

/// Mode for native file picker requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilePickMode {
    Image,
    File,
}

/// Closed set of input events accepted by [`UiApp::handle_event`].
#[derive(Clone, Debug, PartialEq)]
pub enum UiInputEvent {
    MouseMove {
        x_dp: f32,
        y_dp: f32,
    },
    MouseButton {
        button: MouseButtonKind,
        state: ElementState,
        x_dp: f32,
        y_dp: f32,
        modifiers: Modifiers,
    },
    Scroll {
        delta_x_dp: f32,
        delta_y_dp: f32,
        x_dp: f32,
        y_dp: f32,
    },
    KeyDown {
        key: KeyCode,
        modifiers: Modifiers,
        physical_key: Option<HotkeyKey>,
    },
    KeyUp {
        key: KeyCode,
        modifiers: Modifiers,
        physical_key: Option<HotkeyKey>,
    },
    Text(String),
    ImePreedit {
        text: String,
        cursor: Option<(usize, usize)>,
    },
    ImeCommit(String),
    ClipboardText(String),
    FilePicked {
        target_chat_id: Option<Uuid>,
        mode: FilePickMode,
        filename: String,
        mime_type: String,
        bytes: Vec<u8>,
    },
    FileDragHover {
        filename: Option<String>,
    },
    FileDragCancel,
    FocusChanged(bool),
    ModifiersChanged(Modifiers),
}

/// Closed set of side-effect actions emitted by [`UiApp::handle_event`].
#[derive(Clone, Debug, PartialEq)]
pub enum UiAction {
    Core(CoreCommand),
    CopyToClipboard(String),
    RequestPaste {
        allow_attachments: bool,
    },
    PickFile {
        mode: FilePickMode,
    },
    PickAvatarImage,
    SaveFile {
        suggested_name: String,
        attachment_id: Uuid,
    },
    OpenUrl(String),
    RevealPath(String),
    MinimizeToTray,
    Quit,
    SetWindowFullscreen(bool),
    ConfigureSystemHotkeys,
    RequestHotkeyPermission,
}

/// Top-level UI state machine and renderer.
pub struct UiApp {
    snapshot: AppStateSnapshot,
    auth: AuthScreenState,
    sidebar: SidebarState,
    chat_feed: ChatFeedState,
    members_search: MembersSearchState,
    call_panel: CallPanelState,
    screen_share_picker: ScreenSharePickerModal,
    settings_modal: SettingsModalState,
    update_modal: UpdateModalState,
    video_frames: HashMap<VideoSlot, UiVideoFrame>,
    video_textures: VideoTexturePool,
    avatar_textures: AvatarTextureCache,
    viewport: Viewport,
    window_focused: bool,
    in_focus_hotkeys: InFocusHotkeysState,
    desired_cursor: UiCursor,
    pointer_pos: Option<(f32, f32)>,
    sidebar_width_dp: f32,
    members_width_dp: f32,
    resizing_left: bool,
    resizing_right: bool,
    hover_resize_left: bool,
    hover_resize_right: bool,
    resize_start_width_dp: f32,
    scratch_text: TextSystem,
}

impl Default for UiApp {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameSink for UiApp {
    fn on_frame(&mut self, frame: &UiVideoFrame) {
        self.update_video_frame(frame.clone());
    }
}

impl UiApp {
    pub fn new() -> Self {
        Self {
            snapshot: AppStateSnapshot::default(),
            auth: AuthScreenState::new(),
            sidebar: SidebarState::new(),
            chat_feed: ChatFeedState::new(),
            members_search: MembersSearchState::new(),
            call_panel: CallPanelState::new(),
            screen_share_picker: ScreenSharePickerModal::new(),
            settings_modal: SettingsModalState::new(),
            update_modal: UpdateModalState::new(),
            video_frames: HashMap::new(),
            video_textures: VideoTexturePool::new(),
            avatar_textures: AvatarTextureCache::new(),
            viewport: Viewport::new(1280, 720, 1.0),
            window_focused: true,
            in_focus_hotkeys: InFocusHotkeysState::default(),
            desired_cursor: UiCursor::Default,
            pointer_pos: None,
            sidebar_width_dp: SIDEBAR_WIDTH_DP,
            members_width_dp: MEMBERS_PANEL_WIDTH_DP,
            resizing_left: false,
            resizing_right: false,
            hover_resize_left: false,
            hover_resize_right: false,
            resize_start_width_dp: 0.0,
            scratch_text: TextSystem::without_fallback(),
        }
    }

    pub fn snapshot(&self) -> &AppStateSnapshot {
        &self.snapshot
    }

    pub fn auth_screen(&self) -> &AuthScreenState {
        &self.auth
    }

    pub fn auth_screen_mut(&mut self) -> &mut AuthScreenState {
        &mut self.auth
    }

    pub fn sidebar(&self) -> &SidebarState {
        &self.sidebar
    }

    pub fn sidebar_mut(&mut self) -> &mut SidebarState {
        &mut self.sidebar
    }

    pub fn chat_feed(&self) -> &ChatFeedState {
        &self.chat_feed
    }

    pub fn chat_feed_mut(&mut self) -> &mut ChatFeedState {
        &mut self.chat_feed
    }

    pub fn members_search(&self) -> &MembersSearchState {
        &self.members_search
    }

    pub fn members_search_mut(&mut self) -> &mut MembersSearchState {
        &mut self.members_search
    }

    pub fn call_panel(&self) -> &CallPanelState {
        &self.call_panel
    }

    pub fn call_panel_mut(&mut self) -> &mut CallPanelState {
        &mut self.call_panel
    }

    pub fn is_call_fullscreen(&self) -> bool {
        self.call_panel.is_fullscreen()
    }

    pub fn exit_call_fullscreen(&mut self) {
        self.call_panel.exit_fullscreen();
    }

    pub fn screen_share_picker(&self) -> &ScreenSharePickerModal {
        &self.screen_share_picker
    }

    pub fn screen_share_picker_mut(&mut self) -> &mut ScreenSharePickerModal {
        &mut self.screen_share_picker
    }

    pub fn settings_modal(&self) -> &SettingsModalState {
        &self.settings_modal
    }

    pub fn settings_modal_mut(&mut self) -> &mut SettingsModalState {
        &mut self.settings_modal
    }

    /// Sets or clears a local profile avatar error (for example, from the desktop file picker).
    pub fn set_profile_avatar_error(&mut self, error: Option<String>) {
        self.settings_modal.set_local_avatar_error(error);
    }

    pub fn update_modal(&self) -> &UpdateModalState {
        &self.update_modal
    }

    pub fn update_modal_mut(&mut self) -> &mut UpdateModalState {
        &mut self.update_modal
    }

    pub fn video_frame(&self, slot: VideoSlot) -> Option<&UiVideoFrame> {
        self.video_frames.get(&slot)
    }

    pub fn video_textures(&self) -> &VideoTexturePool {
        &self.video_textures
    }

    pub fn window_focused(&self) -> bool {
        self.window_focused
    }

    /// Returns the desired OS cursor shape computed during the latest frame.
    pub fn desired_cursor(&self) -> UiCursor {
        self.desired_cursor
    }

    /// Returns the current logical width of the left sidebar panel.
    pub fn sidebar_width_dp(&self) -> f32 {
        self.sidebar_width_dp
    }

    /// Returns the current logical width of the right members panel.
    pub fn members_width_dp(&self) -> f32 {
        self.members_width_dp
    }

    /// Updates the desired cursor for the current frame (`Pointer`/`Text` override `Default`).
    pub fn set_cursor(&mut self, cursor: UiCursor) {
        if cursor != UiCursor::Default {
            self.desired_cursor = cursor;
        }
    }

    /// Advances active UI animations by `dt_secs` and returns `true` only when
    /// visible state actually changed (scroll moved, settings modal moved, or a GIF frame advanced).
    pub fn tick_animations(&mut self, dt_secs: f32) -> bool {
        let settings_was_active = self.settings_modal.has_active_animation();
        let _ = self.settings_modal.tick_animation(dt_secs, self.viewport);
        let settings_changed = settings_was_active && dt_secs.is_finite() && dt_secs > 0.0;
        let auth_changed = self.auth.tick_animations(dt_secs);
        let profile_scroll_changed = self.settings_modal.profile_scroll.tick(dt_secs);
        let audio_scroll_changed = self.settings_modal.audio_scroll.tick(dt_secs);
        let admin_scroll_changed = self.settings_modal.admin_users_scroll.tick(dt_secs);
        let metrics_scroll_changed = self.settings_modal.metrics_scroll.tick(dt_secs);
        let feed_changed = self.chat_feed.tick_animations(dt_secs);
        let sidebar_changed = self.sidebar.scroll.tick(dt_secs);
        let members_changed = self.members_search.members_scroll.tick(dt_secs);
        let search_changed = self.members_search.search_scroll.tick(dt_secs);
        let modal_list_changed = self.members_search.modal_list_scroll.tick(dt_secs);
        let update_notes_changed = self.update_modal.tick_animations(dt_secs);
        let picker_scroll_changed = self.screen_share_picker.tick_animations(dt_secs);
        let call_debounce_changed = self.call_panel.tick_focus_debounce(dt_secs);
        settings_changed
            || auth_changed
            || profile_scroll_changed
            || audio_scroll_changed
            || admin_scroll_changed
            || metrics_scroll_changed
            || feed_changed
            || sidebar_changed
            || members_changed
            || search_changed
            || modal_list_changed
            || update_notes_changed
            || picker_scroll_changed
            || call_debounce_changed
    }

    /// Returns `true` when any UI animation is currently in progress.
    pub fn has_active_animations(&self) -> bool {
        self.has_smooth_animations() || self.chat_feed.has_active_animations()
    }

    /// Returns `true` when smooth frame-by-frame animations (scrolls, settings modal)
    /// are active, excluding discrete GIF frame timers.
    pub fn has_smooth_animations(&self) -> bool {
        self.settings_modal.has_active_animation()
            || self.auth.is_animating()
            || self.settings_modal.profile_scroll.is_animating()
            || self.settings_modal.audio_scroll.is_animating()
            || self.settings_modal.admin_users_scroll.is_animating()
            || self.settings_modal.metrics_scroll.is_animating()
            || self.chat_feed.has_smooth_animations()
            || self.sidebar.scroll.is_animating()
            || self.members_search.members_scroll.is_animating()
            || self.members_search.search_scroll.is_animating()
            || self.members_search.modal_list_scroll.is_animating()
            || self.update_modal.has_active_animations()
            || self.screen_share_picker.has_active_animations()
    }

    /// Advances the live search debounce/pending timers and emits a server
    /// search action once the debounce window elapses.
    pub fn tick_search_debounce(
        &mut self,
        dt_secs: f32,
        state: &AppStateSnapshot,
    ) -> Option<UiAction> {
        self.members_search.tick_search_debounce(dt_secs, state)
    }

    /// Returns the delay until the next animation tick should be scheduled, or `None` when idle.
    pub fn next_animation_wake(&self) -> Option<std::time::Duration> {
        if self.has_smooth_animations() {
            return Some(std::time::Duration::from_millis(4));
        }
        let feed_wake = self.chat_feed.next_animation_wake();
        let search_wake = self
            .members_search
            .next_search_wake_ms()
            .map(std::time::Duration::from_millis);
        let call_wake = self.call_panel.next_debounce_wake();
        [feed_wake, search_wake, call_wake]
            .into_iter()
            .flatten()
            .min()
    }

    /// Returns `true` when the authenticated main chat is active with a selected chat
    /// and no blocking modal or overlay is open.
    pub fn can_accept_file_drop(&self) -> bool {
        !UpdateModalState::is_visible(&self.snapshot.update)
            && self.snapshot.auth_phase == AuthPhase::Authenticated
            && !self.settings_modal.is_open()
            && !self.screen_share_picker.is_open()
            && !self.members_search.has_open_modal()
            && !self.chat_feed.has_blocking_overlay()
            && !self.call_panel.is_fullscreen()
            && self.snapshot.selected_chat_id.is_some()
    }

    /// Immediately completes all running UI animations to their target state.
    pub fn settle_animations(&mut self) {
        self.settings_modal.settle_animation();
        self.auth.settle_animations();
        self.settings_modal.profile_scroll.settle();
        self.settings_modal.audio_scroll.settle();
        self.settings_modal.admin_users_scroll.settle();
        self.settings_modal.metrics_scroll.settle();
        self.chat_feed.settle_animations();
        self.sidebar.scroll.settle();
        self.members_search.members_scroll.settle();
        self.members_search.search_scroll.settle();
        self.members_search.modal_list_scroll.settle();
        self.update_modal.settle_animations();
        self.screen_share_picker.settle_animations();
    }

    /// Sets a dismissible local error message displayed in the active chat banner.
    pub fn set_local_error(&mut self, message: impl Into<String>) {
        self.chat_feed.local_error = Some(message.into());
    }

    /// Returns the currently displayed local UI error message, if any.
    pub fn local_error(&self) -> Option<&str> {
        self.chat_feed.local_error.as_deref()
    }

    /// Returns `true` while the Settings modal is actively capturing a hotkey binding.
    pub fn is_capturing_hotkey(&self) -> bool {
        self.settings_modal.is_capturing_hotkey()
    }

    /// Returns `true` when any editable `TextInput` currently holds keyboard focus.
    pub fn is_any_text_input_focused(&self) -> bool {
        if UpdateModalState::is_visible(&self.snapshot.update) {
            return false;
        }
        self.sidebar.search_input.is_focused()
            || self.chat_feed.composer.is_focused()
            || self.chat_feed.is_picker_search_focused()
            || self.members_search.search_input.is_focused()
            || self.members_search.title_input.is_focused()
            || self.members_search.user_filter_input.is_focused()
            || self.settings_modal.is_any_text_input_focused()
    }

    /// Replaces the current core state snapshot and updates screen sub-states.
    pub fn apply_snapshot(&mut self, snapshot: AppStateSnapshot) {
        let prev_user_id = self.snapshot.me.as_ref().map(|u| u.id);
        let prev_chat_id = self.snapshot.selected_chat_id;
        let prev_ws_state = self.snapshot.ws_state;
        let next_user_id = snapshot.me.as_ref().map(|u| u.id);
        let account_changed =
            prev_user_id.is_some() && next_user_id.is_some() && prev_user_id != next_user_id;

        if snapshot.auth_phase != AuthPhase::Authenticated || account_changed {
            self.sidebar.reset_session();
            self.members_search.reset_session();
            self.chat_feed.reset_session();
            self.avatar_textures.reset_session();
            self.settings_modal.reset_session_state();
            self.screen_share_picker.close();
            self.resizing_left = false;
            self.resizing_right = false;
            self.hover_resize_left = false;
            self.hover_resize_right = false;
            self.call_panel.exit_fullscreen();
            self.call_panel.splitter_mut().reset_interaction();
        } else if prev_chat_id != snapshot.selected_chat_id {
            self.members_search.on_chat_changed();
        }

        if !self.resizing_left
            && snapshot.settings.sidebar_width_dp != self.snapshot.settings.sidebar_width_dp
        {
            self.sidebar_width_dp = snapshot
                .settings
                .sidebar_width_dp
                .filter(|w| w.is_finite())
                .map(|w| w.clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W))
                .unwrap_or(SIDEBAR_WIDTH_DP);
        }
        if !self.resizing_right
            && snapshot.settings.members_width_dp != self.snapshot.settings.members_width_dp
        {
            self.members_width_dp = snapshot
                .settings
                .members_width_dp
                .filter(|w| w.is_finite())
                .map(|w| w.clamp(MEMBERS_MIN_W, MEMBERS_MAX_W))
                .unwrap_or(MEMBERS_PANEL_WIDTH_DP);
        }

        self.auth.sync_from_snapshot(&snapshot);
        self.chat_feed.sync_from_snapshot(&snapshot);
        self.avatar_textures.prune_unused(&snapshot);
        if prev_ws_state != WsConnectionState::Connected
            && snapshot.ws_state == WsConnectionState::Connected
        {
            self.avatar_textures.clear_failed_requests();
        }
        self.call_panel.sync_from_snapshot(&snapshot);
        self.screen_share_picker.sync_from_snapshot(&snapshot);
        self.settings_modal.sync_from_snapshot(&snapshot);

        if snapshot.auth_phase != AuthPhase::Authenticated
            || (snapshot.active_call.is_none() && !snapshot.camera_preview_active)
        {
            self.video_frames.clear();
        } else {
            let active_slots = active_video_slots(&snapshot);
            self.video_frames
                .retain(|slot, _| active_slots.contains(slot));
        }

        if snapshot.auth_phase != AuthPhase::Authenticated {
            self.in_focus_hotkeys.clear_all();
        } else if snapshot.active_call.is_none()
            || !matches!(snapshot.settings.voice_mode, VoiceMode::PushToTalk { .. })
        {
            self.in_focus_hotkeys.clear_ptt();
        }
        self.snapshot = snapshot;
    }

    /// Drains background [`CoreCommand`]s queued during snapshot sync or render (e.g. image/avatar prefetch).
    pub fn drain_pending_commands(&mut self) -> Vec<CoreCommand> {
        let mut cmds = self.chat_feed.drain_pending_commands();
        cmds.extend(self.avatar_textures.drain_pending_commands());
        cmds.extend(self.settings_modal.drain_pending_commands());
        cmds
    }

    /// Updates the latest decoded premultiplied RGBA video frame for a slot.
    /// Frames with zero dimensions or mismatched byte lengths are ignored.
    pub fn update_video_frame(&mut self, frame: UiVideoFrame) {
        let Some(expected) = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|px| px.checked_mul(4))
        else {
            return;
        };
        if frame.width == 0 || frame.height == 0 || frame.premul_rgba.len() != expected {
            return;
        }
        self.video_frames.insert(frame.slot, frame);
    }

    /// Processes a single UI input event and returns any resulting [`UiAction`]s.
    pub fn handle_event(&mut self, event: UiInputEvent) -> Vec<UiAction> {
        let mut actions = Vec::new();
        match &event {
            UiInputEvent::MouseMove { x_dp, y_dp }
            | UiInputEvent::MouseButton { x_dp, y_dp, .. }
            | UiInputEvent::Scroll { x_dp, y_dp, .. }
                if x_dp.is_finite() && y_dp.is_finite() =>
            {
                self.pointer_pos = Some((*x_dp, *y_dp));
            }
            _ => {}
        }
        if let UiInputEvent::FocusChanged(focused) = event {
            self.window_focused = focused;
            actions.push(UiAction::Core(CoreCommand::SetWindowFocused(focused)));
            if !focused {
                self.in_focus_hotkeys.on_focus_lost(&mut actions);
                self.settings_modal.cancel_hotkey_capture();
                self.finish_panel_resize(&mut actions);
                self.hover_resize_left = false;
                self.hover_resize_right = false;
                self.call_panel
                    .splitter_mut()
                    .finish_drag(&mut self.snapshot.settings, &mut actions);
                self.call_panel.splitter_mut().clear_hover();
            }
        }

        // Always release held PTT/Mute hotkeys on KeyUp/ModifiersChanged before modal capture.
        if self.handle_hotkey_key_up(&event, &mut actions)
            || matches!(event, UiInputEvent::ModifiersChanged(_))
        {
            return actions;
        }

        // Always clear drag-hover overlay on cancel regardless of active modal/screen.
        if matches!(event, UiInputEvent::FileDragCancel) {
            self.chat_feed.clear_file_drag_hover();
            return actions;
        }
        if matches!(
            event,
            UiInputEvent::FileDragHover { .. } | UiInputEvent::FilePicked { .. }
        ) {
            if self.can_accept_file_drop() {
                let (_, center_rect, _) = self.authenticated_columns(self.viewport);
                let (_, _, feed_rect) = self.split_center_column(center_rect);
                let (feed_actions, _) = self.chat_feed.handle_event(
                    &event,
                    &self.snapshot,
                    &mut self.scratch_text,
                    feed_rect,
                    self.viewport,
                );
                actions.extend(feed_actions);
            } else {
                self.chat_feed.clear_file_drag_hover();
            }
            return actions;
        }

        let is_escape = matches!(
            event,
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            }
        );

        // Global update modal captures all remaining input while visible.
        if UpdateModalState::is_visible(&self.snapshot.update) {
            if self.resizing_left || self.resizing_right {
                self.finish_panel_resize(&mut actions);
                self.hover_resize_left = false;
                self.hover_resize_right = false;
            }
            self.call_panel
                .splitter_mut()
                .finish_drag(&mut self.snapshot.settings, &mut actions);
            self.call_panel.splitter_mut().clear_hover();
            let modal_actions =
                self.update_modal
                    .handle_event(&event, &self.snapshot.update, self.viewport);
            let dismissed_by_escape = is_escape
                && modal_actions
                    .iter()
                    .any(|a| matches!(a, UiAction::Core(CoreCommand::DismissUpdate)));
            actions.extend(modal_actions);
            if dismissed_by_escape {
                self.focus_composer_if_ready();
            }
            return actions;
        }

        if self.snapshot.auth_phase != AuthPhase::Authenticated {
            if self.snapshot.restoring_session {
                return actions;
            }
            let auth_actions = self.auth.handle_event(
                &event,
                &self.snapshot,
                &mut self.scratch_text,
                self.viewport,
            );
            actions.extend(auth_actions);
            return actions;
        }

        // Floating incoming DM call card takes priority over Settings and ScreenSharePicker modals.
        if self.screen_share_picker.is_open() || self.settings_modal.is_open() {
            let (incoming_consumed, incoming_actions) =
                self.call_panel
                    .handle_incoming_event(&event, &self.snapshot, self.viewport);
            actions.extend(incoming_actions);
            if incoming_consumed {
                return actions;
            }
        }

        // Screen-share picker modal captures all input while open (Esc beats Fullscreen).
        if self.screen_share_picker.is_open() {
            if self.resizing_left || self.resizing_right {
                self.finish_panel_resize(&mut actions);
                self.hover_resize_left = false;
                self.hover_resize_right = false;
            }
            self.call_panel
                .splitter_mut()
                .finish_drag(&mut self.snapshot.settings, &mut actions);
            self.call_panel.splitter_mut().clear_hover();
            let modal_actions =
                self.screen_share_picker
                    .handle_event(&event, &self.snapshot, self.viewport);
            actions.extend(modal_actions);
            if is_escape && !self.screen_share_picker.is_open() {
                self.focus_composer_if_ready();
            }
            return actions;
        }

        // Settings modal captures all input while open.
        if self.settings_modal.is_open() {
            if self.resizing_left || self.resizing_right {
                self.finish_panel_resize(&mut actions);
                self.hover_resize_left = false;
                self.hover_resize_right = false;
            }
            self.call_panel
                .splitter_mut()
                .finish_drag(&mut self.snapshot.settings, &mut actions);
            self.call_panel.splitter_mut().clear_hover();
            let modal_actions = self.settings_modal.handle_event(
                &event,
                &self.snapshot,
                &mut self.scratch_text,
                self.viewport,
            );
            if modal_actions
                .iter()
                .any(|a| matches!(a, UiAction::Core(CoreCommand::ForcePttRelease)))
            {
                self.in_focus_hotkeys.clear_ptt();
            }
            actions.extend(modal_actions);
            if is_escape && !self.settings_modal.is_open() {
                self.focus_composer_if_ready();
            }
            return actions;
        }

        // In-focus PTT and Mute hotkeys (guarded against text inputs, modals, and key repeat).
        if self.handle_in_focus_hotkeys(&event, &mut actions) {
            return actions;
        }

        // Global F1 hotkey opens Settings (Profile tab), closing open overlays first,
        // unless Shift/primary/Alt is held or F1 is bound by the user in hotkeys.
        if let UiInputEvent::KeyDown {
            key: KeyCode::F1,
            modifiers,
            ..
        } = &event
            && !modifiers.primary()
            && !modifiers.alt
            && !modifiers.shift
        {
            let hotkeys = settings_hotkeys_tab::effective_hotkeys(&self.snapshot.settings);
            let f1_bound = [
                hotkeys.push_to_talk.as_ref(),
                hotkeys.toggle_mute.as_ref(),
                hotkeys.toggle_deafen.as_ref(),
            ]
            .into_iter()
            .flatten()
            .any(|b| b.key == HotkeyKey::F1);
            if !f1_bound {
                if self.resizing_left || self.resizing_right {
                    self.finish_panel_resize(&mut actions);
                    self.hover_resize_left = false;
                    self.hover_resize_right = false;
                }
                self.call_panel
                    .splitter_mut()
                    .finish_drag(&mut self.snapshot.settings, &mut actions);
                self.call_panel.splitter_mut().clear_hover();
                self.call_panel.dismiss_overlays();
                self.sidebar.blur_search();
                self.members_search.close_modal();
                self.chat_feed.dismiss_overlays();
                self.settings_modal.set_pointer_pos(self.pointer_pos);
                let open_actions = self.settings_modal.open_on_tab_animated(
                    SettingsTab::Profile,
                    &self.snapshot,
                    self.viewport,
                );
                actions.extend(open_actions);
                return actions;
            }
        }

        // Any mouse click outside an open members/search modal clears search jump highlight.
        if matches!(
            event,
            UiInputEvent::MouseButton {
                state: ElementState::Pressed,
                ..
            }
        ) && !self.members_search.has_open_modal()
            && (self.snapshot.around_seq.is_some() || self.chat_feed.has_search_highlight())
        {
            self.chat_feed.clear_search_highlight();
            actions.push(UiAction::Core(CoreCommand::ClearAroundSeq));
        }

        let (sidebar_rect, center_rect, members_rect) = self.authenticated_columns(self.viewport);
        if members_rect.w <= 0.0 && self.resizing_right {
            self.resizing_right = false;
            self.hover_resize_right = false;
        }
        let (call_top_rect, splitter_rect, feed_rect) = self.split_center_column(center_rect);

        // Keep active call-panel horizontal splitter drag captured regardless of pointer position.
        if self.call_panel.splitter().is_dragging() {
            let consumed = self.call_panel.splitter_mut().handle_event(
                &event,
                center_rect,
                splitter_rect,
                call_top_rect.h,
                &mut self.snapshot.settings,
                &mut actions,
            );
            if self.call_panel.splitter().is_dragging() || self.call_panel.splitter().is_hovered() {
                self.desired_cursor = UiCursor::NsResize;
            }
            if consumed {
                return actions;
            }
        }

        // Keep active panel divider drag captured regardless of pointer position.
        if self.resizing_left || self.resizing_right {
            match event {
                UiInputEvent::MouseMove { x_dp, .. } if x_dp.is_finite() => {
                    let vw = self.viewport.width_dp();
                    if self.resizing_left {
                        let max_sidebar = if members_rect.w > 0.0 {
                            (vw - CENTER_MIN_W - members_rect.w).clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W)
                        } else {
                            (vw - CENTER_MIN_W).clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W)
                        };
                        self.sidebar_width_dp = x_dp.clamp(SIDEBAR_MIN_W, max_sidebar);
                        self.hover_resize_left = true;
                        self.hover_resize_right = false;
                    } else if self.resizing_right {
                        let max_members = (vw - CENTER_MIN_W - sidebar_rect.w)
                            .clamp(MEMBERS_MIN_W, MEMBERS_MAX_W);
                        self.members_width_dp = (vw - x_dp).clamp(MEMBERS_MIN_W, max_members);
                        self.hover_resize_right = true;
                        self.hover_resize_left = false;
                    }
                    self.desired_cursor = UiCursor::EwResize;
                    return actions;
                }
                UiInputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    state: ElementState::Released,
                    x_dp,
                    ..
                } => {
                    self.finish_panel_resize(&mut actions);
                    let (new_sidebar, _, new_members) = self.authenticated_columns(self.viewport);
                    self.update_resize_hover(
                        x_dp.is_finite().then_some(x_dp),
                        new_sidebar,
                        new_members,
                    );
                    return actions;
                }
                _ => {}
            }
        }

        // Keep active scrollbar drag captured even if the pointer moves across panels
        // or over floating overlays such as an incoming call card.
        if matches!(
            event,
            UiInputEvent::MouseMove { .. }
                | UiInputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    state: ElementState::Released,
                    ..
                }
        ) {
            if self.call_panel.is_dragging_overlay() {
                let panel_rect = if self.call_panel.is_fullscreen() {
                    Rect::new(
                        0.0,
                        0.0,
                        self.viewport.width_dp(),
                        self.viewport.height_dp(),
                    )
                } else {
                    call_top_rect
                };
                let (_, call_actions, _) = self.call_panel.handle_panel_event(
                    &event,
                    &self.snapshot,
                    panel_rect,
                    self.viewport,
                );
                actions.extend(call_actions);
                return actions;
            }
            if self.sidebar.scroll.is_dragging() {
                let (side_actions, _) = self.sidebar.handle_event(
                    &event,
                    &self.snapshot,
                    &mut self.scratch_text,
                    sidebar_rect,
                    self.viewport.scale,
                );
                actions.extend(side_actions);
                return actions;
            }
            if self.chat_feed.scroll.is_dragging()
                || self.chat_feed.composer_scrollbar_dragging()
                || self.chat_feed.is_selecting_text()
            {
                let (feed_actions, _) = self.chat_feed.handle_event(
                    &event,
                    &self.snapshot,
                    &mut self.scratch_text,
                    feed_rect,
                    self.viewport,
                );
                actions.extend(feed_actions);
                return actions;
            }
            if self.members_search.members_scroll.is_dragging() {
                let panel_actions = self.members_search.handle_panel_event(
                    &event,
                    &self.snapshot,
                    members_rect,
                    self.viewport.scale,
                );
                actions.extend(panel_actions);
                return actions;
            }
        }

        // Floating incoming DM call card takes priority over background widgets.
        let (incoming_consumed, incoming_actions) =
            self.call_panel
                .handle_incoming_event(&event, &self.snapshot, self.viewport);
        actions.extend(incoming_actions);
        if incoming_consumed {
            return actions;
        }

        // Authenticated main chat screen routing.
        if self.members_search.has_open_modal() {
            let (consumed, modal_actions) = self.members_search.handle_modal_event(
                &event,
                &self.snapshot,
                &mut self.scratch_text,
                self.viewport,
            );
            actions.extend(modal_actions);
            if let Some((chat_id, seq)) = self.members_search.take_jumped_seq() {
                self.chat_feed.request_jump_to_seq(chat_id, seq);
            }
            if is_escape && !self.members_search.has_open_modal() {
                self.focus_composer_if_ready();
            }
            if consumed {
                return actions;
            }
        }

        if self.chat_feed.has_blocking_overlay() {
            let (feed_actions, _) = self.chat_feed.handle_event(
                &event,
                &self.snapshot,
                &mut self.scratch_text,
                feed_rect,
                self.viewport,
            );
            actions.extend(feed_actions);
            if self.chat_feed.composer.is_focused() {
                self.sidebar.blur_search();
            }
            return actions;
        }

        // Fullscreen call stage takes the entire viewport (sidebar/chat/members are hidden).
        if self.call_panel.is_fullscreen() {
            let full_rect = Rect::new(
                0.0,
                0.0,
                self.viewport.width_dp(),
                self.viewport.height_dp(),
            );
            let (_, call_actions, call_outcome) = self.call_panel.handle_panel_event(
                &event,
                &self.snapshot,
                full_rect,
                self.viewport,
            );
            actions.extend(call_actions);
            match call_outcome {
                CallPanelOutcome::OpenAudioSettings => {
                    self.settings_modal.set_pointer_pos(self.pointer_pos);
                    let open_actions = self.settings_modal.open_on_tab_animated(
                        SettingsTab::AudioVideo,
                        &self.snapshot,
                        self.viewport,
                    );
                    actions.extend(open_actions);
                }
                CallPanelOutcome::OpenScreenSharePickerStart => {
                    self.screen_share_picker.open_start(&self.snapshot);
                }
                CallPanelOutcome::OpenScreenSharePickerUpdate => {
                    self.screen_share_picker.open_update(&self.snapshot);
                }
                CallPanelOutcome::None => {}
            }
            if actions
                .iter()
                .any(|a| matches!(a, UiAction::MinimizeToTray))
                && self.call_panel.exit_fullscreen()
            {
                actions.push(UiAction::SetWindowFullscreen(false));
            }
            return actions;
        }

        if self.call_panel.has_open_overlay() {
            let (consumed, call_actions, call_outcome) = self.call_panel.handle_panel_event(
                &event,
                &self.snapshot,
                call_top_rect,
                self.viewport,
            );
            actions.extend(call_actions);
            if is_escape && !self.call_panel.has_open_overlay() {
                self.focus_composer_if_ready();
            }
            match call_outcome {
                CallPanelOutcome::OpenAudioSettings => {
                    self.settings_modal.set_pointer_pos(self.pointer_pos);
                    let open_actions = self.settings_modal.open_on_tab_animated(
                        SettingsTab::AudioVideo,
                        &self.snapshot,
                        self.viewport,
                    );
                    actions.extend(open_actions);
                    return actions;
                }
                CallPanelOutcome::OpenScreenSharePickerStart => {
                    self.screen_share_picker.open_start(&self.snapshot);
                    return actions;
                }
                CallPanelOutcome::OpenScreenSharePickerUpdate => {
                    self.screen_share_picker.open_update(&self.snapshot);
                    return actions;
                }
                CallPanelOutcome::None => {}
            }
            if consumed {
                if matches!(event, UiInputEvent::MouseMove { .. }) {
                    self.hover_resize_left = false;
                    self.hover_resize_right = false;
                }
                return actions;
            }
        }

        // Panel divider hover & drag initiation (±4dp around sidebar/members borders).
        match event {
            UiInputEvent::MouseMove { x_dp, .. } if x_dp.is_finite() => {
                self.update_resize_hover(Some(x_dp), sidebar_rect, members_rect);
                if self.hover_resize_left || self.hover_resize_right {
                    self.desired_cursor = UiCursor::EwResize;
                }
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                ..
            } if x_dp.is_finite() => {
                self.update_resize_hover(Some(x_dp), sidebar_rect, members_rect);
                if self.hover_resize_left {
                    self.resizing_left = true;
                    self.resize_start_width_dp = sidebar_rect.w;
                    self.desired_cursor = UiCursor::EwResize;
                    return actions;
                }
                if self.hover_resize_right {
                    self.resizing_right = true;
                    self.resize_start_width_dp = members_rect.w;
                    self.desired_cursor = UiCursor::EwResize;
                    return actions;
                }
            }
            _ => {}
        }

        // Call-panel horizontal 6dp splitter hover, drag, and double-click reset.
        let splitter_consumed = self.call_panel.splitter_mut().handle_event(
            &event,
            center_rect,
            splitter_rect,
            call_top_rect.h,
            &mut self.snapshot.settings,
            &mut actions,
        );
        if self.call_panel.splitter().is_dragging() || self.call_panel.splitter().is_hovered() {
            self.desired_cursor = UiCursor::NsResize;
        }
        if splitter_consumed {
            return actions;
        }

        let was_call_overlay_open = self.call_panel.has_open_overlay();
        let (call_consumed, call_actions, call_outcome) = self.call_panel.handle_panel_event(
            &event,
            &self.snapshot,
            call_top_rect,
            self.viewport,
        );
        actions.extend(call_actions);
        if is_escape && was_call_overlay_open && !self.call_panel.has_open_overlay() {
            self.focus_composer_if_ready();
        }
        match call_outcome {
            CallPanelOutcome::OpenAudioSettings => {
                self.settings_modal.set_pointer_pos(self.pointer_pos);
                let open_actions = self.settings_modal.open_on_tab_animated(
                    SettingsTab::AudioVideo,
                    &self.snapshot,
                    self.viewport,
                );
                actions.extend(open_actions);
                return actions;
            }
            CallPanelOutcome::OpenScreenSharePickerStart => {
                self.screen_share_picker.open_start(&self.snapshot);
                return actions;
            }
            CallPanelOutcome::OpenScreenSharePickerUpdate => {
                self.screen_share_picker.open_update(&self.snapshot);
                return actions;
            }
            CallPanelOutcome::None => {}
        }
        if call_consumed {
            return actions;
        }

        let (side_actions, side_outcome) = self.sidebar.handle_event(
            &event,
            &self.snapshot,
            &mut self.scratch_text,
            sidebar_rect,
            self.viewport.scale,
        );
        let sidebar_copied = side_actions
            .iter()
            .any(|a| matches!(a, UiAction::CopyToClipboard(_)));
        actions.extend(side_actions);
        match side_outcome {
            SidebarOutcome::OpenNewDm => {
                self.members_search.open_create_dm();
                actions.push(UiAction::Core(CoreCommand::LoadUsers));
            }
            SidebarOutcome::OpenNewGroup => {
                self.members_search.open_create_group();
                actions.push(UiAction::Core(CoreCommand::LoadUsers));
            }
            SidebarOutcome::OpenSettings | SidebarOutcome::OpenProfile => {
                self.settings_modal.set_pointer_pos(self.pointer_pos);
                let open_actions = self.settings_modal.open_on_tab_animated(
                    SettingsTab::Profile,
                    &self.snapshot,
                    self.viewport,
                );
                actions.extend(open_actions);
            }
            SidebarOutcome::None => {}
        }

        let skip_feed_key_down = matches!(event, UiInputEvent::KeyDown { .. })
            && (self.sidebar.search_input.is_focused() || sidebar_copied);
        if !skip_feed_key_down {
            let (feed_actions, feed_outcome) = self.chat_feed.handle_event(
                &event,
                &self.snapshot,
                &mut self.scratch_text,
                feed_rect,
                self.viewport,
            );
            actions.extend(feed_actions);
            if self.chat_feed.composer.is_focused() {
                self.sidebar.blur_search();
            }
            match feed_outcome {
                ChatFeedOutcome::OpenSearch => self.members_search.open_search(),
                ChatFeedOutcome::ToggleMembers => self.members_search.toggle_panel(),
                ChatFeedOutcome::OpenNewDm => {
                    self.members_search.open_create_dm();
                    actions.push(UiAction::Core(CoreCommand::LoadUsers));
                }
                ChatFeedOutcome::OpenNewGroup => {
                    self.members_search.open_create_group();
                    actions.push(UiAction::Core(CoreCommand::LoadUsers));
                }
                ChatFeedOutcome::OpenOwnProfile => {
                    self.settings_modal.set_pointer_pos(self.pointer_pos);
                    let open_actions = self.settings_modal.open_on_tab_animated(
                        SettingsTab::Profile,
                        &self.snapshot,
                        self.viewport,
                    );
                    actions.extend(open_actions);
                }
                ChatFeedOutcome::None => {}
            }
        }

        let panel_actions = self.members_search.handle_panel_event(
            &event,
            &self.snapshot,
            members_rect,
            self.viewport.scale,
        );
        actions.extend(panel_actions);
        if let Some((chat_id, seq)) = self.members_search.take_jumped_seq() {
            self.chat_feed.request_jump_to_seq(chat_id, seq);
        }
        if actions
            .iter()
            .any(|a| matches!(a, UiAction::MinimizeToTray))
            && self.call_panel.exit_fullscreen()
        {
            actions.push(UiAction::SetWindowFullscreen(false));
        }

        actions
    }

    fn focus_composer_if_ready(&mut self) {
        if self.snapshot.auth_phase == AuthPhase::Authenticated
            && self.snapshot.selected_chat_id.is_some()
            && self.snapshot.active_call.is_none()
            && !self.settings_modal.is_open()
            && !self.screen_share_picker.is_open()
            && !self.members_search.has_open_modal()
            && !self.call_panel.is_fullscreen()
            && !self.call_panel.has_open_overlay()
            && !self.chat_feed.has_blocking_overlay()
        {
            self.sidebar.blur_search();
            self.chat_feed.focus_composer();
        }
    }

    fn handle_hotkey_key_up(&mut self, event: &UiInputEvent, actions: &mut Vec<UiAction>) -> bool {
        dispatch_in_focus_hotkey_release(&mut self.in_focus_hotkeys, event, actions)
    }

    fn handle_in_focus_hotkeys(
        &mut self,
        event: &UiInputEvent,
        actions: &mut Vec<UiAction>,
    ) -> bool {
        let text_input_focused = self.is_any_text_input_focused();
        let modal_or_overlay_open =
            self.members_search.has_open_modal() || self.chat_feed.has_blocking_overlay();
        dispatch_in_focus_hotkeys(
            &mut self.in_focus_hotkeys,
            event,
            &self.snapshot,
            self.window_focused,
            text_input_focused,
            modal_or_overlay_open,
            actions,
        )
    }

    fn split_center_column(&self, center_rect: Rect) -> (Rect, Rect, Rect) {
        let call_h =
            self.call_panel
                .desired_top_height_dp(&self.snapshot, center_rect.w, center_rect.h);
        if call_h <= 0.0 {
            let zero = Rect::new(center_rect.x, center_rect.y, center_rect.w, 0.0);
            return (zero, zero, center_rect);
        }
        let call_rect = Rect::new(center_rect.x, center_rect.y, center_rect.w, call_h);
        let splitter_h = if self.snapshot.active_call.is_some() && !self.call_panel.collapsed {
            CALL_SPLITTER_HEIGHT_DP
        } else {
            0.0
        };
        let splitter_rect = Rect::new(
            center_rect.x,
            center_rect.y + call_h,
            center_rect.w,
            splitter_h,
        );
        let feed_y = center_rect.y + call_h + splitter_h;
        let feed_h = (center_rect.h - call_h - splitter_h).max(0.0);
        let feed_rect = Rect::new(center_rect.x, feed_y, center_rect.w, feed_h);
        (call_rect, splitter_rect, feed_rect)
    }

    fn finish_panel_resize(&mut self, actions: &mut Vec<UiAction>) {
        let mut changed = false;
        if self.resizing_left {
            self.resizing_left = false;
            if (self.sidebar_width_dp - self.resize_start_width_dp).abs() > 0.01 {
                changed = true;
            }
        }
        if self.resizing_right {
            self.resizing_right = false;
            if (self.members_width_dp - self.resize_start_width_dp).abs() > 0.01 {
                changed = true;
            }
        }
        if changed {
            let mut next = self.snapshot.settings.clone();
            next.sidebar_width_dp = Some(self.sidebar_width_dp);
            next.members_width_dp = Some(self.members_width_dp);
            self.snapshot.settings.sidebar_width_dp = next.sidebar_width_dp;
            self.snapshot.settings.members_width_dp = next.members_width_dp;
            actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
                next,
            ))));
        }
    }

    fn update_resize_hover(&mut self, x_dp: Option<f32>, sidebar_rect: Rect, members_rect: Rect) {
        let Some(x) = x_dp.filter(|v| v.is_finite()) else {
            self.hover_resize_left = self.resizing_left;
            self.hover_resize_right = self.resizing_right;
            return;
        };
        let on_left = (x - sidebar_rect.right()).abs() < RESIZE_HIT_HALF_W;
        let on_right =
            !on_left && members_rect.w > 0.0 && (x - members_rect.x).abs() < RESIZE_HIT_HALF_W;
        self.hover_resize_left = self.resizing_left || on_left;
        self.hover_resize_right = self.resizing_right || on_right;
    }

    fn authenticated_columns(&self, vp: Viewport) -> (Rect, Rect, Rect) {
        let vw = vp.width_dp();
        let vh = vp.height_dp();
        let show_members = self.members_search.panel_open
            && vw >= 900.0
            && self.snapshot.selected_chat_id.is_some();
        let raw_sidebar = self.sidebar_width_dp.clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W);
        let raw_members = if show_members {
            self.members_width_dp.clamp(MEMBERS_MIN_W, MEMBERS_MAX_W)
        } else {
            0.0
        };
        let (sidebar_w, members_w) = if show_members {
            let max_total = (vw - CENTER_MIN_W).max(SIDEBAR_MIN_W + MEMBERS_MIN_W);
            if raw_sidebar + raw_members <= max_total {
                (raw_sidebar, raw_members)
            } else if self.resizing_right {
                let sw = (max_total - raw_members).clamp(SIDEBAR_MIN_W, raw_sidebar);
                let mw = (max_total - sw).clamp(MEMBERS_MIN_W, MEMBERS_MAX_W);
                (sw, mw)
            } else {
                let mw = (max_total - raw_sidebar).clamp(MEMBERS_MIN_W, raw_members);
                let sw = (max_total - mw).clamp(SIDEBAR_MIN_W, SIDEBAR_MAX_W);
                (sw, mw)
            }
        } else {
            let max_sidebar = (vw - CENTER_MIN_W).clamp(SIDEBAR_MIN_W.min(vw), SIDEBAR_MAX_W);
            (raw_sidebar.min(max_sidebar), 0.0)
        };
        let center_w = (vw - sidebar_w - members_w).max(0.0);
        (
            Rect::new(0.0, 0.0, sidebar_w, vh),
            Rect::new(sidebar_w, 0.0, center_w, vh),
            Rect::new(sidebar_w + center_w, 0.0, members_w, vh),
        )
    }

    /// Records the current frame into `list` for the given `viewport`.
    pub fn render(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        viewport: Viewport,
    ) {
        let vp = Viewport::new(viewport.width_px, viewport.height_px, viewport.scale);
        self.viewport = vp;
        self.desired_cursor = UiCursor::Default;
        icons.set_scale(vp.scale);
        list.begin(vp.width_px, vp.height_px, vp.scale, Some(palette::BG));
        ts.begin_frame(list);
        self.chat_feed.flush_pending_texture_frees(list);
        self.avatar_textures.flush_pending_frees(list);
        if self.snapshot.auth_phase != AuthPhase::Authenticated
            || (self.snapshot.active_call.is_none() && !self.snapshot.camera_preview_active)
        {
            self.video_textures.clear_all(list);
        } else {
            let active_slots = active_video_slots(&self.snapshot);
            self.video_textures.reclaim_inactive(list, &active_slots);
        }

        if self.snapshot.auth_phase != AuthPhase::Authenticated {
            if self.snapshot.restoring_session {
                let s = vp.scale;
                let mut label = Paragraph::new(Wrap::Words);
                label.push("Подключение...", TextStyle::sans(15.0, palette::TEXT_MUTED));
                label.layout(ts, vp.width_dp().max(80.0), s);
                let x_px = round_px(
                    ((vp.width_dp() - label.max_line_width_px() / s) * 0.5).max(0.0),
                    s,
                );
                let y_px = round_px(((vp.height_dp() - label.height_dp()) * 0.5).max(0.0), s);
                ts.draw_paragraph(list, &label, x_px / s, y_px / s);
            } else {
                self.auth.render(list, ts, icons, &self.snapshot, vp);
                self.set_cursor(self.auth.desired_cursor(&self.snapshot, self.pointer_pos));
            }
        } else if self.call_panel.is_fullscreen() {
            let full_rect = Rect::new(0.0, 0.0, vp.width_dp(), vp.height_dp());
            self.call_panel.splitter_mut().set_rect(Rect::default());
            self.hover_resize_left = false;
            self.hover_resize_right = false;
            {
                let mut ctx = CallRenderCtx {
                    list,
                    ts,
                    icons,
                    video_frames: &self.video_frames,
                    video_textures: &mut self.video_textures,
                    avatars: &mut self.avatar_textures,
                };
                self.call_panel
                    .render_top_zone(&mut ctx, &self.snapshot, full_rect, vp);
            }
            {
                let mut rctx = RenderCtx {
                    list,
                    ts,
                    icons,
                    avatars: &mut self.avatar_textures,
                };
                self.call_panel
                    .render_overlays(&mut rctx, &self.snapshot, vp);
                self.members_search
                    .render_modal(&mut rctx, &self.snapshot, vp);
            }
            self.screen_share_picker
                .render(list, ts, icons, &self.snapshot, vp);
            {
                let mut ctx = CallRenderCtx {
                    list,
                    ts,
                    icons,
                    video_frames: &self.video_frames,
                    video_textures: &mut self.video_textures,
                    avatars: &mut self.avatar_textures,
                };
                self.settings_modal.render(&mut ctx, &self.snapshot, vp);
            }
            {
                let mut rctx = RenderCtx {
                    list,
                    ts,
                    icons,
                    avatars: &mut self.avatar_textures,
                };
                self.call_panel
                    .render_incoming_overlay(&mut rctx, &self.snapshot, vp);
            }
            if let Some(incoming_cursor) =
                call_panel_incoming_cursor(&self.call_panel, &self.snapshot, self.pointer_pos)
            {
                self.set_cursor(incoming_cursor);
            } else if self.settings_modal.is_visible() {
                self.set_cursor(self.settings_modal.desired_cursor());
            } else if self.screen_share_picker.is_open() {
                self.set_cursor(self.screen_share_picker.desired_cursor(self.pointer_pos));
            } else if self.members_search.has_open_modal() {
                self.set_cursor(self.members_search.desired_modal_cursor(self.pointer_pos));
            } else if let Some(call_overlay_cursor) =
                call_panel_overlay_cursor(&self.call_panel, &self.snapshot, self.pointer_pos)
            {
                self.set_cursor(call_overlay_cursor);
            } else {
                self.set_cursor(call_panel_top_cursor(
                    &self.call_panel,
                    &self.snapshot,
                    self.pointer_pos,
                ));
            }
        } else {
            let (sidebar_rect, center_rect, members_rect) = self.authenticated_columns(vp);
            let (call_top_rect, splitter_rect, feed_rect) = self.split_center_column(center_rect);
            self.call_panel.splitter_mut().set_rect(splitter_rect);
            {
                let mut rctx = RenderCtx {
                    list,
                    ts,
                    icons,
                    avatars: &mut self.avatar_textures,
                };
                self.sidebar
                    .render(&mut rctx, &self.snapshot, sidebar_rect, vp.scale);
            }
            {
                let mut ctx = CallRenderCtx {
                    list,
                    ts,
                    icons,
                    video_frames: &self.video_frames,
                    video_textures: &mut self.video_textures,
                    avatars: &mut self.avatar_textures,
                };
                self.call_panel
                    .render_top_zone(&mut ctx, &self.snapshot, call_top_rect, vp);
            }
            {
                let mut rctx = RenderCtx {
                    list,
                    ts,
                    icons,
                    avatars: &mut self.avatar_textures,
                };
                self.chat_feed
                    .render(&mut rctx, &self.snapshot, feed_rect, vp);
                self.members_search
                    .render_panel(&mut rctx, &self.snapshot, members_rect, vp.scale);
            }

            let dividers_interactive = !self.settings_modal.is_visible()
                && !self.screen_share_picker.is_open()
                && !self.members_search.has_open_modal()
                && !self.chat_feed.has_blocking_overlay()
                && call_panel_overlay_cursor(&self.call_panel, &self.snapshot, self.pointer_pos)
                    .is_none();
            if dividers_interactive {
                self.call_panel
                    .splitter_mut()
                    .update_hover(self.pointer_pos);
                self.update_resize_hover(
                    self.pointer_pos.map(|(x, _)| x),
                    sidebar_rect,
                    members_rect,
                );
            } else {
                self.call_panel.splitter_mut().clear_hover();
            }
            render_call_splitter(
                list,
                splitter_rect,
                self.call_panel.splitter().is_hovered(),
                self.call_panel.splitter().is_dragging(),
                vp.scale,
            );
            if dividers_interactive {
                if self.resizing_left || self.hover_resize_left {
                    let alpha = if self.resizing_left { 0.85 } else { 0.55 };
                    list.rect(
                        snap_rect(
                            Rect::new(sidebar_rect.right() - 1.0, 0.0, 2.0, vp.height_dp()),
                            vp.scale,
                        ),
                        palette::ACCENT.with_alpha(alpha),
                    );
                }
                if members_rect.w > 0.0 && (self.resizing_right || self.hover_resize_right) {
                    let alpha = if self.resizing_right { 0.85 } else { 0.55 };
                    list.rect(
                        snap_rect(
                            Rect::new(members_rect.x - 1.0, 0.0, 2.0, vp.height_dp()),
                            vp.scale,
                        ),
                        palette::ACCENT.with_alpha(alpha),
                    );
                }
            } else {
                self.hover_resize_left = false;
                self.hover_resize_right = false;
            }

            {
                let mut rctx = RenderCtx {
                    list,
                    ts,
                    icons,
                    avatars: &mut self.avatar_textures,
                };
                self.chat_feed
                    .render_overlays(&mut rctx, &self.snapshot, vp);
                self.call_panel
                    .render_overlays(&mut rctx, &self.snapshot, vp);
                self.members_search
                    .render_modal(&mut rctx, &self.snapshot, vp);
            }
            self.screen_share_picker
                .render(list, ts, icons, &self.snapshot, vp);
            {
                let mut ctx = CallRenderCtx {
                    list,
                    ts,
                    icons,
                    video_frames: &self.video_frames,
                    video_textures: &mut self.video_textures,
                    avatars: &mut self.avatar_textures,
                };
                self.settings_modal.render(&mut ctx, &self.snapshot, vp);
            }
            {
                let mut rctx = RenderCtx {
                    list,
                    ts,
                    icons,
                    avatars: &mut self.avatar_textures,
                };
                self.call_panel
                    .render_incoming_overlay(&mut rctx, &self.snapshot, vp);
            }
            if let Some(incoming_cursor) =
                call_panel_incoming_cursor(&self.call_panel, &self.snapshot, self.pointer_pos)
            {
                self.set_cursor(incoming_cursor);
            } else if self.settings_modal.is_visible() {
                self.set_cursor(self.settings_modal.desired_cursor());
            } else if self.screen_share_picker.is_open() {
                self.set_cursor(self.screen_share_picker.desired_cursor(self.pointer_pos));
            } else if self.members_search.has_open_modal() {
                self.set_cursor(self.members_search.desired_modal_cursor(self.pointer_pos));
            } else if let Some(call_overlay_cursor) =
                call_panel_overlay_cursor(&self.call_panel, &self.snapshot, self.pointer_pos)
            {
                self.set_cursor(call_overlay_cursor);
            } else if self.chat_feed.has_blocking_overlay() {
                self.set_cursor(self.chat_feed.desired_overlay_cursor(self.pointer_pos));
            } else if self.call_panel.splitter().is_dragging()
                || self.call_panel.splitter().is_hovered()
            {
                self.set_cursor(UiCursor::NsResize);
            } else if self.resizing_left
                || self.resizing_right
                || self.hover_resize_left
                || self.hover_resize_right
            {
                self.set_cursor(UiCursor::EwResize);
            } else {
                self.set_cursor(self.sidebar.desired_cursor(self.pointer_pos));
                self.set_cursor(call_panel_top_cursor(
                    &self.call_panel,
                    &self.snapshot,
                    self.pointer_pos,
                ));
                self.set_cursor(self.chat_feed.desired_cursor(self.pointer_pos));
                self.set_cursor(self.members_search.desired_panel_cursor(self.pointer_pos));
            }
        }

        if UpdateModalState::is_visible(&self.snapshot.update) {
            self.update_modal
                .render(list, ts, icons, &self.snapshot.update, vp);
            self.desired_cursor = self
                .update_modal
                .desired_cursor(&self.snapshot.update, self.pointer_pos);
        }
    }
}

/// Collects the set of video slots that are currently active for `snapshot`.
pub fn active_video_slots(snapshot: &AppStateSnapshot) -> HashSet<VideoSlot> {
    let mut slots = HashSet::new();
    if snapshot.auth_phase != AuthPhase::Authenticated {
        return slots;
    }
    if snapshot.camera_preview_active {
        slots.insert(VideoSlot::LocalPreview);
    }
    if let Some(call) = snapshot.active_call.as_ref() {
        let me_id = snapshot.me.as_ref().map(|m| m.id);
        if call.camera_on {
            slots.insert(VideoSlot::LocalPreview);
        }
        if call.local_screen_share.is_some() {
            slots.insert(VideoSlot::LocalScreen);
        }
        for p in &call.participants {
            if p.state != CallParticipantState::Joined {
                continue;
            }
            if p.camera_on {
                if me_id == Some(p.user_id) {
                    slots.insert(VideoSlot::LocalPreview);
                } else {
                    slots.insert(VideoSlot::Remote(p.user_id));
                }
            }
            if p.screen_sharing {
                if me_id == Some(p.user_id) {
                    slots.insert(VideoSlot::LocalScreen);
                } else {
                    slots.insert(VideoSlot::RemoteScreen(p.user_id));
                }
            }
        }
    }
    slots
}

/// Returns `true` when `key` matches a serialized hotkey binding such as `"KeyV"` or `"Space"`.
pub fn key_matches_binding(key: KeyCode, binding: &str) -> bool {
    let trimmed = binding.trim();
    if trimmed.is_empty() {
        return false;
    }
    match key {
        KeyCode::V => trimmed.eq_ignore_ascii_case("KeyV") || trimmed.eq_ignore_ascii_case("V"),
        KeyCode::M => trimmed.eq_ignore_ascii_case("KeyM") || trimmed.eq_ignore_ascii_case("M"),
        KeyCode::A => trimmed.eq_ignore_ascii_case("KeyA") || trimmed.eq_ignore_ascii_case("A"),
        KeyCode::C => trimmed.eq_ignore_ascii_case("KeyC") || trimmed.eq_ignore_ascii_case("C"),
        KeyCode::X => trimmed.eq_ignore_ascii_case("KeyX") || trimmed.eq_ignore_ascii_case("X"),
        KeyCode::Space => trimmed.eq_ignore_ascii_case("Space") || trimmed == " ",
        KeyCode::Other(code) => {
            if let Some(inner) = trimmed
                .strip_prefix("Key(")
                .and_then(|s| s.strip_suffix(')'))
            {
                inner.parse::<u32>().ok() == Some(code)
            } else {
                trimmed.parse::<u32>().ok() == Some(code)
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rudis_core::ui_contract::IncomingCallState;

    #[test]
    fn incoming_dm_call_renders_above_members_search_and_matches_hit_test() {
        let chat_id = Uuid::new_v4();
        let call_id = Uuid::new_v4();
        let caller_id = Uuid::new_v4();
        let mut app = UiApp::new();
        let snapshot = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            selected_chat_id: Some(chat_id),
            incoming_call: Some(IncomingCallState {
                call_id,
                chat_id,
                caller_id,
                caller_name: "Алиса".to_string(),
                with_video: false,
                received_at: chrono::Utc::now(),
            }),
            ..AppStateSnapshot::default()
        };
        app.apply_snapshot(snapshot);
        app.members_search.open_search();
        assert!(app.members_search.has_open_modal());

        let vp = Viewport::new(1280, 720, 1.0);
        let mut list = DrawList::new();
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(1.0);
        app.render(&mut list, &mut ts, &mut icons, vp);

        let decline_r = app.call_panel.incoming_layout().decline_rect;
        let cx = decline_r.x + decline_r.w * 0.5;
        let cy = decline_r.y + decline_r.h * 0.5;

        // Cursor over incoming call card beats members_search modal.
        let _ = app.handle_event(UiInputEvent::MouseMove { x_dp: cx, y_dp: cy });
        app.render(&mut list, &mut ts, &mut icons, vp);
        assert_eq!(app.desired_cursor(), UiCursor::Pointer);

        // Clicking decline on the visible incoming call card emits DeclineCall.
        let press_actions = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: cx,
            y_dp: cy,
            modifiers: Modifiers::default(),
        });
        let release_actions = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp: cx,
            y_dp: cy,
            modifiers: Modifiers::default(),
        });
        let all_actions: Vec<UiAction> = press_actions.into_iter().chain(release_actions).collect();
        assert!(
            all_actions
                .iter()
                .any(|a| matches!(a, UiAction::Core(CoreCommand::DeclineCall { call_id: id }) if *id == call_id)),
            "clicking incoming call card over members_search must emit DeclineCall, got {all_actions:?}"
        );

        // When settings_modal is open, incoming_call renders above it and Accept immediately
        // accepts the call without closing Settings.
        app.settings_modal
            .open_on_tab(SettingsTab::Profile, &app.snapshot);
        assert!(app.settings_modal.is_open());

        let accept_r = app.call_panel.incoming_layout().accept_audio_rect;
        let ax = accept_r.x + accept_r.w * 0.5;
        let ay = accept_r.y + accept_r.h * 0.5;
        let _ = app.handle_event(UiInputEvent::MouseMove { x_dp: ax, y_dp: ay });
        app.render(&mut list, &mut ts, &mut icons, vp);
        assert_eq!(app.desired_cursor(), UiCursor::Pointer);

        let press_over_settings = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: ax,
            y_dp: ay,
            modifiers: Modifiers::default(),
        });
        let release_over_settings = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp: ax,
            y_dp: ay,
            modifiers: Modifiers::default(),
        });
        let settings_actions: Vec<UiAction> = press_over_settings
            .into_iter()
            .chain(release_over_settings)
            .collect();
        assert!(
            settings_actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::AcceptCall {
                    call_id: id,
                    with_video: false,
                }) if *id == call_id
            )),
            "clicking Accept on incoming call card while Settings is open must emit AcceptCall, got {settings_actions:?}"
        );
        assert!(
            app.settings_modal.is_open(),
            "clicking incoming call card must not close Settings modal"
        );

        // Same for screen_share_picker: Decline answers the call instead of closing the picker.
        let _ = app.settings_modal.close(&app.snapshot);
        app.screen_share_picker.open_start(&app.snapshot);
        assert!(app.screen_share_picker.is_open());
        let press_over_picker = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp: cx,
            y_dp: cy,
            modifiers: Modifiers::default(),
        });
        let release_over_picker = app.handle_event(UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp: cx,
            y_dp: cy,
            modifiers: Modifiers::default(),
        });
        let picker_actions: Vec<UiAction> = press_over_picker
            .into_iter()
            .chain(release_over_picker)
            .collect();
        assert!(
            picker_actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::DeclineCall { call_id: id }) if *id == call_id
            )),
            "clicking Decline on incoming call card while ScreenSharePicker is open must emit DeclineCall, got {picker_actions:?}"
        );
        assert!(
            app.screen_share_picker.is_open(),
            "clicking incoming call card must not close ScreenSharePicker"
        );
    }

    #[test]
    fn logout_and_account_switch_reset_sidebar_and_members_search_state() {
        let user_a = rudis_proto::UserDto {
            id: Uuid::new_v4(),
            username: Some("alice".to_string()),
            display_name: "Алиса".to_string(),
            kind: rudis_proto::UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            created_at: chrono::Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        };
        let user_b = rudis_proto::UserDto {
            id: Uuid::new_v4(),
            username: Some("bob".to_string()),
            display_name: "Боб".to_string(),
            kind: rudis_proto::UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            created_at: chrono::Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        };
        let chat_id = Uuid::new_v4();

        let mut app = UiApp::new();
        app.apply_snapshot(AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            me: Some(user_a.clone()),
            selected_chat_id: Some(chat_id),
            ..AppStateSnapshot::default()
        });

        let populate_session_state = |app: &mut UiApp| {
            app.sidebar.search_input.set_value("секретный чат");
            app.sidebar.search_input.set_focused(true);
            app.sidebar.scroll.set_bounds(100.0, 600.0, 1.0);
            app.sidebar.scroll.set_offset_dp(140.0, 1.0);
            app.members_search.open_search();
            app.members_search.search_input.set_value("секрет");
            app.members_search.title_input.set_value("Черновик группы");
            app.members_search.user_filter_input.set_value("боб");
            app.members_search.selected_member_ids.insert(user_b.id);
        };

        let assert_session_cleared = |app: &UiApp| {
            assert!(app.sidebar.search_input.value().is_empty());
            assert!(!app.sidebar.search_input.is_focused());
            assert_eq!(app.sidebar.scroll.offset_dp(1.0), 0.0);
            assert_eq!(app.members_search.modal, ActiveModal::None);
            assert!(!app.members_search.has_open_modal());
            assert!(app.members_search.search_input.value().is_empty());
            assert!(!app.members_search.search_input.is_focused());
            assert!(app.members_search.title_input.value().is_empty());
            assert!(app.members_search.user_filter_input.value().is_empty());
            assert!(app.members_search.selected_member_ids.is_empty());
        };

        // Logout clears sidebar filter/scroll and members_search state.
        populate_session_state(&mut app);
        app.apply_snapshot(AppStateSnapshot {
            auth_phase: AuthPhase::LoggedOut,
            ..AppStateSnapshot::default()
        });
        assert_session_cleared(&app);

        // Direct account switch (User A -> User B) also clears both.
        app.apply_snapshot(AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            me: Some(user_a),
            selected_chat_id: Some(chat_id),
            ..AppStateSnapshot::default()
        });
        populate_session_state(&mut app);
        app.apply_snapshot(AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            me: Some(user_b),
            selected_chat_id: Some(chat_id),
            ..AppStateSnapshot::default()
        });
        assert_session_cleared(&app);
    }
}
