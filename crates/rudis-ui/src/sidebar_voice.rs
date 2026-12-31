//! Sidebar active-voice participant sub-list and 1-click join/accept logic.

use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{DrawList, Rect, palette};
use rudis_proto::{CallKind, CallParticipantDto, CallParticipantState, CallStatus, CallSummaryDto};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::UiAction;
use crate::widgets::{rect_contains, round_px, safe_scale, snap_dp, snap_rect};

/// Height of a single compact participant row in the sidebar voice sub-list.
pub const VOICE_ROW_HEIGHT_DP: f32 = 24.0;
/// Bottom spacing after a non-empty voice sub-list.
pub const VOICE_LIST_BOTTOM_GAP_DP: f32 = 6.0;
/// Maximum number of individual participant rows shown before collapsing into "+N ещё".
pub const MAX_VISIBLE_PARTICIPANTS: usize = 6;

const VOICE_INDENT_X_DP: f32 = 22.0;
const VOICE_RIGHT_PAD_DP: f32 = 8.0;

/// Action triggered when clicking a voice participant sub-row in the sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceClickAction {
    JoinCall,
    AcceptCall,
    SelectChat,
}

/// Interactive hit-box recorded for a visible voice participant row.
#[derive(Clone, Debug, PartialEq)]
pub struct VoiceRowHit {
    pub chat_id: Uuid,
    pub call_id: Uuid,
    pub action: VoiceClickAction,
    pub rect: Rect,
}

/// Geometry arguments for laying out or rendering a chat's voice sub-list.
#[derive(Clone, Copy, Debug)]
pub struct VoiceSectionArgs {
    pub chat_id: Uuid,
    pub container_x: f32,
    pub container_w: f32,
    pub start_y: f32,
    pub viewport: Rect,
    pub scale: f32,
}

/// Returns only participants currently in the [`CallParticipantState::Joined`] state.
pub fn joined_participants(call: &CallSummaryDto) -> Vec<&CallParticipantDto> {
    call.participants
        .iter()
        .filter(|p| p.state == CallParticipantState::Joined)
        .collect()
}

/// Returns the number of currently joined participants in `call`.
pub fn joined_participant_count(call: &CallSummaryDto) -> usize {
    call.participants
        .iter()
        .filter(|p| p.state == CallParticipantState::Joined)
        .count()
}

/// Returns `true` if the current user is already participating in `call`.
pub fn is_self_in_call(snapshot: &AppStateSnapshot, call: &CallSummaryDto) -> bool {
    if snapshot
        .active_call
        .as_ref()
        .is_some_and(|active| active.call_id == call.id)
    {
        return true;
    }
    snapshot.me.as_ref().is_some_and(|me| {
        call.participants
            .iter()
            .any(|p| p.user_id == me.id && p.state == CallParticipantState::Joined)
    })
}

/// Returns `true` if `call` is an incoming ringing DM call that the current user can accept.
pub fn is_incoming_ringing_dm(snapshot: &AppStateSnapshot, call: &CallSummaryDto) -> bool {
    if call.kind != CallKind::Dm || call.status != CallStatus::Ringing {
        return false;
    }
    if is_self_in_call(snapshot, call) {
        return false;
    }
    snapshot
        .me
        .as_ref()
        .is_some_and(|me| call.started_by != me.id)
}

/// Determines the 1-click action for a voice sub-list row.
pub fn click_action_for_call(
    snapshot: &AppStateSnapshot,
    call: &CallSummaryDto,
) -> VoiceClickAction {
    if is_self_in_call(snapshot, call) {
        return VoiceClickAction::SelectChat;
    }
    if call.kind == CallKind::Group && call.status == CallStatus::Active {
        return VoiceClickAction::JoinCall;
    }
    if is_incoming_ringing_dm(snapshot, call) {
        return VoiceClickAction::AcceptCall;
    }
    VoiceClickAction::SelectChat
}

