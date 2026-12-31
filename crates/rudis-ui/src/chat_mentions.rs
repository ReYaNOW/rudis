//! `@mention` composer autocomplete trigger, candidate filtering, popup state/renderer,
//! inline mention tokenization, and `mentions_me` predicate.

use rudis_core::ui_contract::AppStateSnapshot;
use rudis_draw::{DrawList, Rect, palette};
use rudis_proto::{ChatMemberDto, UserDto};
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::KeyCode;
use crate::avatar_cache::{
    AvatarTextureCache, UserAvatarSpec, draw_user_avatar, resolve_user_avatar_hash,
};
use crate::chat_overlays::InlineToken;
use crate::widgets::{
    draw_card_with_fill, rect_contains, round_px, safe_scale, snap_dp, snap_rect,
};

const POPUP_MAX_VISIBLE_ROWS: usize = 6;
const MAX_MENTION_CANDIDATES: usize = POPUP_MAX_VISIBLE_ROWS;
const POPUP_ROW_H_DP: f32 = 34.0;
const POPUP_PAD_DP: f32 = 6.0;

/// Active `@query` trigger detected immediately before the composer cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionTrigger {
    /// Byte offset of `@` in the composer value.
    pub start_byte: usize,
    /// Byte offset of the cursor (end of the query to replace).
    pub end_byte: usize,
    /// Query substring after `@` up to the cursor.
    pub query: String,
}

/// Candidate member displayed inside the `@mention` autocomplete popup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionCandidate {
    pub user_id: Uuid,
    pub username: Option<String>,
    pub display_name: String,
    pub online: bool,
    pub avatar_hash: Option<String>,
}

impl MentionCandidate {
    /// Formats the text inserted into the composer when this candidate is chosen.
    #[must_use]
    pub fn insertion_text(&self) -> String {
        if let Some(username) = self.username.as_deref().filter(|u| !u.trim().is_empty()) {
            format!("@{} ", username.trim())
        } else {
            format!("@{} ", self.display_name.trim())
        }
    }
}

/// Result of routing a `KeyDown` event to [`MentionPopupState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MentionKeyOutcome {
    Ignored,
    Consumed,
    Insert(MentionTrigger, MentionCandidate),
}

/// Result of routing a left mouse button press to [`MentionPopupState`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MentionMouseOutcome {
    Ignored,
    Consumed,
    Insert(MentionTrigger, MentionCandidate),
}

/// Local UI state for the composer `@mention` autocomplete popover.
#[derive(Clone, Debug, Default)]
pub struct MentionPopupState {
    pub trigger: Option<MentionTrigger>,
    pub candidates: Vec<MentionCandidate>,
    pub selected_index: usize,
    pub hovered_index: Option<usize>,
    dismissed_at_start: Option<usize>,
    pub popup_rect: Option<Rect>,
    pub row_rects: Vec<Rect>,
}

