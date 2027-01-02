//! Bottom sheet «Участники и поиск по чату» (`BottomSheetKind::ChatMembersAndSearch`).
//!
//! Features:
//! - Two tabs: `Участники` (member list, add member for groups, leave group) and
//!   `Поиск по чату` (layer-scoped `ImeFieldId::SheetChatSearch`, search results,
//!   tap result → `CoreCommand::JumpAroundSeq` and dismiss sheet).

use std::collections::{HashMap, HashSet};

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::ChatKind;
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::avatar_cache::{AvatarTextureCache, UserAvatarSpec, draw_user_avatar};
use crate::widgets::{round_px, snap_rect};

use super::chat_feed::{resolve_sender_name, truncate_single_line};
use super::{
    ChatSheetTab, ChatTapOutcome, MobileChatScreen, NODE_SHEET_ATTACH_FILE,
    NODE_SHEET_ATTACH_PHOTO, NODE_SHEET_BODY, NODE_SHEET_DYNAMIC_BASE, NODE_SHEET_LEAVE_CHAT,
    NODE_SHEET_SCRIM, NODE_SHEET_SEARCH_FIELD, NODE_SHEET_TAB_MEMBERS, NODE_SHEET_TAB_SEARCH,
    SheetHitAction,
};
use crate::mobile::gesture::GestureNodeId;
use crate::mobile::ime::{COMPOSER_MIN_HEIGHT_DP, ImeFieldId};
use crate::mobile::{MobileInsets, ShellEffect};

pub(super) struct SheetDrawArgs<'a> {
    pub(super) list: &'a mut DrawList,
    pub(super) text: &'a mut TextSystem,
    pub(super) avatars: &'a mut AvatarTextureCache,
    pub(super) snapshot: &'a AppStateSnapshot,
    pub(super) chat_id: Uuid,
    pub(super) ime_texts: &'a HashMap<ImeFieldId, String>,
    pub(super) focused: Option<ImeFieldId>,
    pub(super) native_ime_overlay: bool,
    pub(super) insets: MobileInsets,
    pub(super) vp: (f32, f32),
    pub(super) drag_dp: f32,
    pub(super) s: f32,
}

impl MobileChatScreen {
    pub(super) fn handle_sheet_tap(
        &mut self,
        node_id: GestureNodeId,
        chat_id: Uuid,
    ) -> ChatTapOutcome {
        let Some(action) = self
            .sheet_hits
            .iter()
            .find(|(id, _, _)| *id == node_id)
            .map(|(_, _, a)| a.clone())
        else {
            return ChatTapOutcome::default();
        };
        let mut out = ChatTapOutcome::default();
        match action {
            SheetHitAction::ScrimTap => out.dismiss_sheet_scrim = true,
            SheetHitAction::ConsumeSheetTap => {}
            SheetHitAction::SetTab(tab) => {
                self.sheet.tab = tab;
                if tab == ChatSheetTab::Search {
                    out.focus_field = Some(Some(ImeFieldId::SheetChatSearch));
                } else {
                    out.focus_field = Some(None);
                }
            }
            SheetHitAction::FocusSearch => {
                self.sheet.tab = ChatSheetTab::Search;
                out.focus_field = Some(Some(ImeFieldId::SheetChatSearch));
            }
            SheetHitAction::AddMember(user_id) => {
                out.commands
                    .push(CoreCommand::AddMember { chat_id, user_id });
            }
            SheetHitAction::LeaveChat => {
                out.commands.push(CoreCommand::LeaveChat { chat_id });
                out.close_sheet = true;
                out.clear_sheet_fields = true;
            }
            SheetHitAction::JumpToResult { seq } => {
                out.commands
                    .push(CoreCommand::JumpAroundSeq { chat_id, seq });
                out.close_sheet = true;
                out.clear_sheet_fields = true;
                out.focus_field = Some(None);
                self.pinned_to_bottom = false;
            }
            SheetHitAction::PickPhotoAttachment => {
                out.shell_effects.push(ShellEffect::OpenPhotoPicker);
                out.close_sheet = true;
            }
            SheetHitAction::PickFileAttachment => {
                out.shell_effects.push(ShellEffect::OpenFilePicker);
                out.close_sheet = true;
            }
        }
        out
    }

