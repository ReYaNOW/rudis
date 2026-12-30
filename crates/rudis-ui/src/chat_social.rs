//! Social indicators above the chat composer (typing indicator) and link preview cards.

use rudis_draw::{DrawList, Rect, palette};
use rudis_proto::LinkPreviewDto;
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};
use url::Url;

use crate::chat_overlays::{InlineToken, MessageBlock, parse_message_blocks};
use crate::widgets::{draw_card_with_fill, round_px, safe_scale, snap_dp, snap_rect};

/// Height (dp) reserved for the typing indicator strip above the composer when active.
pub const TYPING_BAR_H: f32 = 18.0;

/// Vertical gap (dp) between message text and a link preview card.
pub const LINK_PREVIEW_GAP_DP: f32 = 4.0;

const LINK_PREVIEW_MAX_W: f32 = 420.0;
const LINK_PREVIEW_PAD_TOP: f32 = 8.0;
const LINK_PREVIEW_PAD_BOTTOM: f32 = 8.0;
const LINK_PREVIEW_PAD_LEFT: f32 = 12.0;
const LINK_PREVIEW_PAD_RIGHT: f32 = 12.0;
const LINK_PREVIEW_SITE_LINE_H: f32 = 17.0;
const LINK_PREVIEW_TITLE_LINE_H: f32 = 20.0;
const LINK_PREVIEW_DESC_LINE_H: f32 = 18.0;
const LINK_PREVIEW_SECTION_GAP: f32 = 3.0;

/// Formats the localized typing indicator label for the list of currently typing display names.
///
/// - `0` users → `None`
/// - `1` user → `"Алиса печатает…"`
/// - `2` users → `"Алиса и Боб печатают…"`
/// - `3+` users → `"Алиса, Боб и ещё N печатают…"`
#[must_use]
pub fn format_typing_indicator(users: &[String]) -> Option<String> {
    match users {
        [] => None,
        [first] => Some(format!("{first} печатает…")),
        [first, second] => Some(format!("{first} и {second} печатают…")),
        [first, second, rest @ ..] => {
            Some(format!("{first}, {second} и ещё {} печатают…", rest.len()))
        }
    }
}

/// Renders the typing indicator strip above the composer with pixel-snapped text baselines.
pub fn render_typing_bar(list: &mut DrawList, ts: &mut TextSystem, users: &[String], rect: Rect) {
    let Some(label) = format_typing_indicator(users) else {
        return;
    };
    let s = safe_scale(list.scale());
    let bar = snap_rect(rect, s);
    let pad_x = 16.0;
    let avail_w = (bar.w - pad_x * 2.0).max(20.0);

    let mut para = Paragraph::new(Wrap::Words);
    para.push(
        &label,
        TextStyle::sans(12.0, palette::TEXT_MUTED)
            .italic()
            .ellipsis(),
    );
    para.layout(ts, avail_w, s);

    let text_h = para.height_px() as f32 / s;
    let tx = snap_dp(bar.x + pad_x, s);
    let ty = round_px(bar.y + ((bar.h - text_h) * 0.5).max(0.0), s) / s;
    ts.draw_paragraph(list, &para, tx, ty);
}

/// Extracts the first safe `http://` or `https://` URL from message text,
/// using the same parser as clickable inline links.
#[must_use]
pub fn first_preview_url(body: &str) -> Option<String> {
    for block in parse_message_blocks(body) {
        if let MessageBlock::Text(tokens) = block {
            for token in tokens {
                if let InlineToken::Link(url) = token {
                    return Some(url);
                }
            }
        }
    }
    None
}

fn preview_site_label(preview: &LinkPreviewDto) -> String {
    if let Some(site) = preview
        .site_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return site.to_string();
    }
    if let Ok(parsed) = Url::parse(&preview.url)
        && let Some(host) = parsed.host_str()
    {
        return host.strip_prefix("www.").unwrap_or(host).to_string();
    }
    preview.url.clone()
}

fn preview_title_text(preview: &LinkPreviewDto) -> &str {
    preview
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(preview.url.as_str())
}

fn preview_description_text(preview: &LinkPreviewDto) -> Option<&str> {
    preview
        .description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let clean: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let max_chars = max_chars.max(4);
    let mut chars = clean.chars();
    let mut out = String::new();
    for _ in 0..max_chars {
        match chars.next() {
            Some(ch) => out.push(ch),
            None => return out,
        }
    }
    if chars.next().is_none() {
        return out;
    }
    out.pop();
    let trimmed = out.trim_end();
    format!("{trimmed}…")
}