impl MentionPopupState {
    /// Returns `true` when the popup has an active trigger and at least one candidate.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.trigger.is_some() && !self.candidates.is_empty()
    }

    /// Resets popup state completely (e.g. on chat switch, submit, or session reset).
    pub fn clear(&mut self) {
        self.trigger = None;
        self.candidates.clear();
        self.selected_index = 0;
        self.hovered_index = None;
        self.dismissed_at_start = None;
        self.popup_rect = None;
        self.row_rects.clear();
    }

    /// Recomputes trigger and filtered candidates from the current composer text and cursor.
    pub fn sync_with_composer(
        &mut self,
        text: &str,
        cursor_byte: usize,
        members: &[ChatMemberDto],
        me_id: Option<Uuid>,
    ) {
        let Some(trigger) = detect_mention_trigger(text, cursor_byte) else {
            self.clear();
            return;
        };

        if self.dismissed_at_start == Some(trigger.start_byte) {
            self.trigger = None;
            self.candidates.clear();
            self.popup_rect = None;
            self.row_rects.clear();
            return;
        }

        self.dismissed_at_start = None;
        let candidates = filter_mention_candidates(members, &trigger.query, me_id);
        if candidates.is_empty() {
            self.trigger = None;
            self.candidates.clear();
            self.selected_index = 0;
            self.hovered_index = None;
            self.popup_rect = None;
            self.row_rects.clear();
            return;
        }

        self.selected_index = self.selected_index.min(candidates.len().saturating_sub(1));
        self.trigger = Some(trigger);
        self.candidates = candidates;
    }

    /// Handles `Up`/`Down`/`Tab`/`Enter`/`Escape` while the popup is open.
    pub fn handle_key_down(&mut self, key: KeyCode) -> MentionKeyOutcome {
        if !self.is_open() {
            return MentionKeyOutcome::Ignored;
        }
        let len = self.candidates.len();
        match key {
            KeyCode::Up => {
                self.selected_index = if self.selected_index == 0 {
                    len.saturating_sub(1)
                } else {
                    self.selected_index - 1
                };
                MentionKeyOutcome::Consumed
            }
            KeyCode::Down => {
                self.selected_index = (self.selected_index + 1) % len;
                MentionKeyOutcome::Consumed
            }
            KeyCode::Tab | KeyCode::Enter => {
                let Some(trigger) = self.trigger.clone() else {
                    return MentionKeyOutcome::Ignored;
                };
                let Some(candidate) = self.candidates.get(self.selected_index).cloned() else {
                    return MentionKeyOutcome::Ignored;
                };
                self.clear();
                MentionKeyOutcome::Insert(trigger, candidate)
            }
            KeyCode::Escape => {
                self.dismissed_at_start = self.trigger.as_ref().map(|t| t.start_byte);
                self.trigger = None;
                self.candidates.clear();
                self.hovered_index = None;
                self.popup_rect = None;
                self.row_rects.clear();
                MentionKeyOutcome::Consumed
            }
            _ => MentionKeyOutcome::Ignored,
        }
    }

    /// Updates hovered row; returns `true` when pointer lies inside the popup.
    pub fn handle_mouse_move(&mut self, x_dp: f32, y_dp: f32) -> bool {
        if !self.is_open() {
            self.hovered_index = None;
            return false;
        }
        self.hovered_index = self
            .row_rects
            .iter()
            .position(|r| rect_contains(*r, x_dp, y_dp));
        if let Some(idx) = self.hovered_index {
            self.selected_index = idx;
        }
        self.popup_rect
            .is_some_and(|r| rect_contains(r, x_dp, y_dp))
    }

    /// Handles a left-click on a popup row.
    pub fn handle_mouse_down(&mut self, x_dp: f32, y_dp: f32) -> MentionMouseOutcome {
        if !self.is_open() {
            return MentionMouseOutcome::Ignored;
        }
        if let Some(idx) = self
            .row_rects
            .iter()
            .position(|r| rect_contains(*r, x_dp, y_dp))
            && let (Some(trigger), Some(candidate)) =
                (self.trigger.clone(), self.candidates.get(idx).cloned())
        {
            self.clear();
            return MentionMouseOutcome::Insert(trigger, candidate);
        }
        if self
            .popup_rect
            .is_some_and(|r| rect_contains(r, x_dp, y_dp))
        {
            return MentionMouseOutcome::Consumed;
        }
        MentionMouseOutcome::Ignored
    }

    /// Returns `true` if `pointer` hovers any clickable candidate row.
    #[must_use]
    pub fn is_pointer_over_row(&self, pointer: Option<(f32, f32)>) -> bool {
        let Some((x, y)) = pointer else {
            return false;
        };
        self.is_open() && self.row_rects.iter().any(|r| rect_contains(*r, x, y))
    }

    /// Renders the `@mention` autocomplete popover above `anchor_rect` with pixel-snapped geometry.
    pub fn render(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        avatars: &mut AvatarTextureCache,
        snapshot: &AppStateSnapshot,
        anchor_rect: Rect,
    ) {
        self.popup_rect = None;
        self.row_rects.clear();
        if !self.is_open() {
            return;
        }

        let s = safe_scale(list.scale());
        let visible_count = self.candidates.len().min(POPUP_MAX_VISIBLE_ROWS);
        let popup_w = anchor_rect.w.clamp(220.0, 340.0);
        let popup_h = visible_count as f32 * POPUP_ROW_H_DP + POPUP_PAD_DP * 2.0;
        let popup_x = snap_dp(anchor_rect.x, s);
        let popup_y = snap_dp((anchor_rect.y - popup_h - 6.0).max(8.0), s);
        let popup_rect = snap_rect(Rect::new(popup_x, popup_y, popup_w, popup_h), s);

        draw_card_with_fill(list, popup_rect, 10.0, palette::SURFACE, palette::BORDER, s);

        let av_size = 22.0;
        let row_x = snap_dp(popup_rect.x + POPUP_PAD_DP, s);
        let row_w = (popup_rect.w - POPUP_PAD_DP * 2.0).max(40.0);

        for (idx, cand) in self.candidates.iter().take(visible_count).enumerate() {
            let row_y = snap_dp(popup_rect.y + POPUP_PAD_DP + idx as f32 * POPUP_ROW_H_DP, s);
            let row_rect = snap_rect(Rect::new(row_x, row_y, row_w, POPUP_ROW_H_DP), s);

            if idx == self.selected_index {
                list.rounded_rect(row_rect, [6.0; 4], palette::ACCENT.with_alpha(0.30));
            } else if self.hovered_index == Some(idx) {
                list.rounded_rect(row_rect, [6.0; 4], palette::BORDER.with_alpha(0.45));
            }

            let av_y = snap_dp(row_rect.y + (row_rect.h - av_size) * 0.5, s);
            let av_rect = snap_rect(Rect::new(row_rect.x + 8.0, av_y, av_size, av_size), s);
            let av_hash = cand.avatar_hash.as_deref().or_else(|| {
                resolve_user_avatar_hash(snapshot, snapshot.selected_chat_id, cand.user_id)
            });
            draw_user_avatar(
                list,
                ts,
                avatars,
                snapshot,
                UserAvatarSpec {
                    rect: av_rect,
                    display_name: &cand.display_name,
                    user_id: cand.user_id,
                    avatar_hash: av_hash,
                    is_group: false,
                    scale: s,
                },
            );

            if cand.online {
                let dot = snap_rect(
                    Rect::new(av_rect.right() - 6.0, av_rect.bottom() - 6.0, 7.0, 7.0),
                    s,
                );
                list.rounded_rect(dot, [3.5; 4], palette::SUCCESS);
            }

            let text_x = snap_dp(av_rect.right() + 10.0, s);
            let text_w = (row_rect.right() - 8.0 - text_x).max(20.0);
            let mut para = Paragraph::new(Wrap::Words);
            para.push(
                &cand.display_name,
                TextStyle::sans_bold(13.5, palette::TEXT).ellipsis(),
            );
            if let Some(username) = cand.username.as_deref().filter(|u| !u.trim().is_empty()) {
                para.push(
                    &format!("  @{username}"),
                    TextStyle::sans(12.0, palette::TEXT_MUTED).ellipsis(),
                );
            }
            para.layout(ts, text_w, s);
            let text_h = para.height_px() as f32 / s;
            let text_y = round_px(row_rect.y + ((row_rect.h - text_h) * 0.5).max(0.0), s) / s;
            ts.draw_paragraph(list, &para, text_x, text_y);

            self.row_rects.push(row_rect);
        }

        self.popup_rect = Some(popup_rect);
    }
}

