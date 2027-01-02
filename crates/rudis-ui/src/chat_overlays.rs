//! Markdown & strict HTTP/HTTPS link parser, RBAC message predicates (Spec §4.3),
//! vendored 64-emoji set, attachment helpers, and chat feed popovers/overlays
//! (attach menu, emoji picker, full-screen image viewer, file cards).

use rudis_core::ui_contract::{AppStateSnapshot, ChatSummaryView};
use rudis_draw::{Color, DrawList, Rect, TextureId, palette};
use rudis_proto::{AttachmentDto, AttachmentKind, ChatKind, ChatMemberRole, MessageDto, UserDto};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use url::Url;
use uuid::Uuid;

use crate::avatar_cache::{
    AvatarTextureCache, UserAvatarSpec, draw_user_avatar, resolve_dm_peer_avatar,
};
use crate::chat_feed::{ChatFeedLayout, HoverActionKind};
use crate::gif_emoji_picker::draw_composer_gif_button;
use crate::members_search::resolve_sender_name;
use crate::sidebar::{IconPillStyle, draw_icon_pill, draw_icon_pill_sized};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, TextInput, apply_pointer_cursor, apply_text_cursor,
    draw_button, draw_card_with_fill, rect_contains, round_px, safe_scale, snap_dp, snap_rect,
};
use crate::{UiCursor, Viewport};

/// Clickable controls inside the chat feed and its overlays for hover tracking.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChatButton {
    HeaderVoice,
    HeaderVideo,
    HeaderSearch,
    HeaderMembers,
    EmptyNewDm,
    EmptyNewGroup,
    Attach,
    AttachPhoto,
    AttachFile,
    Gif,
    Emoji,
    BannerClose,
    ViewerSave,
    ViewerClose,
    HoverAction(Uuid, HoverActionKind),
}

pub(crate) fn hit_chat_button(layout: &ChatFeedLayout, x: f32, y: f32) -> Option<ChatButton> {
    let opt_hits = [
        (layout.header_voice_rect, ChatButton::HeaderVoice),
        (layout.header_video_rect, ChatButton::HeaderVideo),
        (layout.header_search_rect, ChatButton::HeaderSearch),
        (layout.header_members_rect, ChatButton::HeaderMembers),
        (layout.banner_close_rect, ChatButton::BannerClose),
    ];
    for (rect, btn) in opt_hits {
        if rect.is_some_and(|r| rect_contains(r, x, y)) {
            return Some(btn);
        }
    }
    if let Some(hit) = layout
        .hover_actions
        .iter()
        .find(|h| rect_contains(h.rect, x, y))
    {
        return Some(ChatButton::HoverAction(hit.message_id, hit.kind));
    }
    for (r, btn) in [
        (layout.attach_btn_rect, ChatButton::Attach),
        (layout.gif_btn_rect, ChatButton::Gif),
        (layout.emoji_btn_rect, ChatButton::Emoji),
    ] {
        if rect_contains(r, x, y) {
            return Some(btn);
        }
    }
    None
}

pub(crate) fn hit_viewer_button(layout: &ChatFeedLayout, x: f32, y: f32) -> Option<ChatButton> {
    if layout
        .viewer_save_rect
        .is_some_and(|r| rect_contains(r, x, y))
    {
        Some(ChatButton::ViewerSave)
    } else if layout
        .viewer_close_rect
        .is_some_and(|r| rect_contains(r, x, y))
    {
        Some(ChatButton::ViewerClose)
    } else {
        None
    }
}

pub(crate) fn hit_attach_button(layout: &ChatFeedLayout, x: f32, y: f32) -> Option<ChatButton> {
    if layout
        .attach_photo_rect
        .is_some_and(|r| rect_contains(r, x, y))
    {
        Some(ChatButton::AttachPhoto)
    } else if layout
        .attach_file_rect
        .is_some_and(|r| rect_contains(r, x, y))
    {
        Some(ChatButton::AttachFile)
    } else if rect_contains(layout.attach_btn_rect, x, y) {
        Some(ChatButton::Attach)
    } else {
        None
    }
}

pub(crate) fn hit_empty_button(layout: &ChatFeedLayout, x: f32, y: f32) -> Option<ChatButton> {
    if layout
        .banner_close_rect
        .is_some_and(|r| rect_contains(r, x, y))
    {
        Some(ChatButton::BannerClose)
    } else if layout
        .empty_new_dm_rect
        .is_some_and(|r| rect_contains(r, x, y))
    {
        Some(ChatButton::EmptyNewDm)
    } else if layout
        .empty_new_group_rect
        .is_some_and(|r| rect_contains(r, x, y))
    {
        Some(ChatButton::EmptyNewGroup)
    } else {
        None
    }
}

/// Measures the minimum logical width (dp) needed for [`draw_button`] to fit
/// `label` (plus optional 16 dp icon and 8 dp gap) on a single line without
/// overflowing or wrapping.
pub(crate) fn measure_button_width(
    ts: &mut TextSystem,
    label: &str,
    has_icon: bool,
    is_primary: bool,
    min_w: f32,
    scale: f32,
) -> f32 {
    let s = safe_scale(scale);
    let icon_w = if has_icon { 16.0 } else { 0.0 };
    let gap = if has_icon && !label.is_empty() {
        8.0
    } else {
        0.0
    };
    let text_w = if label.is_empty() {
        0.0
    } else {
        let style = if is_primary {
            TextStyle::sans_bold(14.0, palette::TEXT)
        } else {
            TextStyle::sans(14.0, palette::TEXT)
        };
        let mut p = Paragraph::new(Wrap::Words);
        p.push(label, style);
        p.layout(ts, 10_000.0, s);
        (p.max_line_width_px() / s).ceil()
    };
    (icon_w + gap + text_w + 26.0).ceil().max(min_w)
}

/// Image texture and natural pixel dimensions passed to the lightbox viewer.
pub(crate) struct ViewerImage {
    pub tex_id: TextureId,
    pub src_w: u32,
    pub src_h: u32,
    pub allow_upscale: bool,
}

/// Shared drawing handles passed to chat header and overlay renderers.
pub(crate) struct OverlayDrawCtx<'a> {
    pub list: &'a mut DrawList,
    pub ts: &'a mut TextSystem,
    pub icons: &'a mut IconRasterizer,
    pub avatars: &'a mut AvatarTextureCache,
}

