//! Left sidebar panel: Rudis brand header, quick New DM / New Group buttons,
//! chat filter input, scrollable Groups and Direct Messages sections with
//! unread and active-call badges, active voice mini-bar, and bottom profile bar.

use chrono::{DateTime, Utc};
use rudis_core::ui_contract::{AppStateSnapshot, ChatSummaryView, CoreCommand, WsConnectionState};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::ChatKind;
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::avatar_cache::{RenderCtx, UserAvatarSpec, draw_user_avatar, resolve_dm_peer_avatar};
use crate::sidebar_voice::{self, VoiceRowHit, VoiceSectionArgs};
use crate::widgets::{
    ScrollArea, TextInput, TextInputOutcome, apply_pointer_cursor, apply_text_cursor,
    rect_contains, round_px, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, MouseButtonKind, UiAction, UiCursor, UiInputEvent};

/// Default logical width of the left sidebar column.
pub const SIDEBAR_WIDTH_DP: f32 = 290.0;

const HEADER_HEIGHT_DP: f32 = 52.0;
const SEARCH_ROW_HEIGHT_DP: f32 = 46.0;
const SECTION_HEADER_HEIGHT_DP: f32 = 26.0;
const CHAT_ROW_HEIGHT_DP: f32 = 56.0;
const MINI_CALL_BAR_HEIGHT_DP: f32 = 56.0;
/// Logical height of the bottom profile bar in the left sidebar.
pub const PROFILE_BAR_HEIGHT_DP: f32 = 52.0;

/// Side-effect outcomes emitted by [`SidebarState`] for the parent [`crate::UiApp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarOutcome {
    None,
    OpenNewDm,
    OpenNewGroup,
    OpenSettings,
    OpenProfile,
}

/// Interactive hit-boxes recorded during the last layout/render of [`SidebarState`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SidebarLayout {
    pub panel_rect: Rect,
    pub new_dm_rect: Rect,
    pub new_group_rect: Rect,
    pub search_rect: Rect,
    pub list_viewport_rect: Rect,
    pub chat_rows: Vec<(Uuid, Rect)>,
    pub voice_rows: Vec<VoiceRowHit>,
    pub mini_call_leave_rect: Option<Rect>,
    pub profile_rect: Rect,
    pub mute_rect: Rect,
    pub deafen_rect: Rect,
    pub settings_rect: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SidebarButton {
    NewDm,
    NewGroup,
    LeaveCall,
    Profile,
    Mute,
    Deafen,
    Settings,
}

/// Local UI state for the left sidebar.
#[derive(Clone, Debug)]
pub struct SidebarState {
    pub search_input: TextInput,
    pub scroll: ScrollArea,
    hovered_chat: Option<Uuid>,
    hovered_voice_chat: Option<Uuid>,
    hovered_button: Option<SidebarButton>,
    pressed_button: Option<SidebarButton>,
    layout: SidebarLayout,
}

impl Default for SidebarState {
    fn default() -> Self {
        Self::new()
    }
}

impl SidebarState {
    pub fn new() -> Self {
        Self {
            search_input: TextInput::single_line("Поиск чатов...").with_font_size(13.0),
            scroll: ScrollArea::new(),
            hovered_chat: None,
            hovered_voice_chat: None,
            hovered_button: None,
            pressed_button: None,
            layout: SidebarLayout::default(),
        }
    }

    /// Clears session-bound sidebar filter, scroll, and pointer interaction state.
    pub fn reset_session(&mut self) {
        self.search_input.set_value("");
        self.search_input.set_focused(false);
        self.scroll = ScrollArea::new();
        self.hovered_chat = None;
        self.hovered_voice_chat = None;
        self.hovered_button = None;
        self.pressed_button = None;
        self.layout = SidebarLayout::default();
    }

    pub fn desired_cursor(&self, pointer: Option<(f32, f32)>) -> UiCursor {
        if self.scroll.is_hovered() || self.scroll.is_dragging() {
            return UiCursor::Pointer;
        }
        let mut cursor = UiCursor::Default;
        apply_text_cursor(self.layout.search_rect, pointer, &mut cursor);
        for rect in [
            self.layout.new_dm_rect,
            self.layout.new_group_rect,
            self.layout.mute_rect,
            self.layout.deafen_rect,
            self.layout.settings_rect,
        ] {
            apply_pointer_cursor(rect, pointer, false, &mut cursor);
        }
        if self.layout.profile_rect.w > 0.0 {
            apply_pointer_cursor(self.layout.profile_rect, pointer, false, &mut cursor);
        }
        if let Some(leave_rect) = self.layout.mini_call_leave_rect {
            apply_pointer_cursor(leave_rect, pointer, false, &mut cursor);
        }
        if pointer.is_some_and(|(x, y)| rect_contains(self.layout.list_viewport_rect, x, y)) {
            for hit in &self.layout.voice_rows {
                apply_pointer_cursor(hit.rect, pointer, false, &mut cursor);
            }
            for (_, row) in &self.layout.chat_rows {
                apply_pointer_cursor(*row, pointer, false, &mut cursor);
            }
        }
        cursor
    }

    pub fn layout(&self) -> &SidebarLayout {
        &self.layout
    }

    pub(crate) fn blur_search(&mut self) {
        self.search_input.set_focused(false);
    }