    pub(super) fn draw_attach_picker_sheet(
        &mut self,
        list: &mut DrawList,
        text: &mut TextSystem,
        insets: MobileInsets,
        vp: (f32, f32),
        drag_dp: f32,
        s: f32,
    ) {
        let (vw, vh) = vp;
        let full = Rect::new(0.0, 0.0, vw, vh);
        list.rounded_rect(full, [0.0; 4], Color::hex(0x000000).with_alpha(0.55));
        self.sheet_hits
            .push((NODE_SHEET_SCRIM, full, SheetHitAction::ScrimTap));

        let bot_dp = (insets.bottom_px.max(0) as f32 / s).round();
        let pad = 16.0;
        let btn_h = 48.0;
        let gap = 10.0;
        let sheet_h = (26.0 + 26.0 + 12.0 + btn_h + gap + btn_h + 16.0 + bot_dp)
            .min((vh - 48.0).max(160.0))
            .round();
        let sy = (vh - sheet_h + drag_dp.max(0.0)).max(32.0).round();
        let sr = snap_rect(Rect::new(0.0, sy, vw, (vh - sy).max(0.0)), s);
        self.layout.sheet_rect = Some(sr);
        list.rounded_rect(sr, [16.0, 16.0, 0.0, 0.0], palette::BG_PANEL);
        self.sheet_hits
            .push((NODE_SHEET_BODY, sr, SheetHitAction::ConsumeSheetTap));

        let handle = snap_rect(Rect::new((vw - 40.0) * 0.5, sy + 8.0, 40.0, 4.0), s);
        list.rounded_rect(handle, [2.0; 4], palette::BORDER);

        let iw = (vw - pad * 2.0).max(80.0);
        let title_r = snap_rect(Rect::new(pad, sy + 20.0, iw, 24.0), s);
        let mut title_p = Paragraph::new(Wrap::Words);
        title_p.push("Прикрепить", TextStyle::sans_bold(15.0, palette::TEXT));
        title_p.layout(text, title_r.w, s);
        let tx = round_px(title_r.x, s) / s;
        let ty = round_px(
            title_r.y + ((title_r.h - title_p.height_px() as f32 / s) * 0.5).max(0.0),
            s,
        ) / s;
        text.draw_paragraph(list, &title_p, tx, ty);

        let photo_y = (title_r.bottom() + 12.0).round();
        let photo_r = snap_rect(Rect::new(pad, photo_y, iw, btn_h), s);
        list.rounded_rect(photo_r, [12.0; 4], palette::BTN_NEUTRAL);
        list.rounded_rect_border(photo_r, [12.0; 4], 1.0, palette::BORDER);
        draw_left_text(
            list,
            text,
            Rect::new(
                photo_r.x + 16.0,
                photo_r.y,
                (photo_r.w - 32.0).max(40.0),
                photo_r.h,
            ),
            "Фото / видео",
            15.0,
            palette::TEXT,
            s,
        );
        self.layout.attach_sheet_photo_rect = Some(photo_r);
        self.sheet_hits.push((
            NODE_SHEET_ATTACH_PHOTO,
            photo_r,
            SheetHitAction::PickPhotoAttachment,
        ));

        let file_y = (photo_r.bottom() + gap).round();
        let file_r = snap_rect(Rect::new(pad, file_y, iw, btn_h), s);
        list.rounded_rect(file_r, [12.0; 4], palette::BTN_NEUTRAL);
        list.rounded_rect_border(file_r, [12.0; 4], 1.0, palette::BORDER);
        draw_left_text(
            list,
            text,
            Rect::new(
                file_r.x + 16.0,
                file_r.y,
                (file_r.w - 32.0).max(40.0),
                file_r.h,
            ),
            "Файл",
            15.0,
            palette::TEXT,
            s,
        );
        self.layout.attach_sheet_file_rect = Some(file_r);
        self.sheet_hits.push((
            NODE_SHEET_ATTACH_FILE,
            file_r,
            SheetHitAction::PickFileAttachment,
        ));
    }