/// Computes an aspect-fit, centered destination rectangle inside `avail` for an
/// image of `(src_w, src_h)` pixels. When `allow_upscale` is `false`, images
/// smaller than `avail` are kept at 1:1 physical pixel size instead of being
/// stretched.
pub(crate) fn fit_image_rect(
    avail: Rect,
    src_w: u32,
    src_h: u32,
    allow_upscale: bool,
    scale: f32,
) -> Rect {
    let s = safe_scale(scale);
    if src_w == 0 || src_h == 0 || avail.w <= 0.0 || avail.h <= 0.0 {
        return snap_rect(avail, s);
    }
    let nat_w = src_w as f32 / s;
    let nat_h = src_h as f32 / s;
    let raw_fit = (avail.w / nat_w).min(avail.h / nat_h);
    let fit = if allow_upscale {
        raw_fit
    } else {
        raw_fit.min(1.0)
    };
    let draw_w = (nat_w * fit).clamp(1.0, avail.w);
    let draw_h = (nat_h * fit).clamp(1.0, avail.h);
    let dx = avail.x + (avail.w - draw_w) * 0.5;
    let dy = avail.y + (avail.h - draw_h) * 0.5;
    snap_rect(Rect::new(dx, dy, draw_w, draw_h), s)
}

/// Exact 64 vendored emojis matching `crates/rudis-text/assets/emoji/manifest.txt`.
pub const VENDORED_EMOJIS: [&str; 64] = [
    "😀", "😃", "😄", "😁", "😅", "😂", "🤣", "😊", "🙂", "😉", "😍", "🥰", "😘", "😋", "😎", "🤩",
    "🤔", "🤨", "😐", "🙄", "😮", "😲", "😳", "🥺", "😢", "😭", "😤", "😡", "🤯", "😴", "🤮", "🥳",
    "👍", "👎", "👏", "🙌", "🙏", "🤝", "👌", "💪", "❤️", "🧡", "💛", "💚", "💙", "💜", "💔", "💯",
    "🔥", "✨", "⭐", "🎉", "🎊", "💡", "⚡", "🚀", "✅", "❌", "❓", "❗", "👀", "☕", "🍕", "🎵",
];

/// RBAC §4.3: editing is permitted only for an active member who authored the
/// message and only while the message is not deleted.
pub fn can_edit_message(
    me: Option<&UserDto>,
    my_role: Option<ChatMemberRole>,
    msg: &MessageDto,
) -> bool {
    let Some(me) = me else {
        return false;
    };
    my_role.is_some() && msg.deleted_at.is_none() && msg.sender_id == me.id
}

/// RBAC §4.3: deleting is permitted for an active member on a non-deleted
/// message if they are the author, the group owner, or a server admin.
pub fn can_delete_message(
    me: Option<&UserDto>,
    my_role: Option<ChatMemberRole>,
    msg: &MessageDto,
) -> bool {
    let Some(me) = me else {
        return false;
    };
    my_role.is_some()
        && msg.deleted_at.is_none()
        && (msg.sender_id == me.id || my_role == Some(ChatMemberRole::Owner) || me.is_admin)
}

/// Validates that `candidate` is strictly an `http://` or `https://` URL with a
/// host. Any other scheme (`file://`, `smb://`, `ms-msdt:`, `javascript:`, etc.)
/// is rejected.
pub fn is_safe_http_url(candidate: &str) -> bool {
    let Ok(parsed) = Url::parse(candidate) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
}

/// Parsed top-level block of a message body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MessageBlock {
    Text(Vec<InlineToken>),
    CodeBlock { lang: Option<String>, code: String },
}

/// Parsed inline token inside a text block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InlineToken {
    Plain(String),
    Bold(String),
    InlineCode(String),
    Link(String),
    Mention(String),
}

/// Parses fenced code blocks, inline code, `**bold**`, and strict `http`/`https`
/// links from a message body.
pub fn parse_message_blocks(body: &str) -> Vec<MessageBlock> {
    let mut blocks = Vec::new();
    let mut rest = body;

    while !rest.is_empty() {
        if let Some(fence_pos) = rest.find("```") {
            let before = &rest[..fence_pos];
            if !before.trim().is_empty() {
                blocks.push(MessageBlock::Text(parse_inline_tokens(
                    before.trim_end_matches('\n'),
                )));
            }
            let after_open = &rest[fence_pos + 3..];
            if let Some(close_pos) = after_open.find("```") {
                let inner = &after_open[..close_pos];
                let (lang, code) = split_fence_header(inner);
                blocks.push(MessageBlock::CodeBlock {
                    lang,
                    code: code.to_string(),
                });
                rest = after_open[close_pos + 3..].trim_start_matches('\n');
            } else {
                blocks.push(MessageBlock::Text(parse_inline_tokens(rest)));
                break;
            }
        } else {
            blocks.push(MessageBlock::Text(parse_inline_tokens(rest)));
            break;
        }
    }

    if blocks.is_empty() {
        blocks.push(MessageBlock::Text(vec![InlineToken::Plain(String::new())]));
    }
    blocks
}

fn split_fence_header(inner: &str) -> (Option<String>, &str) {
    if let Some(nl) = inner.find('\n') {
        let first = inner[..nl].trim();
        let code = inner[nl + 1..].trim_end_matches('\n');
        let lang = if !first.is_empty()
            && first.len() <= 24
            && first
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            Some(first.to_string())
        } else {
            None
        };
        (lang, code)
    } else {
        (None, inner.trim())
    }
}