    pub fn filtered_chats<'a>(&self, snapshot: &'a AppStateSnapshot) -> Vec<&'a ChatSummaryView> {
        let query = self.search_input.value().trim().to_lowercase();
        snapshot
            .chats
            .iter()
            .filter(|chat| {
                if query.is_empty() {
                    return true;
                }
                if chat.title.to_lowercase().contains(&query) {
                    return true;
                }
                chat.last_message_preview
                    .as_deref()
                    .is_some_and(|p| p.to_lowercase().contains(&query))
            })
            .collect()
    }

    /// Computes hit-test rectangles for `panel_rect` without issuing draw commands.
    pub fn compute_layout(
        &mut self,
        snapshot: &AppStateSnapshot,
        panel_rect: Rect,
        scale: f32,
    ) -> &SidebarLayout {
        let s = safe_scale(scale);
        let panel = snap_rect(panel_rect, s);
        let pad = 12.0;

        let btn_size = 28.0;
        let btn_y = snap_dp(panel.y + (HEADER_HEIGHT_DP - btn_size) * 0.5, s);
        let new_group_rect = snap_rect(
            Rect::new(panel.right() - pad - btn_size, btn_y, btn_size, btn_size),
            s,
        );
        let new_dm_rect = snap_rect(
            Rect::new(new_group_rect.x - 6.0 - btn_size, btn_y, btn_size, btn_size),
            s,
        );

        let search_y = snap_dp(panel.y + HEADER_HEIGHT_DP + 4.0, s);
        let search_rect = snap_rect(
            Rect::new(
                panel.x + pad,
                search_y,
                (panel.w - pad * 2.0).max(40.0),
                34.0,
            ),
            s,
        );

        let profile_y = snap_dp(panel.bottom() - PROFILE_BAR_HEIGHT_DP, s);
        let mini_call_h = if snapshot.active_call.is_some() {
            MINI_CALL_BAR_HEIGHT_DP
        } else {
            0.0
        };
        let list_top = snap_dp(panel.y + HEADER_HEIGHT_DP + SEARCH_ROW_HEIGHT_DP, s);
        let list_bottom = snap_dp(profile_y - mini_call_h, s);
        let list_viewport_rect = snap_rect(
            Rect::new(
                panel.x,
                list_top,
                panel.w,
                (list_bottom - list_top).max(0.0),
            ),
            s,
        );

        let filtered = self.filtered_chats(snapshot);
        let groups: Vec<&ChatSummaryView> = filtered
            .iter()
            .copied()
            .filter(|c| c.kind == ChatKind::Group)
            .collect();
        let dms: Vec<&ChatSummaryView> = filtered
            .iter()
            .copied()
            .filter(|c| c.kind == ChatKind::Dm)
            .collect();

        let mut content_h = 4.0;
        if !groups.is_empty() {
            content_h += SECTION_HEADER_HEIGHT_DP
                + groups
                    .iter()
                    .map(|c| {
                        CHAT_ROW_HEIGHT_DP + sidebar_voice::voice_section_height(snapshot, c.id)
                    })
                    .sum::<f32>()
                + 6.0;
        }
        if !dms.is_empty() {
            content_h += SECTION_HEADER_HEIGHT_DP
                + dms
                    .iter()
                    .map(|c| {
                        CHAT_ROW_HEIGHT_DP + sidebar_voice::voice_section_height(snapshot, c.id)
                    })
                    .sum::<f32>()
                + 6.0;
        }
        self.scroll.set_bounds(list_viewport_rect.h, content_h, s);
        let scroll_off = self.scroll.offset_dp(s);

        let mut chat_rows = Vec::with_capacity(groups.len() + dms.len());
        let mut voice_rows = Vec::new();
        let mut cy = list_viewport_rect.y + 4.0 - scroll_off;
        if !groups.is_empty() {
            cy += SECTION_HEADER_HEIGHT_DP;
            for chat in &groups {
                let row = snap_rect(
                    Rect::new(
                        panel.x + 8.0,
                        cy,
                        (panel.w - 16.0).max(40.0),
                        CHAT_ROW_HEIGHT_DP - 4.0,
                    ),
                    s,
                );
                if row.bottom() >= list_viewport_rect.y && row.y <= list_viewport_rect.bottom() {
                    chat_rows.push((chat.id, row));
                }
                cy += CHAT_ROW_HEIGHT_DP;
                cy += sidebar_voice::collect_voice_hits(
                    snapshot,
                    VoiceSectionArgs {
                        chat_id: chat.id,
                        container_x: panel.x,
                        container_w: panel.w,
                        start_y: cy,
                        viewport: list_viewport_rect,
                        scale: s,
                    },
                    &mut voice_rows,
                );
            }
            cy += 6.0;
        }
        if !dms.is_empty() {
            cy += SECTION_HEADER_HEIGHT_DP;
            for chat in &dms {
                let row = snap_rect(
                    Rect::new(
                        panel.x + 8.0,
                        cy,
                        (panel.w - 16.0).max(40.0),
                        CHAT_ROW_HEIGHT_DP - 4.0,
                    ),
                    s,
                );
                if row.bottom() >= list_viewport_rect.y && row.y <= list_viewport_rect.bottom() {
                    chat_rows.push((chat.id, row));
                }
                cy += CHAT_ROW_HEIGHT_DP;
                cy += sidebar_voice::collect_voice_hits(
                    snapshot,
                    VoiceSectionArgs {
                        chat_id: chat.id,
                        container_x: panel.x,
                        container_w: panel.w,
                        start_y: cy,
                        viewport: list_viewport_rect,
                        scale: s,
                    },
                    &mut voice_rows,
                );
            }
        }

        let mini_call_leave_rect = snapshot.active_call.as_ref().map(|_| {
            let bar_y = snap_dp(profile_y - MINI_CALL_BAR_HEIGHT_DP, s);
            snap_rect(
                Rect::new(
                    panel.right() - pad - 30.0,
                    bar_y + (MINI_CALL_BAR_HEIGHT_DP - 30.0) * 0.5,
                    30.0,
                    30.0,
                ),
                s,
            )
        });

        let profile_pad = 10.0;
        let pbtn = 30.0;
        let pbtn_gap = 3.0;
        let pbtn_y = snap_dp(profile_y + (PROFILE_BAR_HEIGHT_DP - pbtn) * 0.5, s);
        let settings_rect = snap_rect(
            Rect::new(panel.right() - profile_pad - pbtn, pbtn_y, pbtn, pbtn),
            s,
        );
        let deafen_rect = snap_rect(
            Rect::new(settings_rect.x - pbtn_gap - pbtn, pbtn_y, pbtn, pbtn),
            s,
        );
        let mute_rect = snap_rect(
            Rect::new(deafen_rect.x - pbtn_gap - pbtn, pbtn_y, pbtn, pbtn),
            s,
        );
        let profile_w = (mute_rect.x - 4.0 - (panel.x + 6.0)).max(0.0);
        let profile_rect = snap_rect(
            Rect::new(
                panel.x + 6.0,
                profile_y + 5.0,
                profile_w,
                PROFILE_BAR_HEIGHT_DP - 10.0,
            ),
            s,
        );

        self.layout = SidebarLayout {
            panel_rect: panel,
            new_dm_rect,
            new_group_rect,
            search_rect,
            list_viewport_rect,
            chat_rows,
            voice_rows,
            mini_call_leave_rect,
            profile_rect,
            mute_rect,
            deafen_rect,
            settings_rect,
        };
        &self.layout
    }

    /// Handles pointer, scroll, and keyboard events targeting the sidebar.
    pub fn handle_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        ts: &mut TextSystem,
        panel_rect: Rect,
        scale: f32,
    ) -> (Vec<UiAction>, SidebarOutcome) {
        let s = safe_scale(scale);
        if self.layout.panel_rect.w <= 0.0 {
            self.compute_layout(snapshot, panel_rect, s);
        }
        let mut actions = Vec::new();
        let mut outcome = SidebarOutcome::None;

        match event {
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                if self
                    .scroll
                    .handle_mouse_move(*x_dp, *y_dp, self.layout.list_viewport_rect, s)
                {
                    self.hovered_button = None;
                    self.hovered_chat = None;
                    self.hovered_voice_chat = None;
                    self.compute_layout(snapshot, panel_rect, s);
                    return (actions, outcome);
                }
                self.hovered_button = self.hit_button(*x_dp, *y_dp);
                self.hovered_voice_chat =
                    if rect_contains(self.layout.list_viewport_rect, *x_dp, *y_dp) {
                        sidebar_voice::hit_test_voice(&self.layout.voice_rows, *x_dp, *y_dp)
                            .map(|hit| hit.chat_id)
                    } else {
                        None
                    };
                self.hovered_chat = if rect_contains(self.layout.list_viewport_rect, *x_dp, *y_dp) {
                    self.layout
                        .chat_rows
                        .iter()
                        .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
                        .map(|(id, _)| *id)
                } else {
                    None
                };
                self.search_input
                    .handle_event(event, self.layout.search_rect, ts, s);
            }
            UiInputEvent::Scroll {
                delta_y_dp,
                x_dp,
                y_dp,
                ..
            } => {
                if rect_contains(self.layout.list_viewport_rect, *x_dp, *y_dp) {
                    self.scroll.scroll_by(*delta_y_dp, s);
                    self.compute_layout(snapshot, panel_rect, s);
                }
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } => {
                if let Some(btn) = self.hit_button(*x_dp, *y_dp) {
                    self.search_input.set_focused(false);
                    self.pressed_button = Some(btn);
                    return (actions, outcome);
                }
                let input_out =
                    self.search_input
                        .handle_event(event, self.layout.search_rect, ts, s);
                if input_out != TextInputOutcome::Ignored {
                    return (actions, outcome);
                }
                if self
                    .scroll
                    .handle_mouse_down(*x_dp, *y_dp, self.layout.list_viewport_rect, s)
                {
                    self.compute_layout(snapshot, panel_rect, s);
                    return (actions, outcome);
                }
                if rect_contains(self.layout.list_viewport_rect, *x_dp, *y_dp) {
                    if let Some(hit) =
                        sidebar_voice::hit_test_voice(&self.layout.voice_rows, *x_dp, *y_dp)
                    {
                        actions.extend(sidebar_voice::actions_for_hit(hit));
                        return (actions, outcome);
                    }
                    if let Some((chat_id, _)) = self
                        .layout
                        .chat_rows
                        .iter()
                        .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
                    {
                        actions.push(UiAction::Core(CoreCommand::SelectChat {
                            chat_id: Some(*chat_id),
                        }));
                    }
                }
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                x_dp,
                y_dp,
                ..
            } => {
                if self.scroll.handle_mouse_up() {
                    return (actions, outcome);
                }
                let was = self.pressed_button.take();
                if let Some(btn) = was
                    && self.hit_button(*x_dp, *y_dp) == Some(btn)
                {
                    match btn {
                        SidebarButton::NewDm => outcome = SidebarOutcome::OpenNewDm,
                        SidebarButton::NewGroup => outcome = SidebarOutcome::OpenNewGroup,
                        SidebarButton::Settings => outcome = SidebarOutcome::OpenSettings,
                        SidebarButton::Profile => outcome = SidebarOutcome::OpenProfile,
                        SidebarButton::LeaveCall => {
                            actions.push(UiAction::Core(CoreCommand::LeaveCall));
                        }
                        SidebarButton::Mute => {
                            let next_muted = !snapshot.is_muted();
                            actions.push(UiAction::Core(CoreCommand::SetMuted(next_muted)));
                        }
                        SidebarButton::Deafen => {
                            let next_deafened = !snapshot.is_deafened();
                            actions.push(UiAction::Core(CoreCommand::SetDeafened(next_deafened)));
                        }
                    }
                    return (actions, outcome);
                }
                self.search_input
                    .handle_event(event, self.layout.search_rect, ts, s);
            }
            UiInputEvent::FocusChanged(false) => {
                self.scroll.handle_mouse_up();
                self.pressed_button = None;
                self.search_input
                    .handle_event(event, self.layout.search_rect, ts, s);
            }
            _ => {
                if self.search_input.is_focused() {
                    match self
                        .search_input
                        .handle_event(event, self.layout.search_rect, ts, s)
                    {
                        TextInputOutcome::CopyToClipboard(text) => {
                            actions.push(UiAction::CopyToClipboard(text));
                        }
                        TextInputOutcome::RequestPaste => {
                            actions.push(UiAction::RequestPaste {
                                allow_attachments: false,
                            });
                        }
                        TextInputOutcome::Changed => {
                            self.scroll.set_offset_dp(0.0, s);
                            self.compute_layout(snapshot, panel_rect, s);
                        }
                        _ => {}
                    }
                }
            }
        }

        (actions, outcome)
    }

    /// Renders the complete sidebar column into `ctx.list`.
    pub fn render(
        &mut self,
        ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        panel_rect: Rect,
        scale: f32,
    ) {
        let s = safe_scale(scale);
        self.compute_layout(snapshot, panel_rect, s);
        let layout = self.layout.clone();
        let panel = layout.panel_rect;

        // Sidebar background + right divider.
        ctx.list.rect(panel, Color::hex(0x232530));
        ctx.list.rect(
            snap_rect(Rect::new(panel.right() - 1.0, panel.y, 1.0, panel.h), s),
            palette::BORDER,
        );

        self.render_header(ctx.list, ctx.ts, ctx.icons, &layout, s);
        self.search_input
            .render(ctx.list, ctx.ts, layout.search_rect, s);
        self.render_chat_list(ctx, snapshot, &layout, s);

        if snapshot.active_call.is_some() {
            self.render_mini_call_bar(ctx.list, ctx.ts, ctx.icons, snapshot, &layout, s);
        }
        self.render_profile_bar(ctx, snapshot, &layout, s);
    }

    fn hit_button(&self, x_dp: f32, y_dp: f32) -> Option<SidebarButton> {
        if rect_contains(self.layout.new_dm_rect, x_dp, y_dp) {
            return Some(SidebarButton::NewDm);
        }
        if rect_contains(self.layout.new_group_rect, x_dp, y_dp) {
            return Some(SidebarButton::NewGroup);
        }
        if let Some(r) = self.layout.mini_call_leave_rect
            && rect_contains(r, x_dp, y_dp)
        {
            return Some(SidebarButton::LeaveCall);
        }
        if rect_contains(self.layout.mute_rect, x_dp, y_dp) {
            return Some(SidebarButton::Mute);
        }
        if rect_contains(self.layout.deafen_rect, x_dp, y_dp) {
            return Some(SidebarButton::Deafen);
        }
        if rect_contains(self.layout.settings_rect, x_dp, y_dp) {
            return Some(SidebarButton::Settings);
        }
        if self.layout.profile_rect.w > 0.0 && rect_contains(self.layout.profile_rect, x_dp, y_dp) {
            return Some(SidebarButton::Profile);
        }
        None
    }

    fn render_header(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        layout: &SidebarLayout,
        s: f32,
    ) {
        let panel = layout.panel_rect;
        let badge = snap_rect(Rect::new(panel.x + 12.0, panel.y + 12.0, 28.0, 28.0), s);
        list.rounded_rect(badge, [8.0; 4], palette::ACCENT);

        let mut r_para = Paragraph::new(Wrap::Words);
        r_para.push("R", TextStyle::sans_bold(15.0, palette::TEXT));
        r_para.layout(ts, 28.0, s);
        let rx = round_px(
            badge.x + (badge.w - r_para.max_line_width_px() / s) * 0.5,
            s,
        ) / s;
        let ry = round_px(badge.y + (badge.h - r_para.height_px() as f32 / s) * 0.5, s) / s;
        ts.draw_paragraph(list, &r_para, rx, ry);

        let mut title = Paragraph::new(Wrap::Words);
        title.push("Rudis", TextStyle::sans_bold(16.0, palette::TEXT));
        title.layout(ts, 120.0, s);
        let ty = round_px(
            panel.y + (HEADER_HEIGHT_DP - title.height_px() as f32 / s) * 0.5,
            s,
        ) / s;
        ts.draw_paragraph(list, &title, snap_dp(badge.right() + 10.0, s), ty);

        let dm_hovered = self.hovered_button == Some(SidebarButton::NewDm);
        draw_icon_pill(
            list,
            ts,
            icons,
            layout.new_dm_rect,
            Icon::Plus,
            IconPillStyle {
                hovered: dm_hovered,
                pressed: self.pressed_button == Some(SidebarButton::NewDm),
                color: if dm_hovered {
                    palette::TEXT
                } else {
                    palette::TEXT_SECONDARY
                },
            },
        );
        let grp_hovered = self.hovered_button == Some(SidebarButton::NewGroup);
        draw_icon_pill(
            list,
            ts,
            icons,
            layout.new_group_rect,
            Icon::Users,
            IconPillStyle {
                hovered: grp_hovered,
                pressed: self.pressed_button == Some(SidebarButton::NewGroup),
                color: if grp_hovered {
                    palette::TEXT
                } else {
                    palette::TEXT_SECONDARY
                },
            },
        );
    }

    fn render_chat_list(
        &self,
        ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        layout: &SidebarLayout,
        s: f32,
    ) {
        let vp = layout.list_viewport_rect;
        if vp.h <= 0.0 {
            return;
        }
        ctx.list.push_clip(vp);

        let filtered = self.filtered_chats(snapshot);
        let groups: Vec<&ChatSummaryView> = filtered
            .iter()
            .copied()
            .filter(|c| c.kind == ChatKind::Group)
            .collect();
        let dms: Vec<&ChatSummaryView> = filtered
            .iter()
            .copied()
            .filter(|c| c.kind == ChatKind::Dm)
            .collect();

        let mut cy = vp.y + 4.0 - self.scroll.offset_dp(s);

        if groups.is_empty() && dms.is_empty() {
            let mut empty = Paragraph::new(Wrap::Words);
            empty.push(
                "Чаты не найдены",
                TextStyle::sans(13.0, palette::TEXT_MUTED),
            );
            empty.layout(ctx.ts, (vp.w - 28.0).max(40.0), s);
            ctx.ts.draw_paragraph(
                ctx.list,
                &empty,
                snap_dp(vp.x + 14.0, s),
                snap_dp(cy + 12.0, s),
            );
        }

        if !groups.is_empty() {
            draw_section_header(ctx.list, ctx.ts, "ГРУППЫ", vp.x + 14.0, cy, vp.w - 28.0, s);
            cy += SECTION_HEADER_HEIGHT_DP;
            for chat in &groups {
                let row = snap_rect(
                    Rect::new(
                        vp.x + 8.0,
                        cy,
                        (vp.w - 16.0).max(40.0),
                        CHAT_ROW_HEIGHT_DP - 4.0,
                    ),
                    s,
                );
                if row.bottom() >= vp.y && row.y <= vp.bottom() {
                    self.render_chat_row(ctx, snapshot, chat, row);
                }
                cy += CHAT_ROW_HEIGHT_DP;
                cy += sidebar_voice::render_voice_section(
                    ctx.list,
                    ctx.ts,
                    ctx.icons,
                    snapshot,
                    VoiceSectionArgs {
                        chat_id: chat.id,
                        container_x: vp.x,
                        container_w: vp.w,
                        start_y: cy,
                        viewport: vp,
                        scale: s,
                    },
                    self.hovered_voice_chat == Some(chat.id),
                );
            }
            cy += 6.0;
        }

        if !dms.is_empty() {
            draw_section_header(
                ctx.list,
                ctx.ts,
                "ЛИЧНЫЕ СООБЩЕНИЯ",
                vp.x + 14.0,
                cy,
                vp.w - 28.0,
                s,
            );
            cy += SECTION_HEADER_HEIGHT_DP;
            for chat in &dms {
                let row = snap_rect(
                    Rect::new(
                        vp.x + 8.0,
                        cy,
                        (vp.w - 16.0).max(40.0),
                        CHAT_ROW_HEIGHT_DP - 4.0,
                    ),
                    s,
                );
                if row.bottom() >= vp.y && row.y <= vp.bottom() {
                    self.render_chat_row(ctx, snapshot, chat, row);
                }
                cy += CHAT_ROW_HEIGHT_DP;
                cy += sidebar_voice::render_voice_section(
                    ctx.list,
                    ctx.ts,
                    ctx.icons,
                    snapshot,
                    VoiceSectionArgs {
                        chat_id: chat.id,
                        container_x: vp.x,
                        container_w: vp.w,
                        start_y: cy,
                        viewport: vp,
                        scale: s,
                    },
                    self.hovered_voice_chat == Some(chat.id),
                );
            }
        }

        self.scroll.draw_scrollbar(ctx.list, vp, s);
        ctx.list.pop_clip();
    }

    fn render_chat_row(
        &self,
        ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        chat: &ChatSummaryView,
        row: Rect,
    ) {
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;
        let s = safe_scale(list.scale());
        let selected = snapshot.selected_chat_id == Some(chat.id);
        let hovered = self.hovered_chat == Some(chat.id);
        if selected {
            list.rounded_rect(row, [8.0; 4], palette::SURFACE);
        } else if hovered {
            list.rounded_rect(row, [8.0; 4], palette::SURFACE.with_alpha(0.55));
        }

        let av_size = 36.0;
        let av = snap_rect(
            Rect::new(
                row.x + 8.0,
                row.y + (row.h - av_size) * 0.5,
                av_size,
                av_size,
            ),
            s,
        );
        let is_group = chat.kind == ChatKind::Group;
        let (av_user_id, av_hash) = if is_group {
            (chat.id, None)
        } else {
            resolve_dm_peer_avatar(snapshot, chat)
        };
        draw_user_avatar(
            list,
            ts,
            ctx.avatars,
            snapshot,
            UserAvatarSpec {
                rect: av,
                display_name: &chat.title,
                user_id: av_user_id,
                avatar_hash: av_hash,
                is_group,
                scale: s,
            },
        );

        let peer_online = chat.kind == ChatKind::Dm
            && (chat.peer_online
                || chat
                    .peer_user_id
                    .is_some_and(|uid| snapshot.online_user_ids.contains(&uid)));
        if peer_online {
            let dot = snap_rect(Rect::new(av.right() - 9.0, av.bottom() - 9.0, 9.0, 9.0), s);
            list.rounded_rect(dot, [4.5; 4], palette::SUCCESS);
            list.rounded_rect_border(dot, [4.5; 4], 1.5, Color::hex(0x232530));
        }

        let text_x = snap_dp(av.right() + 10.0, s);
        let right_pad = 10.0;

        // Top line: title + time
        let time_str = chat
            .last_message_at
            .map(format_short_time)
            .unwrap_or_default();
        let time_w = if time_str.is_empty() {
            0.0
        } else {
            let mut tp = Paragraph::new(Wrap::Words);
            tp.push(&time_str, TextStyle::sans(11.0, palette::TEXT_MUTED).tnum());
            tp.layout(ts, 60.0, s);
            let tw = tp.max_line_width_px() / s;
            let tx = snap_dp(row.right() - right_pad - tw, s);
            ts.draw_paragraph(list, &tp, tx, snap_dp(row.y + 8.0, s));
            tw + 6.0
        };

        let title_max_w = (row.right() - right_pad - time_w - text_x).max(40.0);
        let mut title_p = Paragraph::new(Wrap::Words);
        title_p.push(
            &chat.title,
            TextStyle::sans_bold(13.5, palette::TEXT).ellipsis(),
        );
        title_p.layout(ts, title_max_w, s);
        ts.draw_paragraph(list, &title_p, text_x, snap_dp(row.y + 7.0, s));

        // Bottom line: preview + call badge / unread badge
        let mut right_cursor = row.right() - right_pad;

        if chat.unread_count > 0 {
            let label = if chat.unread_count > 99 {
                "99+".to_string()
            } else {
                chat.unread_count.to_string()
            };
            let mut bp = Paragraph::new(Wrap::Words);
            bp.push(&label, TextStyle::sans_bold(11.0, palette::TEXT).tnum());
            bp.layout(ts, 44.0, s);
            let bw = (bp.max_line_width_px() / s + 10.0).max(18.0);
            let bh = 18.0;
            let pill = snap_rect(Rect::new(right_cursor - bw, row.y + 27.0, bw, bh), s);
            list.rounded_rect(pill, [9.0; 4], palette::ACCENT);
            let bx = round_px(pill.x + (pill.w - bp.max_line_width_px() / s) * 0.5, s) / s;
            let by = round_px(pill.y + (pill.h - bp.height_px() as f32 / s) * 0.5, s) / s;
            ts.draw_paragraph(list, &bp, bx, by);
            right_cursor = pill.x - 6.0;
        }

        let active_call = snapshot.active_calls_by_chat.get(&chat.id);
        if chat.active_call_id.is_some() || active_call.is_some() {
            let count = active_call
                .map(sidebar_voice::joined_participant_count)
                .unwrap_or(0);
            let count_txt = if count > 0 {
                count.to_string()
            } else {
                String::new()
            };
            let mut cp = Paragraph::new(Wrap::Words);
            if !count_txt.is_empty() {
                cp.push(
                    &count_txt,
                    TextStyle::sans_bold(11.0, palette::SUCCESS).tnum(),
                );
                cp.layout(ts, 28.0, s);
            }
            let cw = if count_txt.is_empty() {
                0.0
            } else {
                cp.max_line_width_px() / s + 3.0
            };
            let icon_sz = 13.0;
            let total_w = icon_sz + cw;
            let ix = snap_dp(right_cursor - total_w, s);
            let iy = snap_dp(row.y + 29.0, s);
            ts.draw_icon(
                list,
                icons,
                Icon::Headphones,
                Rect::new(ix, iy, icon_sz, icon_sz),
                palette::SUCCESS,
            );
            if !count_txt.is_empty() {
                ts.draw_paragraph(
                    list,
                    &cp,
                    snap_dp(ix + icon_sz + 3.0, s),
                    snap_dp(row.y + 29.0, s),
                );
            }
            right_cursor = ix - 6.0;
        }

        let preview = chat
            .last_message_preview
            .as_deref()
            .unwrap_or("Нет сообщений");
        let preview_w = (right_cursor - text_x).max(30.0);
        let mut prev_p = Paragraph::new(Wrap::Chars);
        prev_p.push(
            preview,
            TextStyle::sans(12.0, palette::TEXT_MUTED).ellipsis(),
        );
        prev_p.layout(ts, preview_w, s);
        ts.draw_paragraph(list, &prev_p, text_x, snap_dp(row.y + 28.0, s));
    }

    fn render_mini_call_bar(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        layout: &SidebarLayout,
        s: f32,
    ) {
        let Some(call) = snapshot.active_call.as_ref() else {
            return;
        };
        let panel = layout.panel_rect;
        let bar_y = snap_dp(
            panel.bottom() - PROFILE_BAR_HEIGHT_DP - MINI_CALL_BAR_HEIGHT_DP,
            s,
        );
        let bar = snap_rect(
            Rect::new(
                panel.x + 8.0,
                bar_y + 4.0,
                (panel.w - 16.0).max(40.0),
                MINI_CALL_BAR_HEIGHT_DP - 8.0,
            ),
            s,
        );
        list.rounded_rect(bar, [8.0; 4], Color::hex(0x232F2B));
        list.rounded_rect_border(bar, [8.0; 4], 1.0, palette::SUCCESS.with_alpha(0.35));

        let status = if call.reconnecting {
            "Переподключение...".to_string()
        } else if let Some(rtt) = snapshot.connection_quality.rtt_ms {
            format!("Голос подключён · {rtt} ms")
        } else {
            "Голос подключён".to_string()
        };
        let text_w = (bar.w - 52.0).max(40.0);
        let mut sp = Paragraph::new(Wrap::Words);
        sp.push(
            &status,
            TextStyle::sans_bold(12.0, palette::SUCCESS).ellipsis(),
        );
        sp.layout(ts, text_w, s);
        ts.draw_paragraph(list, &sp, snap_dp(bar.x + 10.0, s), snap_dp(bar.y + 7.0, s));

        let chat_title = snapshot
            .chats
            .iter()
            .find(|c| c.id == call.chat_id)
            .map(|c| c.title.as_str())
            .unwrap_or("Звонок");
        let sub = if snapshot.connection_quality.transport.is_empty() {
            chat_title.to_string()
        } else {
            format!("{chat_title} · {}", snapshot.connection_quality.transport)
        };
        let mut sub_p = Paragraph::new(Wrap::Words);
        sub_p.push(&sub, TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis());
        sub_p.layout(ts, text_w, s);
        ts.draw_paragraph(
            list,
            &sub_p,
            snap_dp(bar.x + 10.0, s),
            snap_dp(bar.y + 24.0, s),
        );

        if let Some(leave_rect) = layout.mini_call_leave_rect {
            let fill = if self.pressed_button == Some(SidebarButton::LeaveCall) {
                Color::hex(0xB83C46)
            } else if self.hovered_button == Some(SidebarButton::LeaveCall) {
                Color::hex(0xDF535E)
            } else {
                Color::hex(0xC94751)
            };
            list.rounded_rect(leave_rect, [7.0; 4], fill);
            let icon_r = snap_rect(
                Rect::new(leave_rect.x + 7.0, leave_rect.y + 7.0, 16.0, 16.0),
                s,
            );
            ts.draw_icon(list, icons, Icon::PhoneOff, icon_r, palette::TEXT);
        }
    }

    fn render_profile_bar(
        &self,
        ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        layout: &SidebarLayout,
        s: f32,
    ) {
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;
        let panel = layout.panel_rect;
        let bar_y = snap_dp(panel.bottom() - PROFILE_BAR_HEIGHT_DP, s);
        list.rect(
            snap_rect(Rect::new(panel.x, bar_y, panel.w, 1.0), s),
            palette::BORDER,
        );

        let profile_hovered = self.hovered_button == Some(SidebarButton::Profile);
        let profile_pressed = self.pressed_button == Some(SidebarButton::Profile);
        if layout.profile_rect.w > 0.0 {
            if profile_pressed {
                list.rounded_rect(layout.profile_rect, [8.0; 4], palette::CODE_BG);
            } else if profile_hovered {
                list.rounded_rect(
                    layout.profile_rect,
                    [8.0; 4],
                    palette::SURFACE.with_alpha(0.65),
                );
            }
        }

        let me_name = snapshot
            .me
            .as_ref()
            .map(|u| u.display_name.as_str())
            .unwrap_or("Пользователь");
        let me_id = snapshot.me.as_ref().map(|u| u.id).unwrap_or_else(Uuid::nil);
        let me_avatar_hash = snapshot.me.as_ref().and_then(|u| u.avatar_hash.as_deref());

        let av = snap_rect(
            Rect::new(
                panel.x + 10.0,
                bar_y + (PROFILE_BAR_HEIGHT_DP - 32.0) * 0.5,
                32.0,
                32.0,
            ),
            s,
        );
        draw_user_avatar(
            list,
            ts,
            ctx.avatars,
            snapshot,
            UserAvatarSpec {
                rect: av,
                display_name: me_name,
                user_id: me_id,
                avatar_hash: me_avatar_hash,
                is_group: false,
                scale: s,
            },
        );

        let status_color = match snapshot.ws_state {
            WsConnectionState::Connected => palette::SUCCESS,
            WsConnectionState::Connecting | WsConnectionState::Reconnecting => palette::WARNING,
            WsConnectionState::Disconnected => palette::TEXT_MUTED,
        };
        let dot = snap_rect(Rect::new(av.right() - 9.0, av.bottom() - 9.0, 9.0, 9.0), s);
        list.rounded_rect(dot, [4.5; 4], status_color);

        let text_x = snap_dp(av.right() + 9.0, s);
        let text_w = (layout.mute_rect.x - 8.0 - text_x).max(0.0);
        if text_w >= 8.0 {
            let mut name_p = Paragraph::new(Wrap::Words);
            name_p.push(
                me_name,
                TextStyle::sans_bold(13.0, palette::TEXT).ellipsis(),
            );
            name_p.layout(ts, text_w, s);

            let status_label = match snapshot.ws_state {
                WsConnectionState::Connected => "В сети",
                WsConnectionState::Connecting => "Подключение...",
                WsConnectionState::Reconnecting => "Переподключение...",
                WsConnectionState::Disconnected => "Офлайн",
            };
            let mut st_p = Paragraph::new(Wrap::Words);
            st_p.push(
                status_label,
                TextStyle::sans(11.0, palette::TEXT_MUTED).ellipsis(),
            );
            st_p.layout(ts, text_w, s);

            let name_h = name_p.height_px() as f32 / s;
            let st_h = st_p.height_px() as f32 / s;
            let gap = 2.0;
            let block_h = name_h + gap + st_h;
            let name_y = snap_dp(bar_y + (PROFILE_BAR_HEIGHT_DP - block_h) * 0.5, s);
            let st_y = snap_dp(name_y + name_h + gap, s);

            ts.draw_paragraph(list, &name_p, text_x, name_y);
            ts.draw_paragraph(list, &st_p, text_x, st_y);
        }

        let muted = snapshot.is_muted();
        let deafened = snapshot.is_deafened();
        let mute_hovered = self.hovered_button == Some(SidebarButton::Mute);
        let mute_pressed = self.pressed_button == Some(SidebarButton::Mute);
        let deafen_hovered = self.hovered_button == Some(SidebarButton::Deafen);
        let deafen_pressed = self.pressed_button == Some(SidebarButton::Deafen);
        let settings_hovered = self.hovered_button == Some(SidebarButton::Settings);

        if muted {
            let bg = if mute_pressed {
                palette::ERROR.with_alpha(0.32)
            } else if mute_hovered {
                palette::ERROR.with_alpha(0.24)
            } else {
                palette::ERROR.with_alpha(0.16)
            };
            list.rounded_rect(layout.mute_rect, [7.0; 4], bg);
        }
        draw_icon_pill_sized(
            list,
            ts,
            icons,
            layout.mute_rect,
            if muted { Icon::MicOff } else { Icon::Mic },
            (17.0, 7.0),
            IconPillStyle {
                hovered: !muted && mute_hovered,
                pressed: !muted && mute_pressed,
                color: if muted {
                    palette::ERROR
                } else if mute_hovered {
                    palette::TEXT
                } else {
                    palette::TEXT_SECONDARY
                },
            },
        );
        if deafened {
            let bg = if deafen_pressed {
                palette::ERROR.with_alpha(0.32)
            } else if deafen_hovered {
                palette::ERROR.with_alpha(0.24)
            } else {
                palette::ERROR.with_alpha(0.16)
            };
            list.rounded_rect(layout.deafen_rect, [7.0; 4], bg);
        }
        draw_icon_pill_sized(
            list,
            ts,
            icons,
            layout.deafen_rect,
            if deafened {
                Icon::HeadphonesOff
            } else {
                Icon::Headphones
            },
            (17.0, 7.0),
            IconPillStyle {
                hovered: !deafened && deafen_hovered,
                pressed: !deafened && deafen_pressed,
                color: if deafened {
                    palette::ERROR
                } else if deafen_hovered {
                    palette::TEXT
                } else {
                    palette::TEXT_SECONDARY
                },
            },
        );
        draw_icon_pill_sized(
            list,
            ts,
            icons,
            layout.settings_rect,
            Icon::Settings,
            (17.0, 7.0),
            IconPillStyle {
                hovered: settings_hovered,
                pressed: self.pressed_button == Some(SidebarButton::Settings),
                color: if settings_hovered {
                    palette::TEXT
                } else {
                    palette::TEXT_SECONDARY
                },
            },
        );
    }
}