/// Resolves a participant's display name:
/// `me` -> `chat_members[chat_id]` -> `directory_users` -> `active_call` -> short UUID.
pub fn resolve_participant_name(
    snapshot: &AppStateSnapshot,
    chat_id: Uuid,
    user_id: Uuid,
) -> String {
    if let Some(me) = snapshot.me.as_ref()
        && me.id == user_id
        && let Some(name) = non_empty_name(&me.display_name, me.username.as_deref())
    {
        return name;
    }
    if let Some(members) = snapshot.chat_members.get(&chat_id)
        && let Some(member) = members.iter().find(|m| m.user_id == user_id)
        && let Some(name) = non_empty_name(&member.display_name, member.username.as_deref())
    {
        return name;
    }
    if let Some(user) = snapshot.directory_users.iter().find(|u| u.id == user_id)
        && let Some(name) = non_empty_name(&user.display_name, user.username.as_deref())
    {
        return name;
    }
    if let Some(active) = snapshot.active_call.as_ref()
        && let Some(part) = active.participants.iter().find(|p| p.user_id == user_id)
        && let Some(name) = non_empty_name(&part.display_name, None)
    {
        return name;
    }
    user_id.to_string().chars().take(8).collect()
}

/// Returns how many compact rows will be displayed under a chat row for `call`.
pub fn visible_row_count(snapshot: &AppStateSnapshot, call: &CallSummaryDto) -> usize {
    if call.status == CallStatus::Ended {
        return 0;
    }
    let joined = joined_participant_count(call);
    if joined == 0 {
        if is_incoming_ringing_dm(snapshot, call) {
            1
        } else {
            0
        }
    } else if joined <= MAX_VISIBLE_PARTICIPANTS {
        joined
    } else {
        MAX_VISIBLE_PARTICIPANTS + 1
    }
}

/// Computes total logical height (dp) reserved for the voice sub-list under `chat_id`.
pub fn voice_section_height(snapshot: &AppStateSnapshot, chat_id: Uuid) -> f32 {
    let Some(call) = snapshot.active_calls_by_chat.get(&chat_id) else {
        return 0.0;
    };
    let rows = visible_row_count(snapshot, call);
    if rows == 0 {
        0.0
    } else {
        rows as f32 * VOICE_ROW_HEIGHT_DP + VOICE_LIST_BOTTOM_GAP_DP
    }
}

/// Collects hit-test rectangles for visible voice rows and returns total section height (dp).
pub fn collect_voice_hits(
    snapshot: &AppStateSnapshot,
    args: VoiceSectionArgs,
    out: &mut Vec<VoiceRowHit>,
) -> f32 {
    let Some(call) = snapshot.active_calls_by_chat.get(&args.chat_id) else {
        return 0.0;
    };
    let rows = visible_row_count(snapshot, call);
    if rows == 0 {
        return 0.0;
    }
    let total_h = rows as f32 * VOICE_ROW_HEIGHT_DP + VOICE_LIST_BOTTOM_GAP_DP;
    let s = safe_scale(args.scale);
    let action = click_action_for_call(snapshot, call);
    let x = args.container_x + VOICE_INDENT_X_DP;
    let w = (args.container_w - VOICE_INDENT_X_DP - VOICE_RIGHT_PAD_DP).max(40.0);

    for idx in 0..rows {
        let row_rect = snap_rect(
            Rect::new(
                x,
                args.start_y + idx as f32 * VOICE_ROW_HEIGHT_DP,
                w,
                VOICE_ROW_HEIGHT_DP,
            ),
            s,
        );
        if row_rect.bottom() >= args.viewport.y && row_rect.y <= args.viewport.bottom() {
            out.push(VoiceRowHit {
                chat_id: args.chat_id,
                call_id: call.id,
                action,
                rect: row_rect,
            });
        }
    }

    total_h
}

/// Finds the voice hit-box under `(x_dp, y_dp)`, if any.
pub fn hit_test_voice(hits: &[VoiceRowHit], x_dp: f32, y_dp: f32) -> Option<&VoiceRowHit> {
    hits.iter().find(|h| rect_contains(h.rect, x_dp, y_dp))
}

