//! Bottom sheet "Новое ЛС / Новая группа" (`BottomSheetKind::NewChatOrGroup`)
//! for [`MobileChatsScreen`].

use std::collections::HashMap;

use rudis_core::ui_contract::CoreCommand;
use rudis_draw::{Color, Rect, palette};
use rudis_text::TextStyle;
use uuid::Uuid;

use super::{
    ChatsTapOutcome, DrawEnv, MobileChatsScreen, NODE_SHEET_CREATE_GROUP, NODE_SHEET_SCRIM,
    NODE_SHEET_SEARCH_FIELD, NODE_SHEET_TAB_DM, NODE_SHEET_TAB_GROUP, NODE_SHEET_TITLE_FIELD,
    NODE_SHEET_USER_BASE, NewChatSheetMode, SheetHitAction, truncate_chars,
};
use crate::mobile::MobileInsets;
use crate::mobile::gesture::GestureNodeId;
use crate::mobile::ime::{COMPOSER_MIN_HEIGHT_DP, ImeFieldId};

const NODE_SHEET_BODY: GestureNodeId = GestureNodeId(306);

impl MobileChatsScreen {
    pub(super) fn handle_sheet_tap(
        &mut self,
        node_id: GestureNodeId,
        ime_texts: &HashMap<ImeFieldId, String>,
    ) -> ChatsTapOutcome {
        if node_id == NODE_SHEET_BODY {
            return ChatsTapOutcome::default();
        }
        let Some(action) = self
            .sheet_hits
            .iter()
            .find(|(id, _, _)| *id == node_id)
            .map(|(_, _, a)| a.clone())
        else {
            return ChatsTapOutcome::default();
        };
        let mut out = ChatsTapOutcome::default();
        match action {
            SheetHitAction::ScrimTap => out.dismiss_sheet_scrim = true,
            SheetHitAction::SetMode(mode) => {
                self.sheet.mode = mode;
                self.sheet.local_error = None;
                let f = match mode {
                    NewChatSheetMode::DirectMessage => ImeFieldId::SheetNewChatSearch,
                    NewChatSheetMode::Group => ImeFieldId::SheetNewGroupTitle,
                };
                out.focus_field = Some(Some(f));
            }
            SheetHitAction::FocusSearch => {
                out.focus_field = Some(Some(ImeFieldId::SheetNewChatSearch))
            }
            SheetHitAction::FocusGroupTitle => {
                out.focus_field = Some(Some(ImeFieldId::SheetNewGroupTitle))
            }
            SheetHitAction::PickUser(uid) => match self.sheet.mode {
                NewChatSheetMode::DirectMessage => {
                    out.commands
                        .push(CoreCommand::CreateDm { peer_user_id: uid });
                    out.close_sheet = true;
                    out.clear_sheet_fields = true;
                    self.sheet.reset();
                }
                NewChatSheetMode::Group => {
                    if !self.sheet.selected_member_ids.remove(&uid) {
                        self.sheet.selected_member_ids.insert(uid);
                    }
                    self.sheet.local_error = None;
                }
            },
            SheetHitAction::SubmitCreateGroup => {
                return self.submit_create_group(ime_texts);
            }
        }
        out
    }

    /// Validates and submits the "Новая группа" form from the new-chat sheet.
    pub fn submit_create_group(
        &mut self,
        ime_texts: &HashMap<ImeFieldId, String>,
    ) -> ChatsTapOutcome {
        let mut out = ChatsTapOutcome::default();
        if self.sheet.mode != NewChatSheetMode::Group {
            return out;
        }
        let title = ime_texts
            .get(&ImeFieldId::SheetNewGroupTitle)
            .map(String::as_str)
            .unwrap_or("")
            .trim();
        if title.is_empty() {
            self.sheet.local_error = Some("Введите название группы".to_owned());
            return out;
        }
        let mut member_ids: Vec<Uuid> = self.sheet.selected_member_ids.iter().copied().collect();
        member_ids.sort();
        out.commands.push(CoreCommand::CreateGroup {
            title: title.to_owned(),
            member_ids,
        });
        out.close_sheet = true;
        out.clear_sheet_fields = true;
        self.sheet.reset();
        out
    }

