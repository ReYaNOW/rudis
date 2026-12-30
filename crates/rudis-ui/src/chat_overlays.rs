//! Markdown & strict HTTP/HTTPS link parser, RBAC message predicates (Spec §4.3),
//! vendored 64-emoji set, attachment helpers, and chat feed popovers/overlays
//! (attach menu, emoji picker, full-screen image viewer, file cards).

use rudis_core::ui_contract::{AppStateSnapshot, ChatSummaryView};
use rudis_draw::{Color, DrawList, Rect, TextureId, palette};
use rudis_proto::{AttachmentDto, AttachmentKind, ChatKind, ChatMemberRole, MessageDto, UserDto};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use url::Url;
use uuid::Uuid;

use crate::Viewport;
use crate::chat_feed::{ChatFeedLayout, EmojiPickerTarget};
use crate::sidebar::{IconPillStyle, draw_avatar, draw_icon_pill};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, draw_button, draw_card_with_fill, round_px, safe_scale,
    snap_dp, snap_rect,
};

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
                    out.push(InlineToken::Plain(segment[plain_start..cursor].to_string()));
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
        out.push(InlineToken::Plain(segment[plain_start..].to_string()));
    }
}

pub(crate) fn render_chat_header(
    layout: &mut ChatFeedLayout,
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    snapshot: &AppStateSnapshot,
    chat: Option<&ChatSummaryView>,
    area: Rect,
) {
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

    let av = snap_rect(Rect::new(header.x + 16.0, header.y + 10.0, 32.0, 32.0), s);
    draw_avatar(list, ts, av, title, chat_id, is_group, s);

    let btn_h = 30.0;
    let btn_y = snap_dp(header.y + (header_h - btn_h) * 0.5, s);
    let members_r = snap_rect(
        Rect::new(header.right() - 14.0 - 108.0, btn_y, 108.0, btn_h),
        s,
    );
    let search_r = snap_rect(Rect::new(members_r.x - 6.0 - 82.0, btn_y, 82.0, btn_h), s);
    let video_r = snap_rect(Rect::new(search_r.x - 6.0 - 82.0, btn_y, 82.0, btn_h), s);
    let voice_r = snap_rect(Rect::new(video_r.x - 6.0 - 80.0, btn_y, 80.0, btn_h), s);

    layout.header_members_rect = Some(members_r);
    layout.header_search_rect = Some(search_r);
    layout.header_video_rect = Some(video_r);
    layout.header_voice_rect = Some(voice_r);

    let text_x = snap_dp(av.right() + 12.0, s);
    let text_w = (voice_r.x - 12.0 - text_x).max(60.0);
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

    for (rect, label, icon) in [
        (voice_r, "Голос", Icon::Phone),
        (video_r, "Видео", Icon::Video),
        (search_r, "Поиск", Icon::Search),
        (members_r, "Участники", Icon::Users),
    ] {
        draw_button(
            list,
            ts,
            icons,
            rect,
            Button {
                label,
                icon: Some(icon),
                style: ButtonStyle::Ghost,
                state: ButtonState::default(),
            },
            s,
        );
    }
}

pub(crate) fn render_no_chat_selected(
    layout: &mut ChatFeedLayout,
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    area: Rect,
) {
    let s = safe_scale(list.scale());
    let cw = 380.0f32.min((area.w - 40.0).max(200.0));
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
            state: ButtonState::default(),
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
            state: ButtonState::default(),
        },
        s,
    );
}

pub(crate) fn render_attach_menu(
    layout: &mut ChatFeedLayout,
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
) {
    let s = safe_scale(list.scale());
    let menu_w = 196.0;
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
            state: ButtonState::default(),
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
            state: ButtonState::default(),
        },
        s,
    );
}