fn parse_inline_tokens(text: &str) -> Vec<InlineToken> {
    let mut tokens = Vec::new();
    let mut plain_buf = String::new();
    let bytes = text.as_bytes();
    let mut i = 0;

    let flush_plain = |buf: &mut String, out: &mut Vec<InlineToken>| {
        if !buf.is_empty() {
            push_text_with_safe_links(buf, out);
            buf.clear();
        }
    };

    while i < bytes.len() {
        if bytes[i] == b'`'
            && let Some(end_rel) = text[i + 1..].find('`')
            && end_rel > 0
        {
            flush_plain(&mut plain_buf, &mut tokens);
            tokens.push(InlineToken::InlineCode(
                text[i + 1..i + 1 + end_rel].to_string(),
            ));
            i = i + 1 + end_rel + 1;
            continue;
        }
        if text[i..].starts_with("**")
            && let Some(end_rel) = text[i + 2..].find("**")
            && end_rel > 0
        {
            flush_plain(&mut plain_buf, &mut tokens);
            tokens.push(InlineToken::Bold(text[i + 2..i + 2 + end_rel].to_string()));
            i = i + 2 + end_rel + 2;
            continue;
        }
        if let Some(ch) = text[i..].chars().next() {
            plain_buf.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    flush_plain(&mut plain_buf, &mut tokens);
    tokens
}

fn push_text_with_safe_links(segment: &str, out: &mut Vec<InlineToken>) {
    let mut cursor = 0;
    let mut plain_start = 0;

    while cursor < segment.len() {
        let rest = &segment[cursor..];
        let is_http = rest.starts_with("http://") || rest.starts_with("https://");
        if is_http {
            let end_rel = rest
                .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\''))
                .unwrap_or(rest.len());
            let raw = &rest[..end_rel];
            let trimmed = raw.trim_end_matches(['.', ',', ';', ')', '!', '?']);
            if is_safe_http_url(trimmed) {
                if plain_start < cursor {
                    crate::chat_mentions::push_text_with_mentions(
                        &segment[plain_start..cursor],
                        out,
                    );
                }
                out.push(InlineToken::Link(trimmed.to_string()));
                cursor += trimmed.len();
                plain_start = cursor;
                continue;
            }
        }
        if let Some(ch) = rest.chars().next() {
            cursor += ch.len_utf8();
        } else {
            break;
        }
    }

    if plain_start < segment.len() {
        crate::chat_mentions::push_text_with_mentions(&segment[plain_start..], out);
    }
}

pub(crate) fn render_chat_header(
    layout: &mut ChatFeedLayout,
    hovered_btn: Option<ChatButton>,
    draw: OverlayDrawCtx<'_>,
    snapshot: &AppStateSnapshot,
    chat: Option<&ChatSummaryView>,
    area: Rect,
) {
    let OverlayDrawCtx {
        list,
        ts,
        icons,
        avatars,
    } = draw;
    let s = safe_scale(list.scale());
    let header_h = 52.0;
    let header = snap_rect(Rect::new(area.x, area.y, area.w, header_h), s);
    list.rect(header, Color::hex(0x282A36));
    list.rect(
        snap_rect(Rect::new(header.x, header.bottom() - 1.0, header.w, 1.0), s),
        palette::BORDER,
    );

    let title = chat.map(|c| c.title.as_str()).unwrap_or("Чат");
    let chat_id = chat.map(|c| c.id).unwrap_or_else(Uuid::nil);
    let is_group = chat.is_some_and(|c| c.kind == ChatKind::Group);
    let (av_user_id, av_hash) = match chat {
        Some(c) if c.kind == ChatKind::Dm => resolve_dm_peer_avatar(snapshot, c),
        _ => (chat_id, None),
    };

    let av = snap_rect(Rect::new(header.x + 16.0, header.y + 10.0, 32.0, 32.0), s);
    draw_user_avatar(
        list,
        ts,
        avatars,
        snapshot,
        UserAvatarSpec {
            rect: av,
            display_name: title,
            user_id: av_user_id,
            avatar_hash: av_hash,
            is_group,
            scale: s,
        },
    );

    let btn_h = 30.0;
    let btn_gap = 6.0;
    let btn_y = snap_dp(header.y + (header_h - btn_h) * 0.5, s);
    let text_x = snap_dp(av.right() + 12.0, s);

    let full_members_w = measure_button_width(ts, "Участники", true, false, 108.0, s);
    let full_search_w = measure_button_width(ts, "Поиск", true, false, 82.0, s);
    let full_video_w = measure_button_width(ts, "Видео", true, false, 82.0, s);
    let full_voice_w = measure_button_width(ts, "Голос", true, false, 80.0, s);
    let full_btns_w = full_members_w + full_search_w + full_video_w + full_voice_w + btn_gap * 3.0;
    let full_btns_left = header.right() - 14.0 - full_btns_w;
    let compact_buttons = (full_btns_left - 10.0 - text_x) < 120.0;

    let (voice_w, video_w, search_w, members_w) = if compact_buttons {
        (32.0, 32.0, 32.0, 32.0)
    } else {
        (full_voice_w, full_video_w, full_search_w, full_members_w)
    };

    let members_r = snap_rect(
        Rect::new(header.right() - 14.0 - members_w, btn_y, members_w, btn_h),
        s,
    );
    let search_r = snap_rect(
        Rect::new(members_r.x - btn_gap - search_w, btn_y, search_w, btn_h),
        s,
    );
    let video_r = snap_rect(
        Rect::new(search_r.x - btn_gap - video_w, btn_y, video_w, btn_h),
        s,
    );
    let voice_r = snap_rect(
        Rect::new(video_r.x - btn_gap - voice_w, btn_y, voice_w, btn_h),
        s,
    );

    layout.header_members_rect = Some(members_r);
    layout.header_search_rect = Some(search_r);
    layout.header_video_rect = Some(video_r);
    layout.header_voice_rect = Some(voice_r);

    let text_w = (voice_r.x - 10.0 - text_x).max(0.0);
    if text_w >= 8.0 {
        let mut tp = Paragraph::new(Wrap::Words);
        tp.push(title, TextStyle::sans_bold(14.5, palette::TEXT).ellipsis());
        tp.layout(ts, text_w, s);
        ts.draw_paragraph(list, &tp, text_x, snap_dp(header.y + 9.0, s));

        let subtitle = if let Some(c) = chat {
            if c.kind == ChatKind::Group {
                let online_count = snapshot
                    .chat_members
                    .get(&c.id)
                    .map(|ms| {
                        ms.iter()
                            .filter(|m| m.online || snapshot.online_user_ids.contains(&m.user_id))
                            .count()
                    })
                    .unwrap_or(0);
                format!("{} участн. · {} онлайн", c.member_count, online_count)
            } else if c.peer_online
                || c.peer_user_id
                    .is_some_and(|uid| snapshot.online_user_ids.contains(&uid))
            {
                "В сети".to_string()
            } else {
                "Не в сети".to_string()
            }
        } else {
            String::new()
        };
        if !subtitle.is_empty() {
            let mut sp = Paragraph::new(Wrap::Words);
            sp.push(
                &subtitle,
                TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis(),
            );
            sp.layout(ts, text_w, s);
            ts.draw_paragraph(list, &sp, text_x, snap_dp(header.y + 28.0, s));
        }
    }

    for (rect, btn_id, label, icon) in [
        (voice_r, ChatButton::HeaderVoice, "Голос", Icon::Phone),
        (video_r, ChatButton::HeaderVideo, "Видео", Icon::Video),
        (search_r, ChatButton::HeaderSearch, "Поиск", Icon::Search),
        (
            members_r,
            ChatButton::HeaderMembers,
            "Участники",
            Icon::Users,
        ),
    ] {
        draw_button(
            list,
            ts,
            icons,
            rect,
            Button {
                label: if compact_buttons { "" } else { label },
                icon: Some(icon),
                style: ButtonStyle::Ghost,
                state: ButtonState {
                    hovered: hovered_btn == Some(btn_id),
                    ..ButtonState::default()
                },
            },
            s,
        );
    }
}