pub(crate) fn draw_section_header(
    list: &mut DrawList,
    ts: &mut TextSystem,
    label: &str,
    x: f32,
    y: f32,
    max_w: f32,
    s: f32,
) {
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        label,
        TextStyle::sans_bold(10.5, palette::TEXT_MUTED).letter_spacing(0.6),
    );
    p.layout(ts, max_w.max(40.0), s);
    ts.draw_paragraph(list, &p, snap_dp(x, s), snap_dp(y + 7.0, s));
}

pub(crate) fn avatar_color(id: Uuid) -> Color {
    const PALETTE: [u32; 6] = [0x595285, 0x3D6A70, 0x4E6A96, 0x8C5D3B, 0x7A4766, 0x4E7254];
    let idx = (id.as_bytes()[0] as usize) % PALETTE.len();
    Color::hex(PALETTE[idx])
}

pub(crate) fn initials_for(name: &str) -> String {
    let mut chars = Vec::new();
    for part in name.split_whitespace() {
        if let Some(ch) = part.chars().next() {
            chars.push(ch);
            if chars.len() == 2 {
                break;
            }
        }
    }
    if chars.len() < 2 {
        chars.clear();
        for ch in name.chars().filter(|c| !c.is_whitespace()).take(2) {
            chars.push(ch);
        }
    }
    if chars.is_empty() {
        return "?".to_string();
    }
    chars.into_iter().flat_map(|c| c.to_uppercase()).collect()
}

