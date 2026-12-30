//! Platform-independent UI state, layout, widgets, and rendering for Rudis.
//!
//! `rudis-ui` consumes [`AppStateSnapshot`] from `rudis-core`, translates
//! [`UiInputEvent`] into [`UiAction`], and records drawing commands into
//! [`rudis_draw::DrawList`] using [`rudis_text`]. It has zero dependencies on
//! windowing, OpenGL, LiveKit, disk I/O, or networking.

pub mod auth_screen;
pub mod chat_feed;
pub mod chat_overlays;
pub mod members_search;
pub mod sidebar;
pub mod widgets;

use std::collections::HashMap;
use std::sync::Arc;

use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase, CoreCommand};
use rudis_draw::{DrawList, Rect, palette};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

pub use auth_screen::{AuthScreenLayout, AuthScreenState, AuthTab};
pub use chat_feed::{
    ChatFeedLayout, ChatFeedOutcome, ChatFeedState, EmojiPickerTarget, HoverActionHit,
    HoverActionKind, InlineToken, MessageBlock, VENDORED_EMOJIS, can_delete_message,
    can_edit_message, is_safe_http_url, parse_message_blocks,
};
pub use members_search::{
    ActiveModal, MEMBERS_PANEL_WIDTH_DP, MemberRowAction, MembersPanelLayout, MembersSearchState,
    ModalLayout, can_kick_member, can_leave_group, can_manage_group,
};
pub use sidebar::{SIDEBAR_WIDTH_DP, SidebarLayout, SidebarOutcome, SidebarState};
pub use widgets::{
    Button, ButtonState, ButtonStyle, ScrollArea, TextInput, TextInputGeometry, TextInputOutcome,
    draw_button, draw_card, draw_card_with_fill, rect_contains, round_px, safe_scale, snap_dp,
    snap_rect,
};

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

/// Decoded RGBA8 video frame delivered to the UI for a call participant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiVideoFrame {
    pub user_id: Uuid,
    pub width: u32,
    pub height: u32,
    pub rgba: Arc<[u8]>,
}

/// Pointer button identifier.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseButtonKind {
    Left,
    Right,
    Middle,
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
    V,
    X,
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
    },
    KeyUp {
        key: KeyCode,
        modifiers: Modifiers,
    },
    Text(String),
    ImePreedit {
        text: String,
        cursor: Option<(usize, usize)>,
    },
    ImeCommit(String),
    ClipboardText(String),
    FilePicked {
        mode: FilePickMode,
        filename: String,
        mime_type: String,
        bytes: Vec<u8>,
    },
    FocusChanged(bool),
}

/// Closed set of side-effect actions emitted by [`UiApp::handle_event`].
#[derive(Clone, Debug, PartialEq)]
pub enum UiAction {
    Core(CoreCommand),
    CopyToClipboard(String),
    RequestPaste,
    PickFile {
        mode: FilePickMode,
    },
    SaveFile {
        suggested_name: String,
        attachment_id: Uuid,
    },
    OpenUrl(String),
    MinimizeToTray,
    Quit,
}

/// Top-level UI state machine and renderer.
pub struct UiApp {
    snapshot: AppStateSnapshot,
    auth: AuthScreenState,
    sidebar: SidebarState,
    chat_feed: ChatFeedState,
    members_search: MembersSearchState,
    video_frames: HashMap<Uuid, UiVideoFrame>,
    viewport: Viewport,
    window_focused: bool,
    scratch_text: TextSystem,
}