fn estimate_wrapped_lines(text: &str, text_w: f32, avg_char_w: f32, max_lines: usize) -> usize {
    let mut word_count = 0usize;
    let mut char_count = 0usize;
    for word in text.split_whitespace() {
        word_count += 1;
        char_count += word.chars().count();
    }
    let clean_len = char_count + word_count.saturating_sub(1);
    if clean_len == 0 || max_lines == 0 {
        return 0;
    }
    let chars_per_line = (text_w / avg_char_w).floor().max(8.0) as usize;
    clean_len.div_ceil(chars_per_line).clamp(1, max_lines)
}

/// Estimates the rendered height (dp) of a link preview card for layout virtualization.
#[must_use]
pub fn link_preview_card_height(preview: &LinkPreviewDto, max_w: f32, s: f32) -> f32 {
    let s = safe_scale(s);
    let card_w = max_w.clamp(80.0, LINK_PREVIEW_MAX_W);
    let text_w = (card_w - LINK_PREVIEW_PAD_LEFT - LINK_PREVIEW_PAD_RIGHT).max(40.0);

    let mut h = snap_dp(LINK_PREVIEW_PAD_TOP, s);
    h = snap_dp(h + LINK_PREVIEW_SITE_LINE_H + LINK_PREVIEW_SECTION_GAP, s);

    let title_lines = estimate_wrapped_lines(preview_title_text(preview), text_w, 7.6, 2).max(1);
    h = snap_dp(h + LINK_PREVIEW_TITLE_LINE_H * title_lines as f32, s);

    if let Some(desc) = preview_description_text(preview) {
        let desc_lines = estimate_wrapped_lines(desc, text_w, 6.8, 2).max(1);
        h = snap_dp(
            h + LINK_PREVIEW_SECTION_GAP + LINK_PREVIEW_DESC_LINE_H * desc_lines as f32,
            s,
        );
    }

    snap_dp(h + LINK_PREVIEW_PAD_BOTTOM, s)
}