    pub(super) fn draw_members_search_sheet(&mut self, args: SheetDrawArgs<'_>) {
        let (vw, vh) = args.vp;
        let s = args.s;
        let full = Rect::new(0.0, 0.0, vw, vh);
        args.list
            .rounded_rect(full, [0.0; 4], Color::hex(0x000000).with_alpha(0.55));
        self.sheet_hits
            .push((NODE_SHEET_SCRIM, full, SheetHitAction::ScrimTap));

        let max_h = (vh - 48.0).max(0.0);
        let min_h = 320.0_f32.min(max_h);
        let sheet_h = (vh * 0.72).clamp(min_h, max_h).round();
        let ime_dp = (args.insets.ime_px.max(0) as f32 / s).round();
        let sy = (vh - sheet_h - ime_dp * 0.4 + args.drag_dp.max(0.0))
            .max(32.0)
            .round();
        let sr = snap_rect(Rect::new(0.0, sy, vw, vh - sy), s);
        self.layout.sheet_rect = Some(sr);
        args.list
            .rounded_rect(sr, [16.0, 16.0, 0.0, 0.0], palette::BG_PANEL);
        args.list
            .rounded_rect_border(sr, [16.0, 16.0, 0.0, 0.0], 1.0, palette::BORDER);
        self.sheet_hits
            .push((NODE_SHEET_BODY, sr, SheetHitAction::ConsumeSheetTap));

        let handle = snap_rect(Rect::new((vw - 36.0) * 0.5, sy + 10.0, 36.0, 4.0), s);
        args.list
            .rounded_rect(handle, [2.0; 4], palette::TEXT_MUTED);

        let pad = 16.0;
        let iw = (vw - 32.0).max(160.0);
        let tab_y = (sy + 24.0).round();
        let half_w = ((iw - 8.0) * 0.5).round();
        let mem_r = snap_rect(Rect::new(pad, tab_y, half_w, 36.0), s);
        let srch_r = snap_rect(Rect::new(mem_r.right() + 8.0, tab_y, half_w, 36.0), s);

        for (tab, label, rect, node) in [
            (
                ChatSheetTab::Members,
                "Участники",
                mem_r,
                NODE_SHEET_TAB_MEMBERS,
            ),
            (
                ChatSheetTab::Search,
                "Поиск по чату",
                srch_r,
                NODE_SHEET_TAB_SEARCH,
            ),
        ] {
            let active = self.sheet.tab == tab;
            let bg = if active {
                palette::ACCENT
            } else {
                palette::BTN_NEUTRAL
            };
            args.list.rounded_rect(rect, [10.0; 4], bg);
            draw_centered_text(args.list, args.text, rect, label, 13.5, palette::TEXT, s);
            self.sheet_hits
                .push((node, rect, SheetHitAction::SetTab(tab)));
        }
        self.layout.sheet_tab_members_rect = Some(mem_r);
        self.layout.sheet_tab_search_rect = Some(srch_r);

        let mut cy = (mem_r.bottom() + 12.0).round();
        let bot_limit = (vh - (args.insets.bottom_px.max(0) as f32 / s).round() - 16.0).round();

        match self.sheet.tab {
            ChatSheetTab::Search => {
                let query = args
                    .ime_texts
                    .get(&ImeFieldId::SheetChatSearch)
                    .map(String::as_str)
                    .unwrap_or("");
                let sq = snap_rect(Rect::new(pad, cy, iw, COMPOSER_MIN_HEIGHT_DP), s);
                draw_input_box(
                    args.list,
                    args.text,
                    ChatSheetInputArgs {
                        rect: sq,
                        value: query,
                        placeholder: "Поиск по чату...",
                        focused: args.focused == Some(ImeFieldId::SheetChatSearch),
                        native_ime_overlay: args.native_ime_overlay,
                        scale: s,
                    },
                );
                self.layout.sheet_search_rect = Some(sq);
                self.sheet_hits
                    .push((NODE_SHEET_SEARCH_FIELD, sq, SheetHitAction::FocusSearch));
                cy = (sq.bottom() + 10.0).round();

                let mut next_node = NODE_SHEET_DYNAMIC_BASE;
                for msg in &args.snapshot.search_results {
                    if msg.chat_id != args.chat_id || cy + 52.0 > bot_limit {
                        continue;
                    }
                    let rr = snap_rect(Rect::new(pad, cy, iw, 52.0), s);
                    args.list.rounded_rect(rr, [10.0; 4], palette::SURFACE);
                    let author = resolve_sender_name(args.snapshot, msg.chat_id, msg.sender_id);
                    let title = format!("{} · {}", author, msg.created_at.format("%H:%M"));
                    let snippet = truncate_single_line(&msg.body, 56);
                    draw_two_line(
                        args.list,
                        args.text,
                        Rect::new(rr.x + 12.0, rr.y + 6.0, rr.w - 24.0, rr.h - 12.0),
                        &title,
                        &snippet,
                        s,
                    );
                    self.layout.sheet_search_result_rects.push((msg.seq, rr));
                    self.sheet_hits.push((
                        GestureNodeId(next_node),
                        rr,
                        SheetHitAction::JumpToResult { seq: msg.seq },
                    ));
                    next_node += 1;
                    cy = (rr.bottom() + 8.0).round();
                }
                if self.layout.sheet_search_result_rects.is_empty() && !query.trim().is_empty() {
                    let er = snap_rect(Rect::new(pad, cy, iw, 32.0), s);
                    draw_centered_text(
                        args.list,
                        args.text,
                        er,
                        "Ничего не найдено",
                        13.5,
                        palette::TEXT_MUTED,
                        s,
                    );
                }
            }
            ChatSheetTab::Members => {
                let members = args
                    .snapshot
                    .chat_members
                    .get(&args.chat_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let member_ids: HashSet<Uuid> = members.iter().map(|m| m.user_id).collect();
                for m in members {
                    if cy + 48.0 > bot_limit - 56.0 {
                        break;
                    }
                    let rr = snap_rect(Rect::new(pad, cy, iw, 44.0), s);
                    args.list.rounded_rect(rr, [8.0; 4], palette::SURFACE);
                    let av = snap_rect(Rect::new(rr.x + 8.0, rr.y + 6.0, 32.0, 32.0), s);
                    draw_user_avatar(
                        args.list,
                        args.text,
                        args.avatars,
                        args.snapshot,
                        UserAvatarSpec {
                            user_id: m.user_id,
                            display_name: &m.display_name,
                            avatar_hash: m.avatar_hash.as_deref(),
                            rect: av,
                            is_group: false,
                            scale: s,
                        },
                    );
                    let name_r = Rect::new(av.right() + 10.0, rr.y, (rr.w - 58.0).max(40.0), rr.h);
                    draw_left_text(
                        args.list,
                        args.text,
                        name_r,
                        &m.display_name,
                        14.0,
                        palette::TEXT,
                        s,
                    );
                    cy = (rr.bottom() + 6.0).round();
                }

                let is_group = args
                    .snapshot
                    .chats
                    .iter()
                    .find(|c| c.id == args.chat_id)
                    .is_some_and(|c| c.kind == ChatKind::Group);
                if is_group {
                    let mut next_node = NODE_SHEET_DYNAMIC_BASE;
                    for u in &args.snapshot.directory_users {
                        if member_ids.contains(&u.id) || cy + 44.0 > bot_limit - 56.0 {
                            continue;
                        }
                        let rr = snap_rect(Rect::new(pad, cy, iw, 40.0), s);
                        args.list.rounded_rect(rr, [8.0; 4], palette::BTN_NEUTRAL);
                        let label = format!("+ Добавить {}", u.display_name);
                        draw_left_text(
                            args.list,
                            args.text,
                            Rect::new(rr.x + 12.0, rr.y, rr.w - 24.0, rr.h),
                            &label,
                            13.0,
                            palette::TEXT,
                            s,
                        );
                        self.sheet_hits.push((
                            GestureNodeId(next_node),
                            rr,
                            SheetHitAction::AddMember(u.id),
                        ));
                        next_node += 1;
                        cy = (rr.bottom() + 6.0).round();
                    }

                    let leave_r =
                        snap_rect(Rect::new(pad, (bot_limit - 44.0).max(cy), iw, 44.0), s);
                    self.layout.sheet_leave_rect = Some(leave_r);
                    args.list.rounded_rect(leave_r, [10.0; 4], palette::ERROR);
                    draw_centered_text(
                        args.list,
                        args.text,
                        leave_r,
                        "Выйти из группы",
                        14.0,
                        palette::TEXT,
                        s,
                    );
                    self.sheet_hits.push((
                        NODE_SHEET_LEAVE_CHAT,
                        leave_r,
                        SheetHitAction::LeaveChat,
                    ));
                }
            }
        }
    }
}

struct ChatSheetInputArgs<'a> {
    rect: Rect,
    value: &'a str,
    placeholder: &'a str,
    focused: bool,
    native_ime_overlay: bool,
    scale: f32,
}