pub(crate) fn render_emoji_picker(
    layout: &mut ChatFeedLayout,
    hovered_emoji: Option<usize>,
    list: &mut DrawList,
    ts: &mut TextSystem,
    target: EmojiPickerTarget,
    viewport: Viewport,
) {
    let s = safe_scale(viewport.scale);
    let cols = 8usize;
    let rows = 8usize;
    let cell = 34.0;
    let pad = 12.0;
    let header_h = 28.0;
    let pw = cols as f32 * cell + pad * 2.0;
    let ph = header_h + rows as f32 * cell + pad * 2.0;

    let anchor = layout.emoji_btn_rect;
    let px = (anchor.right() - pw).clamp(12.0, (viewport.width_dp() - pw - 12.0).max(12.0));
    let py = (anchor.y - ph - 8.0).clamp(12.0, (viewport.height_dp() - ph - 12.0).max(12.0));
    let card = snap_rect(Rect::new(px, py, pw, ph), s);
    draw_card_with_fill(list, card, 12.0, palette::SURFACE, palette::BORDER, s);

    let title = match target {
        EmojiPickerTarget::Composer => "Эмодзи",
        EmojiPickerTarget::Reaction { .. } => "Реакция",
    };
    let mut tp = Paragraph::new(Wrap::Words);
    tp.push(title, TextStyle::sans_bold(12.5, palette::TEXT_SECONDARY));
    tp.layout(ts, pw - pad * 2.0, s);
    ts.draw_paragraph(
        list,
        &tp,
        snap_dp(card.x + pad, s),
        snap_dp(card.y + 8.0, s),
    );

    layout.emoji_picker_rect = Some(card);
    layout.emoji_cells.clear();
    let grid_x = card.x + pad;
    let grid_y = card.y + pad + header_h - 4.0;

    for (idx, &emoji) in VENDORED_EMOJIS.iter().enumerate() {
        let col = idx % cols;
        let row = idx / cols;
        let cr = snap_rect(
            Rect::new(
                grid_x + col as f32 * cell,
                grid_y + row as f32 * cell,
                cell,
                cell,
            ),
            s,
        );
        if hovered_emoji == Some(idx) {
            list.rounded_rect(cr, [6.0; 4], Color::hex(0x3E4152));
        }
        let mut ep = Paragraph::new(Wrap::Words);
        ep.push(emoji, TextStyle::sans(18.0, palette::TEXT));
        ep.layout(ts, cell, s);
        let ex = round_px(cr.x + (cr.w - ep.max_line_width_px() / s) * 0.5, s) / s;
        let ey = round_px(cr.y + (cr.h - ep.height_px() as f32 / s) * 0.5, s) / s;
        ts.draw_paragraph(list, &ep, ex, ey);
        layout.emoji_cells.push((emoji, cr));
    }
}

pub(crate) fn render_image_viewer_shell(
    layout: &mut ChatFeedLayout,
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    name: &str,
    tex: Option<TextureId>,
    viewport: Viewport,
) {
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
    let save_r = snap_rect(Rect::new(close_r.x - 110.0, card.y + 10.0, 102.0, 28.0), s);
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
            state: ButtonState::default(),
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
            hovered: false,
            pressed: false,
            color: palette::TEXT_SECONDARY,
        },
    );

    let img_r = snap_rect(
        Rect::new(card.x + 16.0, card.y + 48.0, card.w - 32.0, card.h - 64.0),
        s,
    );
    list.rounded_rect(img_r, [8.0; 4], palette::CODE_BG);
    if let Some(tid) = tex {
        list.image(img_r, tid, [0.0, 0.0, 1.0, 1.0], 8.0, 1.0);
    }
}

pub(crate) fn render_file_card(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    att: &AttachmentDto,
    rect: Rect,
) {
    let s = safe_scale(list.scale());
    draw_card_with_fill(list, rect, 10.0, palette::SURFACE, palette::BORDER, s);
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

pub(crate) fn estimate_message_height(msg: &MessageDto) -> f32 {
    let mut h = 34.0;
    if msg.reply_to_id.is_some() {
        h += 22.0;
    }
    let lines = (msg.body.len() / 96 + msg.body.matches('\n').count() + 1).min(24) as f32;
    h += lines * 18.0;
    if msg.body.contains("```") {
        h += 24.0;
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
    h
}

pub(crate) fn find_attachment(snapshot: &AppStateSnapshot, att_id: Uuid) -> Option<&AttachmentDto> {
    snapshot
        .messages
        .iter()
        .flat_map(|m| m.attachments.iter())
        .find(|a| a.id == att_id)
}

pub(crate) fn format_bytes(bytes: i64) -> String {
    let b = bytes.max(0) as f64;
    if b >= 1_048_576.0 {
        format!("{:.1} МБ", b / 1_048_576.0)
    } else if b >= 1024.0 {
        format!("{:.0} КБ", b / 1024.0)
    } else {
        format!("{:.0} Б", b)
    }
}