    pub(super) fn draw_new_chat_sheet(
        &mut self,
        env: &mut DrawEnv<'_>,
        ime_texts: &HashMap<ImeFieldId, String>,
        focused: Option<ImeFieldId>,
        insets: MobileInsets,
        vp: (f32, f32),
        drag_dp: f32,
    ) {
        let (vw, vh) = vp;
        let full = Rect::new(0.0, 0.0, vw, vh);
        env.fill(full, 0.0, Color::hex(0x000000).with_alpha(0.55));
        self.sheet_hits
            .push((NODE_SHEET_SCRIM, full, SheetHitAction::ScrimTap));

        let max_h = (vh - 48.0).max(0.0);
        let min_h = 320.0_f32.min(max_h);
        let sheet_h = (vh * 0.72).clamp(min_h, max_h).round();
        let ime_dp = (insets.ime_px.max(0) as f32 / env.s).round();
        let sy = (vh - sheet_h - ime_dp * 0.4 + drag_dp.max(0.0))
            .max(32.0)
            .round();
        let sr = env.r(0.0, sy, vw, vh - sy);
        self.layout.sheet_rect = Some(sr);
        env.list
            .rounded_rect(sr, [16.0, 16.0, 0.0, 0.0], palette::BG_PANEL);
        env.list
            .rounded_rect_border(sr, [16.0, 16.0, 0.0, 0.0], 1.0, palette::BORDER);
        self.sheet_hits
            .push((NODE_SHEET_BODY, sr, SheetHitAction::ScrimTap));
        let hdl = env.r((vw - 36.0) * 0.5, sy + 10.0, 36.0, 4.0);
        env.fill(hdl, 2.0, palette::TEXT_MUTED);

        let (pad, iw) = (16.0, (vw - 32.0).max(160.0));
        let mut cy = self.draw_sheet_tabs(env, pad, iw, (sy + 24.0).round());

        if self.sheet.mode == NewChatSheetMode::Group {
            let val = ime_texts
                .get(&ImeFieldId::SheetNewGroupTitle)
                .map(String::as_str)
                .unwrap_or("");
            let r = env.r(pad, cy, iw, COMPOSER_MIN_HEIGHT_DP);
            env.input_box(
                r,
                palette::BG,
                val,
                "Название группы",
                focused == Some(ImeFieldId::SheetNewGroupTitle),
            );
            self.layout.sheet_group_title_rect = Some(r);
            self.sheet_hits
                .push((NODE_SHEET_TITLE_FIELD, r, SheetHitAction::FocusGroupTitle));
            cy = (r.bottom() + 10.0).round();
        }

        let search_val = ime_texts
            .get(&ImeFieldId::SheetNewChatSearch)
            .map(String::as_str)
            .unwrap_or("");
        let sq = env.r(pad, cy, iw, COMPOSER_MIN_HEIGHT_DP);
        env.input_box(
            sq,
            palette::BG,
            search_val,
            "Поиск людей...",
            focused == Some(ImeFieldId::SheetNewChatSearch),
        );
        self.layout.sheet_search_rect = Some(sq);
        self.sheet_hits
            .push((NODE_SHEET_SEARCH_FIELD, sq, SheetHitAction::FocusSearch));
        cy = (sq.bottom() + 10.0).round();

        if let Some(err) = self.sheet.local_error.as_deref() {
            env.line(pad, cy, iw, err, TextStyle::sans(12.5, palette::ERROR));
            cy = (cy + 22.0).round();
        }

        let btn_space = if self.sheet.mode == NewChatSheetMode::Group {
            68.0
        } else {
            16.0
        };
        cy = self.draw_sheet_user_list(
            env,
            search_val,
            Rect::new(pad, cy, iw, (vh - btn_space - cy).max(0.0)),
        );

        if self.sheet.mode == NewChatSheetMode::Group {
            let br = env.r(pad, (vh - 60.0).max(cy + 6.0).round(), iw, 46.0);
            env.fill(br, 12.0, palette::ACCENT);
            env.centered(
                br,
                "Создать группу",
                TextStyle::sans_bold(14.5, palette::TEXT),
            );
            self.layout.sheet_create_button_rect = Some(br);
            self.sheet_hits.push((
                NODE_SHEET_CREATE_GROUP,
                br,
                SheetHitAction::SubmitCreateGroup,
            ));
        }
    }

    fn draw_sheet_tabs(&mut self, env: &mut DrawEnv<'_>, x: f32, w: f32, cy: f32) -> f32 {
        let track = env.r(x, cy, w, 38.0);
        env.fill(track, 10.0, palette::BG);
        let half = (w - 6.0) * 0.5;
        let dm = env.r(x + 3.0, cy + 3.0, half, 32.0);
        let grp = env.r(dm.right(), cy + 3.0, half, 32.0);
        self.layout.sheet_tab_dm_rect = Some(dm);
        self.layout.sheet_tab_group_rect = Some(grp);

        for (mode, rect, node, label) in [
            (
                NewChatSheetMode::DirectMessage,
                dm,
                NODE_SHEET_TAB_DM,
                "Новое ЛС",
            ),
            (
                NewChatSheetMode::Group,
                grp,
                NODE_SHEET_TAB_GROUP,
                "Новая группа",
            ),
        ] {
            let active = self.sheet.mode == mode;
            if active {
                env.fill(rect, 8.0, palette::ACCENT);
            }
            let col = if active {
                palette::TEXT
            } else {
                palette::TEXT_SECONDARY
            };
            env.centered(rect, label, TextStyle::sans_bold(13.0, col));
            self.sheet_hits
                .push((node, rect, SheetHitAction::SetMode(mode)));
        }
        (track.bottom() + 14.0).round()
    }