fn draw_input_box(list: &mut DrawList, ts: &mut TextSystem, args: ChatSheetInputArgs<'_>) {
    let rect = args.rect;
    list.rounded_rect(rect, [10.0; 4], palette::BG);
    let border = if args.focused {
        palette::ACCENT_FOCUS
    } else {
        palette::BORDER
    };
    list.rounded_rect_border(rect, [10.0; 4], 1.0, border);
    if args.native_ime_overlay {
        return;
    }
    let (shown, color) = if args.value.is_empty() {
        (args.placeholder, palette::TEXT_MUTED)
    } else {
        (args.value, palette::TEXT)
    };
    draw_left_text(
        list,
        ts,
        Rect::new(rect.x + 12.0, rect.y, (rect.w - 24.0).max(20.0), rect.h),
        shown,
        14.0,
        color,
        args.scale,
    );
}

fn draw_two_line(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    line1: &str,
    line2: &str,
    s: f32,
) {
    let mut p = Paragraph::new(Wrap::Words);
    let first = format!("{line1}\n");
    p.push(&first, TextStyle::sans_bold(12.5, palette::TEXT));
    p.push(line2, TextStyle::sans(12.5, palette::TEXT_SECONDARY));
    p.layout(ts, rect.w.max(20.0), s);
    let x = round_px(rect.x, s) / s;
    let y = round_px(rect.y, s) / s;
    ts.draw_paragraph(list, &p, x, y);
}