/// Detects an active `@query` mention trigger immediately before `cursor_byte`.
///
/// Requires `@` to be at the start of the string or preceded by whitespace,
/// preventing false positives on email addresses like `user@example.com`.
#[must_use]
pub fn detect_mention_trigger(text: &str, cursor_byte: usize) -> Option<MentionTrigger> {
    let mut cursor = cursor_byte.min(text.len());
    while cursor > 0 && !text.is_char_boundary(cursor) {
        cursor -= 1;
    }

    let prefix = &text[..cursor];
    for (idx, ch) in prefix.char_indices().rev() {
        if ch == '@' {
            let prev_char = text[..idx].chars().next_back();
            if prev_char.is_none_or(char::is_whitespace) {
                return Some(MentionTrigger {
                    start_byte: idx,
                    end_byte: cursor,
                    query: text[idx + 1..cursor].to_string(),
                });
            }
            return None;
        }
        if ch.is_whitespace() {
            return None;
        }
    }
    None
}

/// Filters and ranks chat members matching `query` (case-insensitive) by `username`
/// and `display_name`. Prefix username matches rank first, followed by display name
/// matches; `me_id` is ordered last.
#[must_use]
pub fn filter_mention_candidates(
    members: &[ChatMemberDto],
    query: &str,
    me_id: Option<Uuid>,
) -> Vec<MentionCandidate> {
    let q = query.to_lowercase();
    let mut scored: Vec<(bool, u8, String, MentionCandidate)> = Vec::new();

    for member in members {
        let uname_lower = member.username.as_deref().map(str::to_lowercase);
        let dname_lower = member.display_name.to_lowercase();
        let rank = if q.is_empty() {
            if uname_lower.as_deref().is_some_and(|u| !u.is_empty()) {
                0
            } else {
                1
            }
        } else if uname_lower.as_deref().is_some_and(|u| u.starts_with(&q)) {
            0
        } else if dname_lower.starts_with(&q) {
            1
        } else if uname_lower.as_deref().is_some_and(|u| u.contains(&q)) {
            2
        } else if dname_lower.contains(&q) {
            3
        } else {
            continue;
        };

        let is_me = me_id == Some(member.user_id);
        scored.push((
            is_me,
            rank,
            dname_lower,
            MentionCandidate {
                user_id: member.user_id,
                username: member.username.clone(),
                display_name: member.display_name.clone(),
                online: member.online,
                avatar_hash: member.avatar_hash.clone(),
            },
        ));
    }

    scored.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    scored
        .into_iter()
        .take(MAX_MENTION_CANDIDATES)
        .map(|(_, _, _, cand)| cand)
        .collect()
}