pub(crate) fn render_no_chat_selected(
    layout: &mut ChatFeedLayout,
    hovered_btn: Option<ChatButton>,
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    area: Rect,
    local_error: Option<&str>,
) {
    let s = safe_scale(list.scale());
    let dm_min = measure_button_width(ts, "Новый диалог", true, true, 140.0, s);
    let grp_min = measure_button_width(ts, "Новая группа", true, false, 140.0, s);
    let min_card_w = (dm_min + grp_min + 44.0).max(380.0);
    let cw = min_card_w.min((area.w - 40.0).max(200.0));
    let ch = 186.0;
    let card = snap_rect(
        Rect::new(
            area.x + (area.w - cw) * 0.5,
            area.y + (area.h - ch) * 0.5,
            cw,
            ch,
        ),
        s,
    );

    if let Some(err) = local_error.map(str::trim).filter(|e| !e.is_empty()) {
        let br = snap_rect(
            Rect::new(card.x, (card.y - 36.0).max(area.y + 12.0), card.w, 26.0),
            s,
        );
        draw_card_with_fill(list, br, 6.0, palette::SURFACE, palette::BORDER, s);
        let tx = snap_dp(br.x + 10.0, s);
        let tw = (br.w - 38.0).max(40.0);
        let mut bp = Paragraph::new(Wrap::Words);
        bp.push(err, TextStyle::sans(12.0, palette::ERROR).ellipsis());
        bp.layout(ts, tw, s);
        ts.draw_paragraph(list, &bp, tx, snap_dp(br.y + 5.0, s));

        let close_r = snap_rect(Rect::new(br.right() - 22.0, br.y + 3.0, 20.0, 20.0), s);
        layout.banner_close_rect = Some(close_r);
        let close_hovered = hovered_btn == Some(ChatButton::BannerClose);
        draw_icon_pill(
            list,
            ts,
            icons,
            close_r,
            Icon::Close,
            IconPillStyle {
                hovered: close_hovered,
                pressed: false,
                color: if close_hovered {
                    palette::TEXT
                } else {
                    palette::TEXT_MUTED
                },
            },
        );
    }

    draw_card_with_fill(list, card, 14.0, palette::SURFACE, palette::BORDER, s);

    let icon_box = snap_rect(
        Rect::new(card.x + (card.w - 40.0) * 0.5, card.y + 20.0, 40.0, 40.0),
        s,
    );
    list.rounded_rect(icon_box, [12.0; 4], palette::ACCENT.with_alpha(0.22));
    ts.draw_icon(
        list,
        icons,
        Icon::Send,
        snap_rect(
            Rect::new(icon_box.x + 10.0, icon_box.y + 10.0, 20.0, 20.0),
            s,
        ),
        palette::ACCENT_FOCUS,
    );

    let mut tp = Paragraph::new(Wrap::Words);
    tp.push(
        "Выберите чат или начните новый",
        TextStyle::sans_bold(15.0, palette::TEXT),
    );
    tp.layout(ts, (card.w - 32.0).max(60.0), s);
    let tx = round_px(card.x + (card.w - tp.max_line_width_px() / s) * 0.5, s) / s;
    ts.draw_paragraph(list, &tp, tx, snap_dp(card.y + 72.0, s));

    let mut sp = Paragraph::new(Wrap::Words);
    sp.push(
        "Все сообщения и звонки защищены и синхронизируются с сервером",
        TextStyle::sans(12.5, palette::TEXT_MUTED),
    );
    sp.layout(ts, (card.w - 40.0).max(60.0), s);
    let sx = round_px(card.x + (card.w - sp.max_line_width_px() / s) * 0.5, s) / s;
    ts.draw_paragraph(list, &sp, sx, snap_dp(card.y + 98.0, s));

    let btn_w = ((card.w - 44.0) * 0.5).max(110.0);
    let btn_y = snap_dp(card.bottom() - 48.0, s);
    let dm_r = snap_rect(Rect::new(card.x + 16.0, btn_y, btn_w, 34.0), s);
    let grp_r = snap_rect(Rect::new(dm_r.right() + 12.0, btn_y, btn_w, 34.0), s);
    layout.empty_new_dm_rect = Some(dm_r);
    layout.empty_new_group_rect = Some(grp_r);

    draw_button(
        list,
        ts,
        icons,
        dm_r,
        Button {
            label: "Новый диалог",
            icon: Some(Icon::Plus),
            style: ButtonStyle::Primary,
            state: ButtonState {
                hovered: hovered_btn == Some(ChatButton::EmptyNewDm),
                ..ButtonState::default()
            },
        },
        s,
    );
    draw_button(
        list,
        ts,
        icons,
        grp_r,
        Button {
            label: "Новая группа",
            icon: Some(Icon::Users),
            style: ButtonStyle::Secondary,
            state: ButtonState {
                hovered: hovered_btn == Some(ChatButton::EmptyNewGroup),
                ..ButtonState::default()
            },
        },
        s,
    );
}