impl Default for UiApp {
    fn default() -> Self {
        Self::new()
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
            video_frames: HashMap::new(),
            viewport: Viewport::new(1280, 720, 1.0),
            window_focused: true,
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

    pub fn video_frame(&self, user_id: &Uuid) -> Option<&UiVideoFrame> {
        self.video_frames.get(user_id)
    }

    pub fn window_focused(&self) -> bool {
        self.window_focused
    }

    /// Replaces the current core state snapshot and updates screen sub-states.
    pub fn apply_snapshot(&mut self, snapshot: AppStateSnapshot) {
        self.auth.sync_from_snapshot(&snapshot);
        self.chat_feed.sync_from_snapshot(&snapshot);
        self.snapshot = snapshot;
    }

    /// Updates the latest decoded RGBA video frame for a call participant.
    /// Frames with zero dimensions or mismatched byte lengths are ignored.
    pub fn update_video_frame(&mut self, frame: UiVideoFrame) {
        let Some(expected) = (frame.width as usize)
            .checked_mul(frame.height as usize)
            .and_then(|px| px.checked_mul(4))
        else {
            return;
        };
        if frame.width == 0 || frame.height == 0 || frame.rgba.len() != expected {
            return;
        }
        self.video_frames.insert(frame.user_id, frame);
    }

    /// Processes a single UI input event and returns any resulting [`UiAction`]s.
    pub fn handle_event(&mut self, event: UiInputEvent) -> Vec<UiAction> {
        let mut actions = Vec::new();
        if let UiInputEvent::FocusChanged(focused) = event {
            self.window_focused = focused;
            actions.push(UiAction::Core(CoreCommand::SetWindowFocused(focused)));
        }

        if self.snapshot.auth_phase != AuthPhase::Authenticated {
            let auth_actions = self.auth.handle_event(
                &event,
                &self.snapshot,
                &mut self.scratch_text,
                self.viewport,
            );
            actions.extend(auth_actions);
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
            if consumed {
                return actions;
            }
        }

        let (sidebar_rect, center_rect, members_rect) = self.authenticated_columns(self.viewport);

        if self.chat_feed.has_blocking_overlay() {
            let (feed_actions, _) = self.chat_feed.handle_event(
                &event,
                &self.snapshot,
                &mut self.scratch_text,
                center_rect,
                self.viewport,
            );
            actions.extend(feed_actions);
            return actions;
        }

        let (side_actions, side_outcome) = self.sidebar.handle_event(
            &event,
            &self.snapshot,
            &mut self.scratch_text,
            sidebar_rect,
            self.viewport.scale,
        );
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
            SidebarOutcome::OpenSettings | SidebarOutcome::None => {}
        }

        let (feed_actions, feed_outcome) = self.chat_feed.handle_event(
            &event,
            &self.snapshot,
            &mut self.scratch_text,
            center_rect,
            self.viewport,
        );
        actions.extend(feed_actions);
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
            ChatFeedOutcome::None => {}
        }

        let panel_actions = self.members_search.handle_panel_event(
            &event,
            &self.snapshot,
            members_rect,
            self.viewport.scale,
        );
        actions.extend(panel_actions);

        actions
    }

    fn authenticated_columns(&self, vp: Viewport) -> (Rect, Rect, Rect) {
        let vw = vp.width_dp();
        let vh = vp.height_dp();
        let sidebar_w = SIDEBAR_WIDTH_DP.min((vw * 0.35).max(180.0));
        let show_members = self.members_search.panel_open
            && vw >= 900.0
            && self.snapshot.selected_chat_id.is_some();
        let members_w = if show_members {
            MEMBERS_PANEL_WIDTH_DP
        } else {
            0.0
        };
        let center_w = (vw - sidebar_w - members_w).max(200.0);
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
        icons.set_scale(vp.scale);
        list.begin(vp.width_px, vp.height_px, vp.scale, Some(palette::BG));
        ts.begin_frame(list);

        if self.snapshot.auth_phase != AuthPhase::Authenticated {
            self.auth.render(list, ts, icons, &self.snapshot, vp);
        } else {
            let (sidebar_rect, center_rect, members_rect) = self.authenticated_columns(vp);
            self.sidebar
                .render(list, ts, icons, &self.snapshot, sidebar_rect, vp.scale);
            self.chat_feed
                .render(list, ts, icons, &self.snapshot, center_rect, vp);
            self.members_search.render_panel(
                list,
                ts,
                icons,
                &self.snapshot,
                members_rect,
                vp.scale,
            );
            self.chat_feed
                .render_overlays(list, ts, icons, &self.snapshot, vp);
            self.members_search
                .render_modal(list, ts, icons, &self.snapshot, vp);
        }
    }
}