    fn draw_sheet_user_list(&mut self, env: &mut DrawEnv<'_>, search_val: &str, area: Rect) -> f32 {
        let q = search_val.trim().to_lowercase();
        let me_id = env.snapshot.me.as_ref().map(|u| u.id);
        let (mut cy, mut idx) = (area.y, 0_u64);

        for user in &env.snapshot.directory_users {
            if Some(user.id) == me_id {
                continue;
            }
            let ok = q.is_empty()
                || user.display_name.to_lowercase().contains(&q)
                || user
                    .username
                    .as_deref()
                    .is_some_and(|u| u.to_lowercase().contains(&q));
            if !ok || cy + 48.0 > area.bottom() {
                continue;
            }
            let rr = env.r(area.x, cy, area.w, 48.0);
            let sel = self.sheet.selected_member_ids.contains(&user.id);
            if sel {
                env.fill(rr, 10.0, palette::ACCENT.with_alpha(0.22));
            }
            let av = env.r(area.x + 6.0, cy + 8.0, 32.0, 32.0);
            self.rendered_avatar_ids.insert(user.id);
            env.avatar(
                av,
                &user.display_name,
                user.id,
                user.avatar_hash.as_deref(),
                false,
            );
            env.vline(
                Rect::new(av.right() + 10.0, cy, (area.w - 84.0).max(40.0), 48.0),
                &truncate_chars(&user.display_name, 28),
                TextStyle::sans(14.0, palette::TEXT),
            );
            if self.sheet.mode == NewChatSheetMode::Group {
                let chk = env.r(rr.right() - 28.0, cy + 12.0, 22.0, 22.0);
                env.fill(
                    chk,
                    6.0,
                    if sel {
                        palette::ACCENT
                    } else {
                        palette::BTN_NEUTRAL
                    },
                );
                if sel {
                    env.centered(chk, "✓", TextStyle::sans_bold(13.0, palette::TEXT));
                }
            }
            let node = GestureNodeId(NODE_SHEET_USER_BASE.saturating_add(idx));
            idx = idx.saturating_add(1);
            self.sheet_hits
                .push((node, rr, SheetHitAction::PickUser(user.id)));
            self.layout.sheet_user_rects.push((user.id, rr));
            cy = (cy + 52.0).round();
        }
        cy
    }
}

#[cfg(test)]
mod wave8_tests {
    use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase};
    use rudis_draw::DrawList;
    use rudis_text::TextSystem;

    use super::*;
    use crate::avatar_cache::AvatarTextureCache;
    use crate::call_panel::VideoTexturePool;
    use crate::mobile::stack::{BottomSheetKind, ScreenId};
    use crate::mobile::{MobileFrameCtx, MobileUi};

    #[test]
    fn test_new_chat_sheet_body_tap_does_not_dismiss_scrim() {
        let mut ui = MobileUi::new();
        let snap = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            ..AppStateSnapshot::default()
        };
        ui.stack_mut().replace_root(ScreenId::Chats);
        ui.stack_mut()
            .open_bottom_sheet(BottomSheetKind::NewChatOrGroup, 1_000_000);

        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();
        let _ = ui.frame(MobileFrameCtx {
            snapshot: &snap,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (1000, 2000),
            scale: 2.0,
            frame_time_nanos: 1_000_000,
        });

        let sr = ui
            .chats()
            .layout()
            .sheet_rect
            .expect("sheet_rect must be set");
        let empty_ime = HashMap::new();
        // Tap on empty body area inside the sheet -> consumed, does NOT dismiss scrim.
        let body_target = ui.chats().hit_test(
            (sr.x + sr.w * 0.5) * 2.0,
            (sr.y + sr.h - 20.0) * 2.0,
            2.0,
            true,
        );
        assert_eq!(body_target.tap, Some(NODE_SHEET_BODY));
        let body_out = ui.chats_mut().handle_tap(NODE_SHEET_BODY, &empty_ime, true);
        assert!(!body_out.dismiss_sheet_scrim);

        // Tap on scrim above the sheet -> dismisses scrim.
        let scrim_target = ui.chats().hit_test(200.0, 20.0, 2.0, true);
        assert_eq!(scrim_target.tap, Some(NODE_SHEET_SCRIM));
        let scrim_out = ui
            .chats_mut()
            .handle_tap(NODE_SHEET_SCRIM, &empty_ime, true);
        assert!(scrim_out.dismiss_sheet_scrim);
    }
}