fn draw_centered_text(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    text: &str,
    size: f32,
    color: Color,
    scale: f32,
) {
    let mut p = Paragraph::new(Wrap::Words);
    p.push(text, TextStyle::sans(size, color));
    p.layout(ts, rect.w.max(16.0), scale);
    let tw = p.max_line_width_px() / scale;
    let th = p.height_px() as f32 / scale;
    let x = round_px(rect.x + (rect.w - tw) * 0.5, scale) / scale;
    let y = round_px(rect.y + (rect.h - th) * 0.5, scale) / scale;
    ts.draw_paragraph(list, &p, x, y);
}

fn draw_left_text(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    text: &str,
    size: f32,
    color: Color,
    scale: f32,
) {
    let mut p = Paragraph::new(Wrap::Words);
    p.push(text, TextStyle::sans(size, color));
    p.layout(ts, rect.w.max(16.0), scale);
    let th = p.height_px() as f32 / scale;
    let x = round_px(rect.x, scale) / scale;
    let y = round_px(rect.y + (rect.h - th) * 0.5, scale) / scale;
    ts.draw_paragraph(list, &p, x, y);
}

#[cfg(test)]
mod wave8_tests {
    use super::*;
    use crate::mobile::ImageTextureCache;
    use crate::mobile::chat::ChatRenderArgs;
    use crate::mobile::stack::{BottomSheetKind, ScreenId, ScreenStack};
    use rudis_text::IconRasterizer;

    #[test]
    fn test_chat_sheet_body_tap_does_not_dismiss_scrim() {
        let mut screen = MobileChatScreen::new();
        let chat_id = Uuid::new_v4();
        let snap = AppStateSnapshot::default();
        let mut stack = ScreenStack::new(ScreenId::Chat(chat_id));
        stack.open_bottom_sheet(BottomSheetKind::ChatMembersAndSearch, 1_000_000);

        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(2.0);
        let mut avatars = AvatarTextureCache::new();
        let mut images = ImageTextureCache::new();
        let ime_texts = HashMap::new();
        list.begin(1000, 2000, 2.0, None);
        let _ = screen.render(ChatRenderArgs {
            list: &mut list,
            text: &mut text,
            icons: &mut icons,
            avatars: &mut avatars,
            images: &mut images,
            snapshot: &snap,
            stack: &stack,
            chat_id,
            ime_texts: &ime_texts,
            focused_field: None,
            native_ime_overlay: false,
            bottom_reserved_px: 0,
            insets: MobileInsets::default(),
            viewport_px: (1000, 2000),
            scale: 2.0,
        });

        let sr = screen.layout().sheet_rect.expect("sheet_rect must be set");
        // Tap on empty body area inside the sheet -> consumed, does NOT dismiss scrim.
        let body_target = screen.hit_test(
            (sr.x + sr.w * 0.5) * 2.0,
            (sr.y + sr.h - 20.0) * 2.0,
            2.0,
            true,
        );
        assert_eq!(body_target.tap, Some(NODE_SHEET_BODY));
        let body_out = screen.handle_tap(NODE_SHEET_BODY, chat_id, &ime_texts, true);
        assert!(!body_out.dismiss_sheet_scrim);

        // Tap on scrim above the sheet -> dismisses scrim.
        let scrim_target = screen.hit_test(200.0, 20.0, 2.0, true);
        assert_eq!(scrim_target.tap, Some(NODE_SHEET_SCRIM));
        let scrim_out = screen.handle_tap(NODE_SHEET_SCRIM, chat_id, &ime_texts, true);
        assert!(scrim_out.dismiss_sheet_scrim);
    }
}