pub(crate) fn render_attach_menu(
    layout: &mut ChatFeedLayout,
    hovered_btn: Option<ChatButton>,
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
) {
    let s = safe_scale(list.scale());
    let photo_w = measure_button_width(ts, "Фото (WebP)", true, false, 160.0, s);
    let file_w = measure_button_width(ts, "Как файл", true, false, 160.0, s);
    let menu_w = (photo_w.max(file_w) + 12.0).max(196.0);
    let menu_h = 84.0;
    let anchor = layout.attach_btn_rect;
    let card = snap_rect(
        Rect::new(anchor.x, (anchor.y - menu_h - 6.0).max(8.0), menu_w, menu_h),
        s,
    );
    draw_card_with_fill(list, card, 10.0, palette::SURFACE, palette::BORDER, s);

    let photo_r = snap_rect(
        Rect::new(card.x + 6.0, card.y + 6.0, card.w - 12.0, 34.0),
        s,
    );
    let file_r = snap_rect(
        Rect::new(card.x + 6.0, photo_r.bottom() + 4.0, card.w - 12.0, 34.0),
        s,
    );
    layout.attach_photo_rect = Some(photo_r);
    layout.attach_file_rect = Some(file_r);

    draw_button(
        list,
        ts,
        icons,
        photo_r,
        Button {
            label: "Фото (WebP)",
            icon: Some(Icon::Image),
            style: ButtonStyle::Ghost,
            state: ButtonState {
                hovered: hovered_btn == Some(ChatButton::AttachPhoto),
                ..ButtonState::default()
            },
        },
        s,
    );
    draw_button(
        list,
        ts,
        icons,
        file_r,
        Button {
            label: "Как файл",
            icon: Some(Icon::File),
            style: ButtonStyle::Ghost,
            state: ButtonState {
                hovered: hovered_btn == Some(ChatButton::AttachFile),
                ..ButtonState::default()
            },
        },
        s,
    );
}

pub(crate) fn render_image_viewer_shell(
    layout: &mut ChatFeedLayout,
    hovered_btn: Option<ChatButton>,
    draw: OverlayDrawCtx<'_>,
    name: &str,
    img: Option<ViewerImage>,
    viewport: Viewport,
) {
    let OverlayDrawCtx {
        list, ts, icons, ..
    } = draw;
    let s = safe_scale(viewport.scale);
    let vw = viewport.width_dp();
    let vh = viewport.height_dp();
    list.rect(
        Rect::new(0.0, 0.0, vw, vh),
        Color::hex(0x090A0E).with_alpha(0.82),
    );

    let box_w = (vw - 120.0).clamp(240.0, 960.0);
    let box_h = (vh - 120.0).clamp(200.0, 680.0);
    let card = snap_rect(
        Rect::new((vw - box_w) * 0.5, (vh - box_h) * 0.5, box_w, box_h),
        s,
    );
    draw_card_with_fill(list, card, 12.0, palette::SURFACE, palette::BORDER, s);

    let close_r = snap_rect(Rect::new(card.right() - 40.0, card.y + 10.0, 28.0, 28.0), s);
    let save_w = measure_button_width(ts, "Скачать", true, false, 96.0, s);
    let save_r = snap_rect(
        Rect::new(close_r.x - 8.0 - save_w, card.y + 10.0, save_w, 28.0),
        s,
    );
    layout.viewer_card_rect = Some(card);
    layout.viewer_close_rect = Some(close_r);
    layout.viewer_save_rect = Some(save_r);

    let mut np = Paragraph::new(Wrap::Words);
    np.push(name, TextStyle::sans_bold(14.0, palette::TEXT).ellipsis());
    np.layout(ts, (save_r.x - card.x - 24.0).max(60.0), s);
    ts.draw_paragraph(
        list,
        &np,
        snap_dp(card.x + 16.0, s),
        snap_dp(card.y + 14.0, s),
    );

    draw_button(
        list,
        ts,
        icons,
        save_r,
        Button {
            label: "Скачать",
            icon: Some(Icon::Download),
            style: ButtonStyle::Secondary,
            state: ButtonState {
                hovered: hovered_btn == Some(ChatButton::ViewerSave),
                ..ButtonState::default()
            },
        },
        s,
    );
    draw_icon_pill(
        list,
        ts,
        icons,
        close_r,
        Icon::Close,
        IconPillStyle {
            hovered: hovered_btn == Some(ChatButton::ViewerClose),
            pressed: false,
            color: if hovered_btn == Some(ChatButton::ViewerClose) {
                palette::TEXT
            } else {
                palette::TEXT_SECONDARY
            },
        },
    );

    let img_area = snap_rect(
        Rect::new(card.x + 16.0, card.y + 48.0, card.w - 32.0, card.h - 64.0),
        s,
    );
    list.rounded_rect(img_area, [8.0; 4], palette::CODE_BG);
    if let Some(vimg) = img {
        let dst = fit_image_rect(img_area, vimg.src_w, vimg.src_h, vimg.allow_upscale, s);
        let radius = 8.0f32.min(dst.w * 0.5).min(dst.h * 0.5);
        list.image(dst, vimg.tex_id, [0.0, 0.0, 1.0, 1.0], radius, 1.0);
    }
}

pub(crate) fn render_file_card(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    att: &AttachmentDto,
    rect: Rect,
    hovered: bool,
) {
    let s = safe_scale(list.scale());
    let (fill, border) = if hovered {
        (Color::hex(0x3B3E4D), palette::ACCENT_FOCUS)
    } else {
        (palette::SURFACE, palette::BORDER)
    };
    draw_card_with_fill(list, rect, 10.0, fill, border, s);
    let icon_r = snap_rect(
        Rect::new(rect.x + 12.0, rect.y + (rect.h - 20.0) * 0.5, 20.0, 20.0),
        s,
    );
    ts.draw_icon(list, icons, Icon::File, icon_r, palette::TEXT_SECONDARY);

    let dl_r = snap_rect(
        Rect::new(
            rect.right() - 32.0,
            rect.y + (rect.h - 20.0) * 0.5,
            20.0,
            20.0,
        ),
        s,
    );
    ts.draw_icon(list, icons, Icon::Download, dl_r, palette::TEXT_SECONDARY);

    let tx = snap_dp(icon_r.right() + 10.0, s);
    let tw = (dl_r.x - 8.0 - tx).max(40.0);
    let mut np = Paragraph::new(Wrap::Words);
    np.push(
        &att.original_filename,
        TextStyle::sans_bold(12.5, palette::TEXT).ellipsis(),
    );
    np.layout(ts, tw, s);
    ts.draw_paragraph(list, &np, tx, snap_dp(rect.y + 10.0, s));

    let sub = format!("{} · Оригинал · Скачать", format_bytes(att.size_bytes));
    let mut sp = Paragraph::new(Wrap::Words);
    sp.push(&sub, TextStyle::sans(11.0, palette::TEXT_MUTED).ellipsis());
    sp.layout(ts, tw, s);
    ts.draw_paragraph(list, &sp, tx, snap_dp(rect.y + 29.0, s));
}