/// Converts a clicked [`VoiceRowHit`] into [`UiAction`] commands.
pub fn actions_for_hit(hit: &VoiceRowHit) -> Vec<UiAction> {
    match hit.action {
        VoiceClickAction::JoinCall => vec![
            UiAction::Core(CoreCommand::JoinCall {
                call_id: hit.call_id,
                with_video: false,
            }),
            UiAction::Core(CoreCommand::SelectChat {
                chat_id: Some(hit.chat_id),
            }),
        ],
        VoiceClickAction::AcceptCall => vec![
            UiAction::Core(CoreCommand::AcceptCall {
                call_id: hit.call_id,
                with_video: false,
            }),
            UiAction::Core(CoreCommand::SelectChat {
                chat_id: Some(hit.chat_id),
            }),
        ],
        VoiceClickAction::SelectChat => vec![UiAction::Core(CoreCommand::SelectChat {
            chat_id: Some(hit.chat_id),
        })],
    }
}

/// Renders the active-voice participant sub-list under a chat row and returns its height (dp).
pub fn render_voice_section(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    snapshot: &AppStateSnapshot,
    args: VoiceSectionArgs,
    hovered: bool,
) -> f32 {
    let Some(call) = snapshot.active_calls_by_chat.get(&args.chat_id) else {
        return 0.0;
    };
    let rows = visible_row_count(snapshot, call);
    if rows == 0 {
        return 0.0;
    }
    let list_h = rows as f32 * VOICE_ROW_HEIGHT_DP;
    let total_h = list_h + VOICE_LIST_BOTTOM_GAP_DP;
    let s = safe_scale(args.scale);
    let x = args.container_x + VOICE_INDENT_X_DP;
    let w = (args.container_w - VOICE_INDENT_X_DP - VOICE_RIGHT_PAD_DP).max(40.0);
    let section_rect = snap_rect(Rect::new(x, args.start_y, w, list_h), s);

    if section_rect.bottom() < args.viewport.y || section_rect.y > args.viewport.bottom() {
        return total_h;
    }

    let action = click_action_for_call(snapshot, call);
    let guide_color = if action == VoiceClickAction::AcceptCall {
        palette::WARNING.with_alpha(if hovered { 0.75 } else { 0.45 })
    } else {
        palette::SUCCESS.with_alpha(if hovered { 0.70 } else { 0.35 })
    };
    let guide = snap_rect(
        Rect::new(
            args.container_x + 15.0,
            args.start_y + 3.0,
            2.0,
            (list_h - 6.0).max(4.0),
        ),
        s,
    );
    list.rounded_rect(guide, [1.0; 4], guide_color);

    if hovered {
        let hover_bg = match action {
            VoiceClickAction::JoinCall | VoiceClickAction::AcceptCall => {
                palette::SUCCESS.with_alpha(0.11)
            }
            VoiceClickAction::SelectChat => palette::SURFACE.with_alpha(0.50),
        };
        list.rounded_rect(section_rect, [6.0; 4], hover_bg);
    }

    let action_badge = match action {
        VoiceClickAction::JoinCall => Some("Войти"),
        VoiceClickAction::AcceptCall => Some("Принять"),
        VoiceClickAction::SelectChat => None,
    };

    let joined = joined_participants(call);
    let active_matching = snapshot
        .active_call
        .as_ref()
        .filter(|active| active.call_id == call.id);
    let me_id = snapshot.me.as_ref().map(|u| u.id);

    if joined.is_empty() {
        let row_rect = snap_rect(Rect::new(x, args.start_y, w, VOICE_ROW_HEIGHT_DP), s);
        if row_rect.bottom() >= args.viewport.y && row_rect.y <= args.viewport.bottom() {
            let caller_name = resolve_participant_name(snapshot, args.chat_id, call.started_by);
            let spec = ParticipantRowSpec {
                rect: row_rect,
                name: &caller_name,
                speaking: false,
                is_self: false,
                is_ringing: true,
                muted: false,
                deafened: false,
                camera_on: false,
                screen_sharing: false,
                action_badge,
                hovered,
                scale: s,
            };
            draw_participant_row(list, ts, icons, &spec);
        }
        return total_h;
    }

    let visible_n = joined.len().min(MAX_VISIBLE_PARTICIPANTS);
    for (idx, participant) in joined.iter().take(visible_n).enumerate() {
        let row_rect = snap_rect(
            Rect::new(
                x,
                args.start_y + idx as f32 * VOICE_ROW_HEIGHT_DP,
                w,
                VOICE_ROW_HEIGHT_DP,
            ),
            s,
        );
        if row_rect.bottom() < args.viewport.y || row_rect.y > args.viewport.bottom() {
            continue;
        }
        let is_self = me_id == Some(participant.user_id);
        let live_view = active_matching.and_then(|ac| {
            ac.participants
                .iter()
                .find(|p| p.user_id == participant.user_id)
        });
        let speaking = live_view.is_some_and(|p| p.speaking);
        let muted = if is_self && active_matching.is_some() {
            snapshot.is_muted()
        } else {
            live_view.map_or(participant.muted, |p| p.muted)
        };
        let deafened = if is_self && active_matching.is_some() {
            snapshot.is_deafened()
        } else {
            live_view.map_or(participant.deafened, |p| p.deafened)
        };
        let camera_on = if is_self {
            active_matching.map_or(participant.camera_on, |ac| ac.camera_on)
        } else {
            live_view.map_or(participant.camera_on, |p| p.camera_on)
        };
        let screen_sharing = if is_self {
            active_matching.is_some_and(|ac| ac.local_screen_share.is_some())
        } else {
            live_view.is_some_and(|p| p.screen_sharing)
        };
        let name = resolve_participant_name(snapshot, args.chat_id, participant.user_id);
        let spec = ParticipantRowSpec {
            rect: row_rect,
            name: &name,
            speaking,
            is_self,
            is_ringing: false,
            muted,
            deafened,
            camera_on,
            screen_sharing,
            action_badge: if idx == 0 { action_badge } else { None },
            hovered,
            scale: s,
        };
        draw_participant_row(list, ts, icons, &spec);
    }

    if joined.len() > MAX_VISIBLE_PARTICIPANTS {
        let extra = joined.len().saturating_sub(MAX_VISIBLE_PARTICIPANTS);
        let row_rect = snap_rect(
            Rect::new(
                x,
                args.start_y + visible_n as f32 * VOICE_ROW_HEIGHT_DP,
                w,
                VOICE_ROW_HEIGHT_DP,
            ),
            s,
        );
        if row_rect.bottom() >= args.viewport.y && row_rect.y <= args.viewport.bottom() {
            draw_overflow_row(list, ts, row_rect, extra, s);
        }
    }

    total_h
}