/// Renders a compact dark link preview card with a 3dp left accent stripe and returns its
/// pixel-snapped clickable bounding rectangle.
pub fn render_link_preview_card(
    list: &mut DrawList,
    ts: &mut TextSystem,
    preview: &LinkPreviewDto,
    x: f32,
    y: f32,
    max_w: f32,
) -> Rect {
    let s = safe_scale(list.scale());
    let card_w = max_w.clamp(80.0, LINK_PREVIEW_MAX_W);
    let text_w = (card_w - LINK_PREVIEW_PAD_LEFT - LINK_PREVIEW_PAD_RIGHT).max(40.0);

    let site_label = preview_site_label(preview);
    let mut site_p = Paragraph::new(Wrap::Words);
    site_p.push(
        &site_label,
        TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis(),
    );
    site_p.layout(ts, text_w, s);
    let site_h = snap_dp(LINK_PREVIEW_SITE_LINE_H, s);

    let title_max_chars = ((text_w / 7.6).floor().max(8.0) as usize) * 2;
    let title_text = truncate_chars(preview_title_text(preview), title_max_chars);
    let mut title_p = Paragraph::new(Wrap::Words);
    title_p.push(&title_text, TextStyle::sans_bold(13.5, palette::TEXT));
    title_p.layout(ts, text_w, s);
    let title_max_h = snap_dp(LINK_PREVIEW_TITLE_LINE_H * 2.0, s);
    let title_h = snap_dp(
        (title_p.height_px() as f32 / s).clamp(LINK_PREVIEW_TITLE_LINE_H, title_max_h),
        s,
    );

    let desc_opt = preview_description_text(preview).map(|desc| {
        let desc_max_chars = ((text_w / 6.8).floor().max(8.0) as usize) * 2;
        let desc_text = truncate_chars(desc, desc_max_chars);
        let mut desc_p = Paragraph::new(Wrap::Words);
        desc_p.push(&desc_text, TextStyle::sans(12.0, palette::TEXT_SECONDARY));
        desc_p.layout(ts, text_w, s);
        let desc_max_h = snap_dp(LINK_PREVIEW_DESC_LINE_H * 2.0, s);
        let desc_h = snap_dp(
            (desc_p.height_px() as f32 / s).clamp(LINK_PREVIEW_DESC_LINE_H, desc_max_h),
            s,
        );
        (desc_p, desc_h)
    });

    let mut card_h = snap_dp(
        LINK_PREVIEW_PAD_TOP + site_h + LINK_PREVIEW_SECTION_GAP + title_h,
        s,
    );
    if let Some((_, desc_h)) = &desc_opt {
        card_h = snap_dp(card_h + LINK_PREVIEW_SECTION_GAP + *desc_h, s);
    }
    card_h = snap_dp(card_h + LINK_PREVIEW_PAD_BOTTOM, s);

    let card = snap_rect(Rect::new(x, y, card_w, card_h), s);
    draw_card_with_fill(list, card, 8.0, palette::CODE_BG, palette::BORDER, s);

    let bar = snap_rect(
        Rect::new(card.x + 1.0, card.y + 4.0, 3.0, (card.h - 8.0).max(0.0)),
        s,
    );
    list.rounded_rect(bar, [1.5; 4], palette::ACCENT);

    let tx = snap_dp(card.x + LINK_PREVIEW_PAD_LEFT, s);
    let mut cy = snap_dp(card.y + LINK_PREVIEW_PAD_TOP, s);

    let site_clip = snap_rect(Rect::new(tx, cy, text_w, site_h), s);
    list.push_clip(site_clip);
    ts.draw_paragraph(list, &site_p, tx, cy);
    list.pop_clip();
    cy = snap_dp(cy + site_h + LINK_PREVIEW_SECTION_GAP, s);

    let title_clip = snap_rect(Rect::new(tx, cy, text_w, title_h), s);
    list.push_clip(title_clip);
    ts.draw_paragraph(list, &title_p, tx, cy);
    list.pop_clip();
    cy = snap_dp(cy + title_h, s);

    if let Some((desc_p, desc_h)) = desc_opt {
        cy = snap_dp(cy + LINK_PREVIEW_SECTION_GAP, s);
        let desc_clip = snap_rect(Rect::new(tx, cy, text_w, desc_h), s);
        list.push_clip(desc_clip);
        ts.draw_paragraph(list, &desc_p, tx, cy);
        list.pop_clip();
    }

    card
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(slice: &[&str]) -> Vec<String> {
        slice.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn format_typing_indicator_counts() {
        assert_eq!(format_typing_indicator(&names(&[])), None);
        assert_eq!(
            format_typing_indicator(&names(&["Алиса"])),
            Some("Алиса печатает…".to_string())
        );
        assert_eq!(
            format_typing_indicator(&names(&["Алиса", "Боб"])),
            Some("Алиса и Боб печатают…".to_string())
        );
        assert_eq!(
            format_typing_indicator(&names(&["Алиса", "Боб", "Виктор"])),
            Some("Алиса, Боб и ещё 1 печатают…".to_string())
        );
        assert_eq!(
            format_typing_indicator(&names(&["Алиса", "Боб", "Виктор", "Глеб", "Дима"])),
            Some("Алиса, Боб и ещё 3 печатают…".to_string())
        );
    }

    #[test]
    fn first_preview_url_extracts_first_safe_link() {
        assert_eq!(first_preview_url("Обычный текст без ссылок"), None);
        assert_eq!(
            first_preview_url("Смотри https://rust-lang.org/! И ещё https://example.com"),
            Some("https://rust-lang.org/".to_string())
        );
        assert_eq!(
            first_preview_url("`https://inline.code/ignore` и https://real.example/path"),
            Some("https://real.example/path".to_string())
        );
        assert_eq!(
            first_preview_url("```text\nhttps://inside.code.block/\n```"),
            None
        );
        assert_eq!(
            first_preview_url("javascript:alert(1) file:///etc/passwd"),
            None
        );
    }

    #[test]
    fn link_preview_card_height_scales_and_clamps() {
        let title_only = LinkPreviewDto {
            url: "https://www.rust-lang.org/".to_string(),
            site_name: None,
            title: Some("Rust Programming Language".to_string()),
            description: None,
        };
        let full = LinkPreviewDto {
            url: "https://www.rust-lang.org/".to_string(),
            site_name: Some("Rust".to_string()),
            title: Some("Rust Programming Language".to_string()),
            description: Some(
                "A language empowering everyone to build reliable software.".to_string(),
            ),
        };
        let very_long = LinkPreviewDto {
            url: "https://example.com/article".to_string(),
            site_name: Some("Example".to_string()),
            title: Some("Very long title ".repeat(20)),
            description: Some("Very long description ".repeat(40)),
        };
        let extremely_long = LinkPreviewDto {
            url: "https://example.com/article".to_string(),
            site_name: Some("Example".to_string()),
            title: Some("Very long title ".repeat(100)),
            description: Some("Very long description ".repeat(200)),
        };

        let h_title = link_preview_card_height(&title_only, 420.0, 1.333);
        let h_full = link_preview_card_height(&full, 420.0, 1.333);
        let h_long = link_preview_card_height(&very_long, 420.0, 1.333);
        let h_extreme = link_preview_card_height(&extremely_long, 420.0, 1.333);

        assert!(h_title > 40.0);
        assert!(h_full > h_title);
        assert!(h_long >= h_full);
        assert!((h_long - h_extreme).abs() < 0.01);
        assert_eq!(preview_site_label(&title_only), "rust-lang.org");
        assert_eq!(preview_site_label(&full), "Rust");
    }

    #[test]
    fn truncate_chars_appends_ellipsis_and_collapses_whitespace() {
        assert_eq!(truncate_chars("  hello   world  ", 20), "hello world");
        assert_eq!(truncate_chars("abcdefghij", 6), "abcde…");
    }
}