pub(crate) fn image_preview_size(att: &AttachmentDto) -> (f32, f32) {
    let max_w = 300.0f32;
    let max_h = 200.0f32;
    if let (Some(w), Some(h)) = (att.width, att.height)
        && w > 0
        && h > 0
    {
        let aspect = w as f32 / h as f32;
        if aspect >= max_w / max_h {
            return (max_w, (max_w / aspect).clamp(96.0, max_h));
        }
        return ((max_h * aspect).clamp(120.0, max_w), max_h);
    }
    (260.0, 156.0)
}

/// Maximum interval in seconds between two consecutive messages from the same
/// author to be visually grouped together (Discord-style 5-minute window).
pub const MESSAGE_GROUP_WINDOW_SECS: i64 = 300;

/// Returns `true` when `msg` should be visually grouped under `prev`
/// (same author, within 5 minutes, and `msg` is not a reply).
pub fn is_message_grouped(prev: Option<&MessageDto>, msg: &MessageDto) -> bool {
    let Some(prev) = prev else {
        return false;
    };
    if msg.reply_to_id.is_some() {
        return false;
    }
    if prev.sender_id != msg.sender_id {
        return false;
    }
    let dt = msg.created_at.signed_duration_since(prev.created_at);
    dt >= chrono::Duration::zero() && dt < chrono::Duration::seconds(MESSAGE_GROUP_WINDOW_SECS)
}

pub(crate) fn estimate_message_height(msg: &MessageDto, is_grouped: bool) -> f32 {
    let mut h = if is_grouped { 6.0 } else { 34.0 };
    if !is_grouped && msg.reply_to_id.is_some() {
        h += 22.0;
    }
    let lines = (msg.body.len() / 84 + msg.body.matches('\n').count() + 1).min(24) as f32;
    h += lines * 21.0;
    if msg.body.contains("```") {
        h += 26.0;
    }
    if !msg.attachments.is_empty() {
        let has_image = msg
            .attachments
            .iter()
            .any(|a| a.kind == AttachmentKind::Image);
        h += if has_image { 166.0 } else { 62.0 };
    }
    if !msg.reactions.is_empty() {
        h += 28.0;
    }
    if is_grouped { h.max(34.0) } else { h.max(46.0) }
}

fn is_gif_attachment(att: &AttachmentDto) -> bool {
    att.kind == AttachmentKind::Image
        && (att.mime_type.eq_ignore_ascii_case("image/gif")
            || att.original_filename.to_ascii_lowercase().ends_with(".gif"))
}

pub(crate) fn format_reply_preview(msg: &MessageDto) -> (Option<Icon>, String) {
    if msg.deleted_at.is_some() {
        return (None, "Сообщение удалено".to_string());
    }
    if !msg.body.trim().is_empty() {
        let collapsed = msg
            .body
            .replace("\r\n", "\n")
            .split(['\n', '\r'])
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        return (None, collapsed);
    }
    if msg.attachments.is_empty() {
        return (None, "Вложение".to_string());
    }
    if msg.attachments.iter().all(is_gif_attachment) {
        return (Some(Icon::Image), "GIF".to_string());
    }
    if msg
        .attachments
        .iter()
        .all(|a| a.kind == AttachmentKind::Image)
    {
        let label = if msg.attachments.len() == 1 {
            "Изображение".to_string()
        } else {
            format!("Изображения ({})", msg.attachments.len())
        };
        return (Some(Icon::Image), label);
    }
    if msg
        .attachments
        .iter()
        .all(|a| a.kind == AttachmentKind::File)
    {
        let label = match msg.attachments.as_slice() {
            [att] => {
                let name = att.original_filename.trim();
                if name.is_empty() {
                    "Файл".to_string()
                } else {
                    format!("Файл: {name}")
                }
            }
            atts => format!("Файлы ({})", atts.len()),
        };
        return (Some(Icon::File), label);
    }
    (None, "Вложение".to_string())
}

pub(crate) fn find_attachment(snapshot: &AppStateSnapshot, att_id: Uuid) -> Option<&AttachmentDto> {
    snapshot
        .messages
        .iter()
        .flat_map(|m| m.attachments.iter())
        .find(|a| a.id == att_id)
}

pub(crate) fn format_bytes(bytes: i64) -> String {
    rudis_core::format_human_bytes(bytes.max(0) as u64)
}

pub(crate) struct ComposerRenderState<'a> {
    pub layout: &'a mut ChatFeedLayout,
    pub composer: &'a mut TextInput,
    pub local_error: Option<&'a str>,
    pub status_banner: Option<&'a str>,
    pub reply_to: Option<Uuid>,
    pub editing_message_id: Option<Uuid>,
    pub attach_menu_open: bool,
    pub gif_picker_open: bool,
    pub emoji_picker_open: bool,
    pub hovered_btn: Option<ChatButton>,
    pub in_flight_uploads: usize,
}

pub(crate) fn composer_banner_info(
    local_error: Option<&str>,
    status_banner: Option<&str>,
    editing_message_id: Option<Uuid>,
    reply_to: Option<Uuid>,
    snapshot: &AppStateSnapshot,
    chat_id: Uuid,
    in_flight_uploads: usize,
) -> Option<(Option<Icon>, String, Color)> {
    if let Some(err) = local_error {
        Some((None, err.to_string(), palette::ERROR))
    } else if let Some(banner) = status_banner.map(str::trim).filter(|s| !s.is_empty()) {
        Some((None, banner.to_string(), palette::ERROR))
    } else if editing_message_id.is_some() {
        Some((
            None,
            "Редактирование сообщения".to_string(),
            palette::TEXT_SECONDARY,
        ))
    } else if let Some(reply_id) = reply_to {
        let (icon, text) = snapshot
            .messages
            .iter()
            .find(|m| m.id == reply_id)
            .map(|m| {
                let who = resolve_sender_name(snapshot, chat_id, m.sender_id);
                let (icon, preview) = format_reply_preview(m);
                (icon, format!("Ответ: {who} — {preview}"))
            })
            .unwrap_or_else(|| (None, "Ответ: сообщение".to_string()));
        Some((icon, text, palette::TEXT_SECONDARY))
    } else {
        let pending_count = snapshot
            .pending_uploads
            .iter()
            .filter(|a| a.chat_id == chat_id)
            .count();
        if pending_count > 0 && in_flight_uploads > 0 {
            Some((
                None,
                format!("Прикреплено файлов: {pending_count} (загрузка: {in_flight_uploads}…)"),
                palette::TEXT_SECONDARY,
            ))
        } else if pending_count > 0 {
            Some((
                None,
                format!("Прикреплено файлов: {pending_count}"),
                palette::TEXT_SECONDARY,
            ))
        } else if in_flight_uploads > 0 {
            Some((
                None,
                format!("Загрузка файлов: {in_flight_uploads}…"),
                palette::TEXT_SECONDARY,
            ))
        } else {
            None
        }
    }
}