/// Replaces `trigger.start_byte..trigger.end_byte` in `text` with `candidate.insertion_text()`
/// and returns `(new_text, new_cursor_byte)`.
#[must_use]
pub fn apply_mention_insertion(
    text: &str,
    trigger: &MentionTrigger,
    candidate: &MentionCandidate,
) -> (String, usize) {
    let insertion = candidate.insertion_text();
    let start = trigger.start_byte.min(text.len());
    let end = trigger.end_byte.min(text.len()).max(start);
    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return (text.to_string(), text.len());
    }
    let mut out = String::with_capacity(text.len().saturating_sub(end - start) + insertion.len());
    out.push_str(&text[..start]);
    out.push_str(&insertion);
    let new_cursor = out.len();
    out.push_str(&text[end..]);
    (out, new_cursor)
}

fn is_mention_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.')
}

fn is_email_local_char(ch: char) -> bool {
    is_mention_char(ch)
}

/// Splits a plain-text segment into [`InlineToken::Plain`] and [`InlineToken::Mention`] tokens,
/// ignoring email addresses such as `user@example.com`.
pub fn push_text_with_mentions(segment: &str, out: &mut Vec<InlineToken>) {
    let mut cursor = 0;
    let mut plain_start = 0;

    while cursor < segment.len() {
        let rest = &segment[cursor..];
        if let Some(after_at) = rest.strip_prefix('@') {
            let before_ok = segment[..cursor]
                .chars()
                .next_back()
                .is_none_or(|c| !is_email_local_char(c));
            if before_ok {
                let raw_len: usize = after_at
                    .chars()
                    .take_while(|&c| is_mention_char(c))
                    .map(char::len_utf8)
                    .sum();
                let handle_len = after_at[..raw_len].trim_end_matches('.').len();
                if handle_len > 0 {
                    if plain_start < cursor {
                        out.push(InlineToken::Plain(segment[plain_start..cursor].to_string()));
                    }
                    let mention_end = cursor + 1 + handle_len;
                    out.push(InlineToken::Mention(
                        segment[cursor..mention_end].to_string(),
                    ));
                    cursor = mention_end;
                    plain_start = cursor;
                    continue;
                }
            }
        }
        if let Some(ch) = rest.chars().next() {
            cursor += ch.len_utf8();
        } else {
            break;
        }
    }

    if plain_start < segment.len() {
        out.push(InlineToken::Plain(segment[plain_start..].to_string()));
    }
}