pub(crate) fn draw_avatar(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    name: &str,
    id: Uuid,
    is_group: bool,
    s: f32,
) {
    let r = snap_rect(rect, s);
    let radius = if is_group { 10.0 } else { r.w * 0.5 };
    list.rounded_rect(r, [radius; 4], avatar_color(id));

    let init = initials_for(name);
    let font_size = (r.h * 0.36).clamp(10.0, 15.0);
    let mut p = Paragraph::new(Wrap::Words);
    p.push(&init, TextStyle::sans_bold(font_size, palette::TEXT));
    p.layout(ts, r.w, s);
    let px = round_px(r.x + (r.w - p.max_line_width_px() / s) * 0.5, s) / s;
    let py = round_px(r.y + (r.h - p.height_px() as f32 / s) * 0.5, s) / s;
    ts.draw_paragraph(list, &p, px, py);
}

pub(crate) struct IconPillStyle {
    pub hovered: bool,
    pub pressed: bool,
    pub color: Color,
}

pub(crate) fn draw_icon_pill(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    rect: Rect,
    icon: Icon,
    style: IconPillStyle,
) {
    draw_icon_pill_sized(list, ts, icons, rect, icon, (16.0, 7.0), style);
}

pub(crate) fn draw_icon_pill_sized(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    rect: Rect,
    icon: Icon,
    (icon_size, radius): (f32, f32),
    style: IconPillStyle,
) {
    let s = safe_scale(list.scale());
    let r = snap_rect(rect, s);
    if style.pressed {
        list.rounded_rect(r, [radius; 4], palette::CODE_BG);
    } else if style.hovered {
        list.rounded_rect(r, [radius; 4], palette::SURFACE);
    }
    let icon_sz = icon_size.min(r.w - 6.0).max(12.0);
    let ir = snap_rect(
        Rect::new(
            r.x + (r.w - icon_sz) * 0.5,
            r.y + (r.h - icon_sz) * 0.5,
            icon_sz,
            icon_sz,
        ),
        s,
    );
    ts.draw_icon(list, icons, icon, ir, style.color);
}

pub(crate) fn format_short_time(dt: DateTime<Utc>) -> String {
    dt.format("%H:%M").to_string()
}

#[cfg(test)]
#[path = "sidebar_tests.rs"]
mod tests;