pub(crate) fn render_composer_bar(
    state: ComposerRenderState<'_>,
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    snapshot: &AppStateSnapshot,
    chat_id: Uuid,
    rect: Rect,
) {
    let s = safe_scale(list.scale());
    list.rect(rect, palette::BG);
    list.rect(
        snap_rect(Rect::new(rect.x, rect.y, rect.w, 1.0), s),
        palette::BORDER,
    );

    let banner_y = rect.y + 8.0;
    let banner_info = composer_banner_info(
        state.local_error,
        state.status_banner,
        state.editing_message_id,
        state.reply_to,
        snapshot,
        chat_id,
        state.in_flight_uploads,
    );

    let has_banner = banner_info.is_some();
    if let Some((icon_opt, txt, txt_color)) = banner_info {
        let br = snap_rect(
            Rect::new(rect.x + 16.0, banner_y, (rect.w - 32.0).max(80.0), 24.0),
            s,
        );
        draw_card_with_fill(list, br, 6.0, palette::SURFACE, palette::BORDER, s);
        let (tx, tw) = if let Some(icon) = icon_opt {
            let ir = snap_rect(Rect::new(br.x + 8.0, br.y + 5.0, 14.0, 14.0), s);
            ts.draw_icon(list, icons, icon, ir, txt_color);
            (snap_dp(br.x + 26.0, s), (br.w - 54.0).max(40.0))
        } else {
            (snap_dp(br.x + 8.0, s), (br.w - 36.0).max(40.0))
        };
        let mut bp = Paragraph::new(Wrap::Words);
        bp.push(&txt, TextStyle::sans(12.0, txt_color).ellipsis());
        bp.layout(ts, tw, s);
        ts.draw_paragraph(list, &bp, tx, snap_dp(br.y + 4.0, s));

        let close_r = snap_rect(Rect::new(br.right() - 22.0, br.y + 2.0, 20.0, 20.0), s);
        state.layout.banner_close_rect = Some(close_r);
        let close_hovered = state.hovered_btn == Some(ChatButton::BannerClose);
        draw_icon_pill(
            list,
            ts,
            icons,
            close_r,
            Icon::Close,
            IconPillStyle {
                hovered: close_hovered,
                pressed: false,
                color: if close_hovered {
                    palette::TEXT
                } else {
                    palette::TEXT_MUTED
                },
            },
        );
    }

    let pad_x = 10.0;
    let pad_y = 9.0;
    let gap = 6.0;
    let icon_btn_sz = 34.0;
    let content_top = if has_banner { rect.y + 32.0 } else { rect.y };
    let input_top = snap_dp(content_top + pad_y, s);
    let input_h = (rect.bottom() - pad_y - input_top).max(icon_btn_sz);
    let icon_btn_y = snap_dp(input_top + input_h - icon_btn_sz, s);

    let attach_r = snap_rect(
        Rect::new(rect.x + pad_x, icon_btn_y, icon_btn_sz, icon_btn_sz),
        s,
    );
    let emoji_r = snap_rect(
        Rect::new(
            rect.right() - pad_x - icon_btn_sz,
            icon_btn_y,
            icon_btn_sz,
            icon_btn_sz,
        ),
        s,
    );
    let gif_r = snap_rect(
        Rect::new(
            emoji_r.x - gap - icon_btn_sz,
            icon_btn_y,
            icon_btn_sz,
            icon_btn_sz,
        ),
        s,
    );
    let input_x = attach_r.right() + gap;
    let input_w = (gif_r.x - gap - input_x).max(80.0);
    let input_r = snap_rect(Rect::new(input_x, input_top, input_w, input_h), s);

    state.layout.attach_btn_rect = attach_r;
    state.layout.composer_input_rect = input_r;
    state.layout.gif_btn_rect = gif_r;
    state.layout.emoji_btn_rect = emoji_r;

    let attach_hovered = state.attach_menu_open || state.hovered_btn == Some(ChatButton::Attach);
    draw_icon_pill_sized(
        list,
        ts,
        icons,
        attach_r,
        Icon::Clip,
        (18.0, 8.0),
        IconPillStyle {
            hovered: attach_hovered,
            pressed: false,
            color: if attach_hovered {
                palette::TEXT
            } else {
                palette::TEXT_SECONDARY
            },
        },
    );
    state.composer.render(list, ts, input_r, s);
    draw_composer_gif_button(
        list,
        ts,
        gif_r,
        state.gif_picker_open,
        state.hovered_btn == Some(ChatButton::Gif),
        s,
    );
    let emoji_hovered = state.emoji_picker_open || state.hovered_btn == Some(ChatButton::Emoji);
    draw_icon_pill_sized(
        list,
        ts,
        icons,
        emoji_r,
        Icon::Smile,
        (18.0, 8.0),
        IconPillStyle {
            hovered: emoji_hovered,
            pressed: false,
            color: if emoji_hovered {
                palette::TEXT
            } else {
                palette::TEXT_SECONDARY
            },
        },
    );
}