struct ParticipantRowSpec<'a> {
    rect: Rect,
    name: &'a str,
    speaking: bool,
    is_self: bool,
    is_ringing: bool,
    muted: bool,
    deafened: bool,
    camera_on: bool,
    screen_sharing: bool,
    action_badge: Option<&'a str>,
    hovered: bool,
    scale: f32,
}

fn draw_participant_row(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    spec: &ParticipantRowSpec<'_>,
) {
    let s = spec.scale;
    let row = spec.rect;

    // Status indicator dot on the left.
    let dot_sz = if spec.speaking { 8.0 } else { 7.0 };
    let dot_x = row.x + 6.0;
    let dot_y = row.y + (row.h - dot_sz) * 0.5;
    if spec.speaking {
        let halo_sz = dot_sz + 4.0;
        let halo = snap_rect(
            Rect::new(
                dot_x - 2.0,
                row.y + (row.h - halo_sz) * 0.5,
                halo_sz,
                halo_sz,
            ),
            s,
        );
        list.rounded_rect(halo, [halo_sz * 0.5; 4], palette::SUCCESS.with_alpha(0.28));
    }
    let dot = snap_rect(Rect::new(dot_x, dot_y, dot_sz, dot_sz), s);
    let dot_color = if spec.is_ringing {
        palette::WARNING
    } else if spec.speaking {
        palette::SUCCESS
    } else {
        palette::SUCCESS.with_alpha(0.85)
    };
    list.rounded_rect(dot, [dot_sz * 0.5; 4], dot_color);

    // Right-to-left: optional 1-click badge ("Войти" / "Принять"), then media state icons.
    let mut right_cursor = row.right() - 6.0;

    if let Some(label) = spec.action_badge {
        let mut bp = Paragraph::new(Wrap::Words);
        bp.push(label, TextStyle::sans_bold(10.5, palette::TEXT));
        bp.layout(ts, 72.0, s);
        let text_w = bp.max_line_width_px() / s;
        let pill_w = (text_w + 12.0).max(40.0);
        let pill_h = 18.0;
        let pill = snap_rect(
            Rect::new(
                right_cursor - pill_w,
                row.y + (row.h - pill_h) * 0.5,
                pill_w,
                pill_h,
            ),
            s,
        );
        let fill = if spec.hovered {
            palette::SUCCESS.with_alpha(0.32)
        } else {
            palette::SUCCESS.with_alpha(0.18)
        };
        list.rounded_rect(pill, [9.0; 4], fill);
        list.rounded_rect_border(pill, [9.0; 4], 1.0, palette::SUCCESS.with_alpha(0.50));
        let tx = round_px(pill.x + (pill.w - text_w) * 0.5, s) / s;
        let ty = round_px(pill.y + (pill.h - bp.height_px() as f32 / s) * 0.5, s) / s;
        ts.draw_paragraph(list, &bp, tx, ty);
        right_cursor = pill.x - 5.0;
    }

    let icon_sz = 12.0;
    let icon_y = snap_dp(row.y + (row.h - icon_sz) * 0.5, s);
    if spec.screen_sharing {
        let mut lp = Paragraph::new(Wrap::Words);
        lp.push("LIVE", TextStyle::sans_bold(9.5, palette::TEXT));
        lp.layout(ts, 44.0, s);
        let text_w = lp.max_line_width_px() / s;
        let pill_w = (text_w + 8.0).max(28.0);
        let pill_h = 15.0;
        let pill = snap_rect(
            Rect::new(
                right_cursor - pill_w,
                row.y + (row.h - pill_h) * 0.5,
                pill_w,
                pill_h,
            ),
            s,
        );
        list.rounded_rect(pill, [4.0; 4], palette::ERROR);
        let tx = round_px(pill.x + (pill.w - text_w) * 0.5, s) / s;
        let ty = round_px(pill.y + (pill.h - lp.height_px() as f32 / s) * 0.5, s) / s;
        ts.draw_paragraph(list, &lp, tx, ty);
        right_cursor = pill.x - 4.0;

        let ix = snap_dp(right_cursor - icon_sz, s);
        ts.draw_icon(
            list,
            icons,
            Icon::Monitor,
            Rect::new(ix, icon_y, icon_sz, icon_sz),
            palette::ERROR,
        );
        right_cursor = ix - 4.0;
    }
    if spec.camera_on {
        let ix = snap_dp(right_cursor - icon_sz, s);
        ts.draw_icon(
            list,
            icons,
            Icon::Video,
            Rect::new(ix, icon_y, icon_sz, icon_sz),
            palette::SUCCESS,
        );
        right_cursor = ix - 4.0;
    }
    if spec.deafened {
        let ix = snap_dp(right_cursor - icon_sz, s);
        ts.draw_icon(
            list,
            icons,
            Icon::HeadphonesOff,
            Rect::new(ix, icon_y, icon_sz, icon_sz),
            palette::ERROR,
        );
        right_cursor = ix - 4.0;
    }
    if spec.muted {
        let ix = snap_dp(right_cursor - icon_sz, s);
        ts.draw_icon(
            list,
            icons,
            Icon::MicOff,
            Rect::new(ix, icon_y, icon_sz, icon_sz),
            palette::ERROR,
        );
        right_cursor = ix - 4.0;
    }

    // Participant name in remaining space.
    let name_x = snap_dp(row.x + 20.0, s);
    let name_max_w = (right_cursor - name_x).max(20.0);
    let name_color = if spec.speaking || spec.is_self {
        palette::TEXT
    } else {
        palette::TEXT_SECONDARY
    };
    let name_style = if spec.speaking {
        TextStyle::sans_bold(12.0, name_color).ellipsis()
    } else {
        TextStyle::sans(12.0, name_color).ellipsis()
    };
    let mut np = Paragraph::new(Wrap::Words);
    np.push(spec.name, name_style);
    np.layout(ts, name_max_w, s);
    let ny = round_px(row.y + (row.h - np.height_px() as f32 / s) * 0.5, s) / s;
    ts.draw_paragraph(list, &np, name_x, ny);
}