/// Records the Stage 0 Rudis welcome card into `list` using `rudis-ui` widgets
/// and pixel-snapped baselines.
pub fn draw_welcome_card(
    width: u32,
    height: u32,
    scale: f32,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    list: &mut DrawList,
) {
    let s = safe_scale(scale);
    icons.set_scale(s);
    list.begin(width, height, s, Some(palette::BG));
    ts.begin_frame(list);

    let view_w = width as f32 / s;
    let view_h = height as f32 / s;
    let card_w = 400.0f32.min((view_w - 32.0).max(160.0));
    let card_h = 200.0f32.min((view_h - 32.0).max(120.0));
    let cx = round_px((view_w - card_w) * 0.5, s) / s;
    let cy = round_px((view_h - card_h) * 0.5, s) / s;

    let card = snap_rect(Rect::new(cx, cy, card_w, card_h), s);
    draw_card(list, card, 16.0, s);

    let pad = 24.0;
    let badge = snap_rect(Rect::new(card.x + pad, card.y + pad, 40.0, 40.0), s);
    list.rounded_rect(badge, [12.0; 4], palette::ACCENT);
    ts.draw_icon(
        list,
        icons,
        Icon::Send,
        snap_rect(Rect::new(badge.x + 10.0, badge.y + 10.0, 20.0, 20.0), s),
        palette::TEXT,
    );

    let text_x = badge.right() + 14.0;
    let header_w = (card.right() - pad - text_x).max(60.0);
    let mut title = Paragraph::new(Wrap::Words);
    title.push("Rudis — Stage 0", TextStyle::sans_bold(20.0, palette::TEXT));
    title.layout(ts, header_w, s);
    ts.draw_paragraph(
        list,
        &title,
        round_px(text_x, s) / s,
        round_px(card.y + pad - 2.0, s) / s,
    );

    let mut subtitle = Paragraph::new(Wrap::Words);
    subtitle.push(
        "Чистый фундамент UI и графики",
        TextStyle::sans(13.0, palette::TEXT_SECONDARY),
    );
    subtitle.layout(ts, header_w, s);
    ts.draw_paragraph(
        list,
        &subtitle,
        round_px(text_x, s) / s,
        round_px(card.y + pad + 26.0, s) / s,
    );

    let body_w = (card.w - pad * 2.0).max(80.0);
    let mut body = Paragraph::new(Wrap::Words);
    body.push(
        "Привет, Rudis! Rendering rounded cards, Cyrillic & ASCII typography, and vector icons on OpenGL.",
        TextStyle::sans(13.5, palette::TEXT),
    );
    body.layout(ts, body_w, s);
    ts.draw_paragraph(
        list,
        &body,
        round_px(card.x + pad, s) / s,
        round_px(card.y + 84.0, s) / s,
    );

    let footer_y = card.bottom() - pad - 28.0;
    let pill = snap_rect(Rect::new(card.x + pad, footer_y, 188.0, 28.0), s);
    draw_card_with_fill(list, pill, 8.0, palette::CODE_BG, palette::BORDER, s);

    let mut tag = Paragraph::new(Wrap::Words);
    tag.push(
        "rudis-gl · GLES/Core",
        TextStyle::mono(11.5, palette::SYN_KEYWORD),
    );
    tag.layout(ts, pill.w - 16.0, s);
    let tag_y = round_px(footer_y + ((pill.h - tag.height_dp()) * 0.5).max(0.0), s) / s;
    ts.draw_paragraph(list, &tag, round_px(pill.x + 12.0, s) / s, tag_y);

    let footer_icons = [
        (Icon::Mic, palette::SUCCESS),
        (Icon::Video, palette::TEXT),
        (Icon::Settings, palette::TEXT_SECONDARY),
    ];
    let btn = 28.0;
    let gap = 8.0;
    let group_w = footer_icons.len() as f32 * btn + (footer_icons.len() - 1) as f32 * gap;
    let start_x = card.right() - pad - group_w;
    for (idx, (icon, color)) in footer_icons.into_iter().enumerate() {
        let bx = start_x + idx as f32 * (btn + gap);
        let box_rect = snap_rect(Rect::new(bx, footer_y, btn, btn), s);
        draw_card_with_fill(list, box_rect, 8.0, palette::CODE_BG, palette::BORDER, s);
        ts.draw_icon(
            list,
            icons,
            icon,
            snap_rect(Rect::new(box_rect.x + 6.0, box_rect.y + 6.0, 16.0, 16.0), s),
            color,
        );
    }
}