fn body_mentions_handle(body: &str, handle: &str) -> bool {
    let trimmed = handle.trim();
    if trimmed.is_empty() {
        return false;
    }
    let body_lower = body.to_lowercase();
    let needle = format!("@{}", trimmed.to_lowercase());
    let mut search_from = 0;
    while let Some(rel) = body_lower[search_from..].find(&needle) {
        let start = search_from + rel;
        let end = start + needle.len();
        let before_ok = body_lower[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_email_local_char(c));
        let tail_raw_len: usize = body_lower[end..]
            .chars()
            .take_while(|&c| is_mention_char(c))
            .map(char::len_utf8)
            .sum();
        let after_ok = body_lower[end..end + tail_raw_len]
            .trim_end_matches('.')
            .is_empty();
        if before_ok && after_ok {
            return true;
        }
        search_from = start + 1;
        while search_from < body_lower.len() && !body_lower.is_char_boundary(search_from) {
            search_from += 1;
        }
    }
    false
}

/// Returns `true` if `body` explicitly `@mentions` the current user (`me.username`,
/// or `me.display_name` when `me.username` is absent) with word-boundary checks.
#[must_use]
pub fn mentions_me(body: &str, me: Option<&UserDto>) -> bool {
    let Some(me) = me else {
        return false;
    };
    if let Some(username) = me.username.as_deref().filter(|u| !u.trim().is_empty()) {
        return body_mentions_handle(body, username);
    }
    body_mentions_handle(body, &me.display_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use rudis_proto::{ChatMemberRole, UserKind};

    fn make_member(user_id: Uuid, username: Option<&str>, display_name: &str) -> ChatMemberDto {
        ChatMemberDto {
            user_id,
            username: username.map(str::to_string),
            display_name: display_name.to_string(),
            kind: if username.is_some() {
                UserKind::Registered
            } else {
                UserKind::Guest
            },
            role: ChatMemberRole::Member,
            online: true,
            joined_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }
    }

    fn make_user(username: Option<&str>, display_name: &str) -> UserDto {
        UserDto {
            id: Uuid::new_v4(),
            username: username.map(str::to_string),
            display_name: display_name.to_string(),
            kind: if username.is_some() {
                UserKind::Registered
            } else {
                UserKind::Guest
            },
            is_admin: false,
            disabled_at: None,
            created_at: Utc::now(),
            last_seen_at: None,
            avatar_hash: None,
        }
    }

    #[test]
    fn trigger_detects_at_start_and_after_space() {
        assert_eq!(
            detect_mention_trigger("@ali", 4),
            Some(MentionTrigger {
                start_byte: 0,
                end_byte: 4,
                query: "ali".to_string(),
            })
        );
        let s = "Привет @ал";
        assert_eq!(
            detect_mention_trigger(s, s.len()),
            Some(MentionTrigger {
                start_byte: "Привет ".len(),
                end_byte: s.len(),
                query: "ал".to_string(),
            })
        );
    }

    #[test]
    fn trigger_ignores_email_addresses() {
        let s = "Пиши на user@example.com";
        assert_eq!(detect_mention_trigger(s, s.len()), None);
        let s2 = "a@b.c";
        assert_eq!(detect_mention_trigger(s2, s2.len()), None);
    }

    #[test]
    fn filter_supports_cyrillic_display_name_and_orders_me_last() {
        let me_id = Uuid::new_v4();
        let alice_id = Uuid::new_v4();
        let guest_id = Uuid::new_v4();
        let members = vec![
            make_member(me_id, Some("me_alice"), "Алиса Я"),
            make_member(guest_id, None, "Алексей"),
            make_member(alice_id, Some("alice"), "Алиса"),
        ];

        let filtered = filter_mention_candidates(&members, "ал", Some(me_id));
        assert_eq!(filtered.len(), 3);
        assert_eq!(filtered[0].display_name, "Алексей");
        assert_eq!(filtered[1].display_name, "Алиса");
        assert_eq!(filtered[2].user_id, me_id);
        assert_eq!(filtered[0].insertion_text(), "@Алексей ");
        assert_eq!(filtered[1].insertion_text(), "@alice ");
    }

    #[test]
    fn insert_mention_in_middle_of_text_preserves_suffix() {
        let text = "Привет, @ал как дела?";
        let cursor = "Привет, @ал".len();
        let trigger = detect_mention_trigger(text, cursor).expect("trigger");
        let cand = MentionCandidate {
            user_id: Uuid::new_v4(),
            username: Some("alice".to_string()),
            display_name: "Алиса".to_string(),
            online: true,
            avatar_hash: None,
        };
        let (new_text, new_cursor) = apply_mention_insertion(text, &trigger, &cand);
        assert_eq!(new_text, "Привет, @alice  как дела?");
        assert_eq!(new_cursor, "Привет, @alice ".len());
    }

    #[test]
    fn mentions_me_positive_and_negative_cases() {
        let alice = make_user(Some("alice"), "Алиса");
        assert!(mentions_me("Привет, @alice!", Some(&alice)));
        assert!(mentions_me("@ALICE заходи в голос", Some(&alice)));
        assert!(!mentions_me("Напиши @alice_bob", Some(&alice)));
        assert!(!mentions_me("Почта foo@alice.com", Some(&alice)));
        assert!(!mentions_me("Просто привет", Some(&alice)));

        let guest = make_user(None, "Иван Петров");
        assert!(mentions_me("Эй, @иван петров!", Some(&guest)));
        assert!(!mentions_me("Эй, @Иван Петрович!", Some(&guest)));
    }

    #[test]
    fn tokenize_mentions_skips_emails() {
        let mut tokens = Vec::new();
        push_text_with_mentions("Привет @alice, почта user@example.com и @Боб!", &mut tokens);
        assert_eq!(
            tokens,
            vec![
                InlineToken::Plain("Привет ".to_string()),
                InlineToken::Mention("@alice".to_string()),
                InlineToken::Plain(", почта user@example.com и ".to_string()),
                InlineToken::Mention("@Боб".to_string()),
                InlineToken::Plain("!".to_string()),
            ]
        );
    }

    #[test]
    fn mentions_support_dots_in_usernames_and_strip_trailing_periods() {
        let mut tokens = Vec::new();
        push_text_with_mentions("Привет @ivan.petrov! И @alice.", &mut tokens);
        assert_eq!(
            tokens,
            vec![
                InlineToken::Plain("Привет ".to_string()),
                InlineToken::Mention("@ivan.petrov".to_string()),
                InlineToken::Plain("! И ".to_string()),
                InlineToken::Mention("@alice".to_string()),
                InlineToken::Plain(".".to_string()),
            ]
        );

        let ivan_petrov = make_user(Some("ivan.petrov"), "Иван Петров");
        let ivan = make_user(Some("ivan"), "Иван");
        let alice = make_user(Some("alice"), "Алиса");

        assert!(mentions_me("Привет @ivan.petrov!", Some(&ivan_petrov)));
        assert!(mentions_me("Привет @ivan.petrov.", Some(&ivan_petrov)));
        assert!(mentions_me("Привет @alice.", Some(&alice)));
        assert!(!mentions_me("Привет @ivan.petrov!", Some(&ivan)));
    }
}