fn draw_overflow_row(list: &mut DrawList, ts: &mut TextSystem, row: Rect, extra: usize, s: f32) {
    let label = format!("+{extra} ещё");
    let name_x = snap_dp(row.x + 20.0, s);
    let max_w = (row.right() - 8.0 - name_x).max(24.0);
    let mut p = Paragraph::new(Wrap::Words);
    p.push(
        &label,
        TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis(),
    );
    p.layout(ts, max_w, s);
    let py = round_px(row.y + (row.h - p.height_px() as f32 / s) * 0.5, s) / s;
    ts.draw_paragraph(list, &p, name_x, py);
}

fn non_empty_name(display_name: &str, username: Option<&str>) -> Option<String> {
    let trimmed = display_name.trim();
    if !trimmed.is_empty() {
        return Some(trimmed.to_string());
    }
    username
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use rudis_core::ui_contract::ActiveCallState;
    use rudis_proto::{ChatMemberDto, ChatMemberRole, UserDto, UserKind, UserSummaryDto};

    use super::*;

    fn make_user(id: Uuid, display_name: &str) -> UserDto {
        UserDto {
            id,
            username: Some(display_name.to_lowercase()),
            display_name: display_name.to_string(),
            kind: UserKind::Registered,
            is_admin: false,
            disabled_at: None,
            created_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }
    }

    fn make_participant(user_id: Uuid, state: CallParticipantState) -> CallParticipantDto {
        CallParticipantDto {
            user_id,
            state,
            muted: false,
            deafened: false,
            camera_on: false,
            joined_at: (state == CallParticipantState::Joined).then(Utc::now),
        }
    }

    fn make_call(
        chat_id: Uuid,
        kind: CallKind,
        status: CallStatus,
        started_by: Uuid,
        participants: Vec<CallParticipantDto>,
    ) -> CallSummaryDto {
        CallSummaryDto {
            id: Uuid::new_v4(),
            chat_id,
            kind,
            status,
            started_by,
            started_at: Utc::now(),
            participants,
        }
    }

    #[test]
    fn filters_only_joined_participants() {
        let chat_id = Uuid::new_v4();
        let u1 = Uuid::new_v4();
        let u2 = Uuid::new_v4();
        let u3 = Uuid::new_v4();
        let u4 = Uuid::new_v4();
        let call = make_call(
            chat_id,
            CallKind::Group,
            CallStatus::Active,
            u1,
            vec![
                make_participant(u1, CallParticipantState::Joined),
                make_participant(u2, CallParticipantState::Ringing),
                make_participant(u3, CallParticipantState::Declined),
                make_participant(u4, CallParticipantState::Left),
            ],
        );

        let joined = joined_participants(&call);
        assert_eq!(joined.len(), 1);
        assert_eq!(joined[0].user_id, u1);
        assert_eq!(joined_participant_count(&call), 1);
    }

    #[test]
    fn click_action_selects_join_accept_or_select_chat() {
        let me_id = Uuid::new_v4();
        let peer_id = Uuid::new_v4();
        let chat_id = Uuid::new_v4();

        let mut snapshot = AppStateSnapshot {
            me: Some(make_user(me_id, "Me")),
            ..Default::default()
        };

        // 1. Group Active where I am not joined -> JoinCall.
        let group_call = make_call(
            chat_id,
            CallKind::Group,
            CallStatus::Active,
            peer_id,
            vec![make_participant(peer_id, CallParticipantState::Joined)],
        );
        assert_eq!(
            click_action_for_call(&snapshot, &group_call),
            VoiceClickAction::JoinCall
        );
        let join_actions = actions_for_hit(&VoiceRowHit {
            chat_id,
            call_id: group_call.id,
            action: VoiceClickAction::JoinCall,
            rect: Rect::new(0.0, 0.0, 100.0, 24.0),
        });
        assert_eq!(
            join_actions,
            vec![
                UiAction::Core(CoreCommand::JoinCall {
                    call_id: group_call.id,
                    with_video: false,
                }),
                UiAction::Core(CoreCommand::SelectChat {
                    chat_id: Some(chat_id),
                }),
            ]
        );

        // 2. Incoming DM Ringing started by peer -> AcceptCall.
        let incoming_dm = make_call(
            chat_id,
            CallKind::Dm,
            CallStatus::Ringing,
            peer_id,
            vec![make_participant(peer_id, CallParticipantState::Joined)],
        );
        assert!(is_incoming_ringing_dm(&snapshot, &incoming_dm));
        assert_eq!(
            click_action_for_call(&snapshot, &incoming_dm),
            VoiceClickAction::AcceptCall
        );
        let accept_actions = actions_for_hit(&VoiceRowHit {
            chat_id,
            call_id: incoming_dm.id,
            action: VoiceClickAction::AcceptCall,
            rect: Rect::new(0.0, 0.0, 100.0, 24.0),
        });
        assert_eq!(
            accept_actions,
            vec![
                UiAction::Core(CoreCommand::AcceptCall {
                    call_id: incoming_dm.id,
                    with_video: false,
                }),
                UiAction::Core(CoreCommand::SelectChat {
                    chat_id: Some(chat_id),
                }),
            ]
        );

        // 3. Outgoing DM Ringing started by me -> SelectChat.
        let outgoing_dm = make_call(
            chat_id,
            CallKind::Dm,
            CallStatus::Ringing,
            me_id,
            vec![make_participant(peer_id, CallParticipantState::Ringing)],
        );
        assert!(!is_incoming_ringing_dm(&snapshot, &outgoing_dm));
        assert_eq!(
            click_action_for_call(&snapshot, &outgoing_dm),
            VoiceClickAction::SelectChat
        );

        // 4. Already joined via CallSummaryDto participants -> SelectChat.
        let already_joined_call = make_call(
            chat_id,
            CallKind::Group,
            CallStatus::Active,
            peer_id,
            vec![
                make_participant(peer_id, CallParticipantState::Joined),
                make_participant(me_id, CallParticipantState::Joined),
            ],
        );
        assert_eq!(
            click_action_for_call(&snapshot, &already_joined_call),
            VoiceClickAction::SelectChat
        );

        // 5. Already joined via snapshot.active_call -> SelectChat.
        snapshot.active_call = Some(ActiveCallState {
            call_id: group_call.id,
            chat_id,
            kind: CallKind::Group,
            status: CallStatus::Active,
            started_at: Utc::now(),
            connected: true,
            reconnecting: false,
            muted: false,
            deafened: false,
            camera_on: false,
            local_screen_share: None,
            participants: Vec::new(),
        });
        assert_eq!(
            click_action_for_call(&snapshot, &group_call),
            VoiceClickAction::SelectChat
        );
        let select_actions = actions_for_hit(&VoiceRowHit {
            chat_id,
            call_id: group_call.id,
            action: VoiceClickAction::SelectChat,
            rect: Rect::new(0.0, 0.0, 100.0, 24.0),
        });
        assert_eq!(
            select_actions,
            vec![UiAction::Core(CoreCommand::SelectChat {
                chat_id: Some(chat_id),
            })]
        );
    }

    #[test]
    fn resolves_participant_names_with_priority_and_fallback() {
        let chat_id = Uuid::new_v4();
        let me_id = Uuid::new_v4();
        let member_id = Uuid::new_v4();
        let dir_id = Uuid::new_v4();
        let unknown_id = Uuid::new_v4();

        let mut snapshot = AppStateSnapshot {
            me: Some(make_user(me_id, "My Name")),
            ..Default::default()
        };
        snapshot.chat_members.insert(
            chat_id,
            vec![
                ChatMemberDto {
                    user_id: me_id,
                    username: Some("me_member".to_string()),
                    display_name: "Me In Chat".to_string(),
                    kind: UserKind::Registered,
                    role: ChatMemberRole::Owner,
                    online: true,
                    joined_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
                ChatMemberDto {
                    user_id: member_id,
                    username: Some("alice".to_string()),
                    display_name: "Alice".to_string(),
                    kind: UserKind::Registered,
                    role: ChatMemberRole::Member,
                    online: true,
                    joined_at: Utc::now(),
                    last_seen_at: None,
                    avatar_hash: None,
                },
            ],
        );
        snapshot.directory_users.push(UserSummaryDto {
            id: member_id,
            username: Some("alice_dir".to_string()),
            display_name: "Alice Dir".to_string(),
            kind: UserKind::Registered,
            online: true,
            last_seen_at: None,
            avatar_hash: None,
        });
        snapshot.directory_users.push(UserSummaryDto {
            id: dir_id,
            username: Some("bob".to_string()),
            display_name: "Bob".to_string(),
            kind: UserKind::Registered,
            online: false,
            last_seen_at: None,
            avatar_hash: None,
        });

        assert_eq!(
            resolve_participant_name(&snapshot, chat_id, me_id),
            "My Name"
        );
        assert_eq!(
            resolve_participant_name(&snapshot, chat_id, member_id),
            "Alice"
        );
        assert_eq!(resolve_participant_name(&snapshot, chat_id, dir_id), "Bob");

        let fallback = resolve_participant_name(&snapshot, chat_id, unknown_id);
        let expected_prefix: String = unknown_id.to_string().chars().take(8).collect();
        assert_eq!(fallback, expected_prefix);
    }

    #[test]
    fn empty_or_ended_calls_produce_zero_height_and_no_hits() {
        let chat_id = Uuid::new_v4();
        let peer_id = Uuid::new_v4();
        let mut snapshot = AppStateSnapshot::default();

        // Empty participants in active group call.
        let empty_call = make_call(
            chat_id,
            CallKind::Group,
            CallStatus::Active,
            peer_id,
            Vec::new(),
        );
        snapshot.active_calls_by_chat.insert(chat_id, empty_call);
        assert_eq!(voice_section_height(&snapshot, chat_id), 0.0);

        let mut hits = Vec::new();
        let args = VoiceSectionArgs {
            chat_id,
            container_x: 0.0,
            container_w: 290.0,
            start_y: 100.0,
            viewport: Rect::new(0.0, 0.0, 290.0, 600.0),
            scale: 1.0,
        };
        assert_eq!(collect_voice_hits(&snapshot, args, &mut hits), 0.0);
        assert!(hits.is_empty());

        // Only Left/Declined participants.
        let left_only_call = make_call(
            chat_id,
            CallKind::Group,
            CallStatus::Active,
            peer_id,
            vec![
                make_participant(peer_id, CallParticipantState::Left),
                make_participant(Uuid::new_v4(), CallParticipantState::Declined),
            ],
        );
        snapshot
            .active_calls_by_chat
            .insert(chat_id, left_only_call);
        assert_eq!(voice_section_height(&snapshot, chat_id), 0.0);

        // Ended call even with Joined entry.
        let ended_call = make_call(
            chat_id,
            CallKind::Group,
            CallStatus::Ended,
            peer_id,
            vec![make_participant(peer_id, CallParticipantState::Joined)],
        );
        snapshot.active_calls_by_chat.insert(chat_id, ended_call);
        assert_eq!(voice_section_height(&snapshot, chat_id), 0.0);
    }

    #[test]
    fn caps_visible_rows_and_hit_tests_correctly() {
        let chat_id = Uuid::new_v4();
        let participants: Vec<CallParticipantDto> = (0..9)
            .map(|_| make_participant(Uuid::new_v4(), CallParticipantState::Joined))
            .collect();
        let starter = participants[0].user_id;
        let call = make_call(
            chat_id,
            CallKind::Group,
            CallStatus::Active,
            starter,
            participants,
        );
        let call_id = call.id;

        let mut snapshot = AppStateSnapshot::default();
        snapshot.active_calls_by_chat.insert(chat_id, call);

        let expected_rows = MAX_VISIBLE_PARTICIPANTS + 1;
        let expected_h = expected_rows as f32 * VOICE_ROW_HEIGHT_DP + VOICE_LIST_BOTTOM_GAP_DP;
        assert_eq!(voice_section_height(&snapshot, chat_id), expected_h);

        let mut hits = Vec::new();
        let args = VoiceSectionArgs {
            chat_id,
            container_x: 0.0,
            container_w: 290.0,
            start_y: 100.0,
            viewport: Rect::new(0.0, 0.0, 290.0, 600.0),
            scale: 1.0,
        };
        let collected_h = collect_voice_hits(&snapshot, args, &mut hits);
        assert_eq!(collected_h, expected_h);
        assert_eq!(hits.len(), expected_rows);

        let hit = hit_test_voice(&hits, 50.0, 110.0).expect("should hit first voice row");
        assert_eq!(hit.chat_id, chat_id);
        assert_eq!(hit.call_id, call_id);
        assert_eq!(hit.action, VoiceClickAction::JoinCall);
        assert!(hit_test_voice(&hits, 5.0, 110.0).is_none());
    }
}