pub(crate) fn chat_feed_desired_cursor(
    layout: &ChatFeedLayout,
    pointer: Option<(f32, f32)>,
) -> UiCursor {
    let mut cursor = UiCursor::Default;
    for rect in [
        layout.empty_new_dm_rect,
        layout.empty_new_group_rect,
        layout.header_voice_rect,
        layout.header_video_rect,
        layout.header_search_rect,
        layout.header_members_rect,
        layout.banner_close_rect,
    ]
    .into_iter()
    .flatten()
    {
        apply_pointer_cursor(rect, pointer, false, &mut cursor);
    }
    apply_text_cursor(layout.composer_input_rect, pointer, &mut cursor);
    for rect in [
        layout.attach_btn_rect,
        layout.gif_btn_rect,
        layout.emoji_btn_rect,
    ] {
        apply_pointer_cursor(rect, pointer, false, &mut cursor);
    }
    if pointer.is_some_and(|(x, y)| rect_contains(layout.feed_viewport_rect, x, y)) {
        for hit in &layout.hover_actions {
            apply_pointer_cursor(hit.rect, pointer, false, &mut cursor);
        }
        for (rect, _) in &layout.link_hits {
            apply_pointer_cursor(*rect, pointer, false, &mut cursor);
        }
        for (_, _, rect) in &layout.reaction_hits {
            apply_pointer_cursor(*rect, pointer, false, &mut cursor);
        }
        for hit in &layout.gif_star_hits {
            apply_pointer_cursor(hit.rect, pointer, false, &mut cursor);
        }
        for (_, rect) in &layout.image_hits {
            apply_pointer_cursor(*rect, pointer, false, &mut cursor);
        }
        for (_, _, rect) in &layout.file_hits {
            apply_pointer_cursor(*rect, pointer, false, &mut cursor);
        }
        for (_, rect) in &layout.outbox_retry_hits {
            apply_pointer_cursor(*rect, pointer, false, &mut cursor);
        }
        for rect in &layout.own_avatar_hits {
            apply_pointer_cursor(*rect, pointer, false, &mut cursor);
        }
    }
    cursor
}

pub(crate) fn chat_overlays_desired_cursor(
    layout: &ChatFeedLayout,
    image_viewer_open: bool,
    emoji_picker_open: bool,
    attach_menu_open: bool,
    pointer: Option<(f32, f32)>,
) -> UiCursor {
    let mut cursor = UiCursor::Default;
    if image_viewer_open {
        if let Some(rect) = layout.viewer_save_rect {
            apply_pointer_cursor(rect, pointer, false, &mut cursor);
        }
        if let Some(rect) = layout.viewer_close_rect {
            apply_pointer_cursor(rect, pointer, false, &mut cursor);
        }
        return cursor;
    }
    if emoji_picker_open {
        for (_, rect) in &layout.emoji_cells {
            apply_pointer_cursor(*rect, pointer, false, &mut cursor);
        }
        return cursor;
    }
    if attach_menu_open {
        if let Some(rect) = layout.attach_photo_rect {
            apply_pointer_cursor(rect, pointer, false, &mut cursor);
        }
        if let Some(rect) = layout.attach_file_rect {
            apply_pointer_cursor(rect, pointer, false, &mut cursor);
        }
    }
    cursor
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use super::*;

    fn sample_msg(body: &str, attachments: Vec<AttachmentDto>, deleted: bool) -> MessageDto {
        MessageDto {
            id: Uuid::new_v4(),
            chat_id: Uuid::new_v4(),
            seq: 1,
            sender_id: Uuid::new_v4(),
            client_msg_id: Uuid::new_v4(),
            reply_to_id: None,
            body: body.to_string(),
            attachments,
            reactions: Vec::new(),
            created_at: Utc::now(),
            edited_at: None,
            deleted_at: deleted.then(Utc::now),
        }
    }

    fn sample_att(kind: AttachmentKind, filename: &str, mime_type: &str) -> AttachmentDto {
        AttachmentDto {
            id: Uuid::new_v4(),
            chat_id: Uuid::new_v4(),
            uploader_id: Uuid::new_v4(),
            kind,
            original_filename: filename.to_string(),
            mime_type: mime_type.to_string(),
            size_bytes: 1024,
            width: None,
            height: None,
            thumbhash: None,
            sha256: None,
            source_gif_key: None,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn format_reply_preview_covers_text_deleted_and_attachments() {
        assert_eq!(
            format_reply_preview(&sample_msg("Привет", vec![], false)),
            (None, "Привет".to_string())
        );
        assert_eq!(
            format_reply_preview(&sample_msg(
                "  строка 1\r\nстрока 2\n  строка 3  ",
                vec![],
                false
            )),
            (None, "строка 1 строка 2 строка 3".to_string())
        );
        assert_eq!(
            format_reply_preview(&sample_msg(
                "текст",
                vec![sample_att(AttachmentKind::Image, "a.gif", "image/gif")],
                true
            )),
            (None, "Сообщение удалено".to_string())
        );
        assert_eq!(
            format_reply_preview(&sample_msg(
                "",
                vec![sample_att(AttachmentKind::Image, "anim.webp", "IMAGE/GIF")],
                false
            )),
            (Some(Icon::Image), "GIF".to_string())
        );
        assert_eq!(
            format_reply_preview(&sample_msg(
                "   ",
                vec![sample_att(
                    AttachmentKind::Image,
                    "cat.GIF",
                    "application/octet-stream"
                )],
                false
            )),
            (Some(Icon::Image), "GIF".to_string())
        );
        assert_eq!(
            format_reply_preview(&sample_msg(
                "",
                vec![sample_att(AttachmentKind::Image, "photo.png", "image/png")],
                false
            )),
            (Some(Icon::Image), "Изображение".to_string())
        );
        assert_eq!(
            format_reply_preview(&sample_msg(
                "",
                vec![
                    sample_att(AttachmentKind::Image, "1.png", "image/png"),
                    sample_att(AttachmentKind::Image, "2.jpg", "image/jpeg"),
                ],
                false
            )),
            (Some(Icon::Image), "Изображения (2)".to_string())
        );
        assert_eq!(
            format_reply_preview(&sample_msg(
                "",
                vec![sample_att(
                    AttachmentKind::File,
                    "report.pdf",
                    "application/pdf"
                )],
                false
            )),
            (Some(Icon::File), "Файл: report.pdf".to_string())
        );
        assert_eq!(
            format_reply_preview(&sample_msg(
                "",
                vec![sample_att(
                    AttachmentKind::File,
                    "   ",
                    "application/octet-stream"
                )],
                false
            )),
            (Some(Icon::File), "Файл".to_string())
        );
        assert_eq!(
            format_reply_preview(&sample_msg(
                "",
                vec![
                    sample_att(AttachmentKind::File, "a.txt", "text/plain"),
                    sample_att(AttachmentKind::File, "b.txt", "text/plain"),
                ],
                false
            )),
            (Some(Icon::File), "Файлы (2)".to_string())
        );
        assert_eq!(
            format_reply_preview(&sample_msg("", vec![], false)),
            (None, "Вложение".to_string())
        );
    }

    #[test]
    fn estimate_grouped_message_height_is_at_least_34() {
        let msg = sample_msg("ok", vec![], false);
        assert!(estimate_message_height(&msg, true) >= 34.0);
    }
}
