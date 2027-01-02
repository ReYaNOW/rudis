//! Virtualized mobile chat message feed built on [`Window<MobileMessageItem>`].
//!
//! Enforces:
//! - Single left-aligned stream for both incoming and outgoing messages.
//! - 5-minute grouping via [`is_message_grouped`].
//! - Strictly NO read checkmarks (`✓` / `✓✓`).
//! - Parsing of fenced/inline code blocks via [`parse_message_blocks`].
//! - Collecting `pinned_image_ids` and `pinned_avatar_ids` of the visible window
//!   for `CoreCommand::TrimMemory`.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};

use rudis_core::ui_contract::{
    AppStateSnapshot, AttachmentLoadState, CoreCommand, OutboxItemView, OutboxStatus,
};
use rudis_draw::{DrawList, Rect, palette};
use rudis_media::decode_thumbhash_premul;
use rudis_proto::{AttachmentDto, AttachmentKind, EffectiveNetworkMode, MessageDto, ReactionDto};
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::avatar_cache::{
    AvatarTextureCache, UserAvatarSpec, draw_user_avatar, resolve_user_avatar_hash,
};
use crate::chat_overlays::{InlineToken, MessageBlock, is_message_grouped, parse_message_blocks};
use crate::widgets::{round_px, snap_rect};

use crate::mobile::gesture::GestureNodeId;
use crate::mobile::window::{Window, WindowItem};
use crate::mobile::{ImageCacheKey, ImageTextureCache, THUMB_PX};

/// Left margin for avatars (`12 dp`).
pub(super) const FEED_AVATAR_X_DP: f32 = 12.0;
/// Avatar diameter (`36 dp`).
pub(super) const FEED_AVATAR_SIZE_DP: f32 = 36.0;
/// Left margin for all message content in the single left-aligned stream (`56 dp`).
pub(super) const FEED_CONTENT_X_DP: f32 = 56.0;
/// Right margin for message content (`12 dp`).
const FEED_RIGHT_PAD_DP: f32 = 12.0;

/// Metadata recorded for each visible rendered message (for hit-testing and tests).
#[derive(Clone, Debug, PartialEq)]
pub struct RenderedMessageRow {
    pub message_id: Uuid,
    pub seq: i64,
    pub sender_id: Uuid,
    pub is_own: bool,
    pub is_grouped: bool,
    pub content_x_dp: f32,
    pub row_rect: Rect,
    pub has_avatar: bool,
    pub has_read_checkmark: bool,
    pub has_reply_quote: bool,
    pub attachment_rects: Vec<(Uuid, Rect)>,
    pub attachment_badges: Vec<(Uuid, String)>,
    pub reaction_rects: Vec<(String, Rect)>,
    pub outbox_retry_rect: Option<Rect>,
}

/// Action attached to a feed hit-target.
#[derive(Clone, Debug)]
pub(super) enum FeedHitAction {
    JumpToReply {
        seq: i64,
    },
    OpenMedia(AttachmentDto),
    LoadImagePreview(Uuid),
    CancelImagePreview(Uuid),
    DownloadFile {
        attachment_id: Uuid,
        mime_type: String,
    },
    ToggleFavoriteGif {
        gif_key: String,
        attachment_id: Uuid,
        title: String,
        width: u32,
        height: u32,
    },
    ToggleReaction {
        message_id: Uuid,
        emoji: String,
    },
    ReplyToMessage(Uuid),
    RetryOutbox(Uuid),
}

struct DrawnParagraph {
    x_dp: f32,
    y_dp: f32,
    para: Paragraph,
}

/// One virtualized message row inside [`Window<MobileMessageItem>`].
pub(super) struct MobileMessageItem {
    pub(super) id: Uuid,
    pub(super) seq: i64,
    pub(super) sender_id: Uuid,
    pub(super) sender_name: String,
    pub(super) time_label: String,
    pub(super) is_grouped: bool,
    pub(super) is_own: bool,
    pub(super) is_deleted: bool,
    pub(super) reply_quote: Option<(i64, String, String)>,
    pub(super) blocks: Vec<MessageBlock>,
    pub(super) attachments: Vec<AttachmentDto>,
    pub(super) reactions: Vec<ReactionDto>,
    pub(super) me_id: Option<Uuid>,
    pub(super) outbox_status: Option<OutboxStatus>,
    pub(super) fingerprint: u64,
    scale: f32,
    cached_height_px: u32,
    paragraphs: Vec<DrawnParagraph>,
    reply_rect_rel: Option<Rect>,
    code_rects_rel: Vec<Rect>,
    attachment_rects_rel: Vec<Rect>,
    reaction_rects_rel: Vec<(String, bool, Rect)>,
    retry_btn_rect_rel: Option<Rect>,
}

impl MobileMessageItem {
    pub(super) fn from_dto(
        msg: &MessageDto,
        prev: Option<&MessageDto>,
        snapshot: &AppStateSnapshot,
        reply_lookup: &HashMap<Uuid, &MessageDto>,
        scale: f32,
    ) -> Self {
        let me_id = snapshot.me.as_ref().map(|m| m.id);
        let is_own = me_id == Some(msg.sender_id);
        let is_grouped = is_message_grouped(prev, msg);
        let sender_name = if is_own {
            "Вы".to_owned()
        } else {
            resolve_sender_name(snapshot, msg.chat_id, msg.sender_id)
        };
        let time_label = msg.created_at.format("%H:%M").to_string();
        let reply_quote = msg.reply_to_id.map(|rid| {
            if let Some(target) = reply_lookup.get(&rid) {
                let author = if me_id == Some(target.sender_id) {
                    "Вы".to_owned()
                } else {
                    resolve_sender_name(snapshot, target.chat_id, target.sender_id)
                };
                let snippet = truncate_single_line(&target.body, 72);
                (target.seq, author, snippet)
            } else {
                (0, "Сообщение".to_owned(), "…".to_owned())
            }
        });
        let is_deleted = msg.deleted_at.is_some();
        let blocks = if is_deleted {
            vec![MessageBlock::Text(vec![InlineToken::Plain(
                "Сообщение удалено".to_owned(),
            )])]
        } else if msg.body.is_empty() {
            Vec::new()
        } else {
            parse_message_blocks(&msg.body)
        };

        let fingerprint = message_item_fingerprint(msg, is_grouped, &sender_name, &reply_quote);

        Self {
            id: msg.id,
            seq: msg.seq,
            sender_id: msg.sender_id,
            sender_name,
            time_label,
            is_grouped,
            is_own,
            is_deleted,
            reply_quote,
            blocks,
            attachments: msg.attachments.clone(),
            reactions: msg.reactions.clone(),
            me_id,
            outbox_status: None,
            fingerprint,
            scale,
            cached_height_px: 0,
            paragraphs: Vec::new(),
            reply_rect_rel: None,
            code_rects_rel: Vec::new(),
            attachment_rects_rel: Vec::new(),
            reaction_rects_rel: Vec::new(),
            retry_btn_rect_rel: None,
        }
    }

    pub(super) fn from_outbox(
        item: &OutboxItemView,
        snapshot: &AppStateSnapshot,
        scale: f32,
    ) -> Self {
        let me_id = snapshot.me.as_ref().map(|m| m.id);
        let sender_id = me_id.unwrap_or_else(Uuid::nil);
        let sender_name = "Вы".to_owned();
        let time_label = item.created_at.format("%H:%M").to_string();
        let blocks = if !item.body.trim().is_empty() {
            parse_message_blocks(&item.body)
        } else if !item.attachment_ids.is_empty() {
            vec![MessageBlock::Text(vec![InlineToken::Plain(format!(
                "Вложений: {}",
                item.attachment_ids.len()
            ))])]
        } else {
            Vec::new()
        };
        let fingerprint = outbox_item_fingerprint(item, &sender_name);
        Self {
            id: item.client_msg_id,
            seq: 0,
            sender_id,
            sender_name,
            time_label,
            is_grouped: false,
            is_own: true,
            is_deleted: false,
            reply_quote: None,
            blocks,
            attachments: Vec::new(),
            reactions: Vec::new(),
            me_id,
            outbox_status: Some(item.status.clone()),
            fingerprint,
            scale,
            cached_height_px: 0,
            paragraphs: Vec::new(),
            reply_rect_rel: None,
            code_rects_rel: Vec::new(),
            attachment_rects_rel: Vec::new(),
            reaction_rects_rel: Vec::new(),
            retry_btn_rect_rel: None,
        }
    }

    pub(super) fn matches_dto(
        &self,
        msg: &MessageDto,
        prev: Option<&MessageDto>,
        snapshot: &AppStateSnapshot,
        reply_lookup: &HashMap<Uuid, &MessageDto>,
    ) -> bool {
        if self.outbox_status.is_some() {
            return false;
        }
        let is_grouped = is_message_grouped(prev, msg);
        if self.id != msg.id || self.seq != msg.seq || self.is_grouped != is_grouped {
            return false;
        }
        let me_id = snapshot.me.as_ref().map(|m| m.id);
        let sender_name = if me_id == Some(msg.sender_id) {
            "Вы".to_owned()
        } else {
            resolve_sender_name(snapshot, msg.chat_id, msg.sender_id)
        };
        let reply_quote = msg.reply_to_id.map(|rid| {
            if let Some(target) = reply_lookup.get(&rid) {
                let author = if me_id == Some(target.sender_id) {
                    "Вы".to_owned()
                } else {
                    resolve_sender_name(snapshot, target.chat_id, target.sender_id)
                };
                let snippet = truncate_single_line(&target.body, 72);
                (target.seq, author, snippet)
            } else {
                (0, "Сообщение".to_owned(), "…".to_owned())
            }
        });
        self.fingerprint == message_item_fingerprint(msg, is_grouped, &sender_name, &reply_quote)
    }

    pub(super) fn matches_outbox(
        &self,
        item: &OutboxItemView,
        _snapshot: &AppStateSnapshot,
    ) -> bool {
        self.outbox_status.is_some()
            && self.id == item.client_msg_id
            && self.fingerprint == outbox_item_fingerprint(item, &self.sender_name)
    }

    pub(super) fn can_react(&self) -> bool {
        self.outbox_status.is_none() && !self.is_deleted && self.seq > 0 && !self.id.is_nil()
    }
}

impl WindowItem for MobileMessageItem {
    fn layout_step(&mut self, ts: &mut TextSystem, width: i64, _budget: usize) -> (bool, usize) {
        let s = self.scale.max(0.5);
        let width_dp = (width.max(1) as f32 / s).round();
        let content_w = (width_dp - FEED_CONTENT_X_DP - FEED_RIGHT_PAD_DP).max(80.0);

        self.paragraphs.clear();
        self.reply_rect_rel = None;
        self.code_rects_rel.clear();
        self.attachment_rects_rel.clear();
        self.reaction_rects_rel.clear();
        self.retry_btn_rect_rel = None;

        let mut cy: f32 = if self.is_grouped { 3.0 } else { 10.0 };

        if !self.is_grouped {
            let mut hdr = Paragraph::new(Wrap::Words);
            let name_color = if self.is_own {
                palette::ACCENT_FOCUS
            } else {
                palette::TEXT
            };
            hdr.push(&self.sender_name, TextStyle::sans_bold(13.5, name_color));
            let time_str = format!("  {}", self.time_label);
            hdr.push(&time_str, TextStyle::sans(11.5, palette::TEXT_MUTED));
            if let Some(status) = &self.outbox_status {
                let (label, color) = match status {
                    OutboxStatus::Sending => ("  •  В очереди", palette::TEXT_MUTED),
                    OutboxStatus::Failed { .. } => ("  •  Ошибка отправки", palette::ERROR),
                };
                hdr.push(label, TextStyle::sans_bold(11.5, color));
            }
            hdr.layout(ts, content_w, s);
            let h_dp = (hdr.height_px() as f32 / s).ceil();
            self.paragraphs.push(DrawnParagraph {
                x_dp: FEED_CONTENT_X_DP,
                y_dp: cy.round(),
                para: hdr,
            });
            cy = (cy + h_dp + 4.0).round();
        }

        if let Some((_, author, snippet)) = &self.reply_quote {
            let mut rp = Paragraph::new(Wrap::Words);
            let hdr_line = format!("Ответ на {author}\n");
            rp.push(&hdr_line, TextStyle::sans_bold(11.5, palette::ACCENT_FOCUS));
            rp.push(snippet, TextStyle::sans(12.0, palette::TEXT_SECONDARY));
            rp.layout(ts, (content_w - 18.0).max(60.0), s);
            let rh = ((rp.height_px() as f32 / s).ceil() + 10.0).max(34.0);
            self.reply_rect_rel = Some(Rect::new(FEED_CONTENT_X_DP, cy, content_w, rh));
            self.paragraphs.push(DrawnParagraph {
                x_dp: FEED_CONTENT_X_DP + 10.0,
                y_dp: (cy + 5.0).round(),
                para: rp,
            });
            cy = (cy + rh + 6.0).round();
        }

        for block in &self.blocks {
            match block {
                MessageBlock::Text(tokens) => {
                    let mut p = Paragraph::new(Wrap::Words);
                    for tok in tokens {
                        match tok {
                            InlineToken::Plain(t) => {
                                p.push(t, TextStyle::sans(14.5, palette::TEXT));
                            }
                            InlineToken::Bold(t) => {
                                p.push(t, TextStyle::sans_bold(14.5, palette::TEXT));
                            }
                            InlineToken::InlineCode(t) => {
                                p.push(t, TextStyle::mono(13.5, palette::SYN_KEYWORD));
                            }
                            InlineToken::Link(t) => {
                                p.push(t, TextStyle::sans(14.5, palette::SYN_KEYWORD));
                            }
                            InlineToken::Mention(t) => {
                                p.push(t, TextStyle::sans_bold(14.5, palette::ACCENT_FOCUS));
                            }
                        }
                    }
                    p.layout(ts, content_w, s);
                    let ph = (p.height_px() as f32 / s).ceil().max(18.0);
                    self.paragraphs.push(DrawnParagraph {
                        x_dp: FEED_CONTENT_X_DP,
                        y_dp: cy.round(),
                        para: p,
                    });
                    cy = (cy + ph + 4.0).round();
                }
                MessageBlock::CodeBlock { code, .. } => {
                    let mut cp = Paragraph::new(Wrap::Words);
                    cp.push(code, TextStyle::mono(12.5, palette::TEXT));
                    cp.layout(ts, (content_w - 16.0).max(60.0), s);
                    let ch = ((cp.height_px() as f32 / s).ceil() + 14.0).max(32.0);
                    self.code_rects_rel
                        .push(Rect::new(FEED_CONTENT_X_DP, cy, content_w, ch));
                    self.paragraphs.push(DrawnParagraph {
                        x_dp: FEED_CONTENT_X_DP + 8.0,
                        y_dp: (cy + 7.0).round(),
                        para: cp,
                    });
                    cy = (cy + ch + 6.0).round();
                }
            }
        }

        for att in &self.attachments {
            let (aw, ah) = if att.kind == AttachmentKind::Image {
                let max_w = content_w.min(260.0).round();
                let aspect = match (att.width, att.height) {
                    (Some(w), Some(h)) if w > 0 && h > 0 => (h as f32 / w as f32).clamp(0.45, 1.35),
                    _ => 0.68,
                };
                (max_w, (max_w * aspect).clamp(96.0, 220.0).round())
            } else {
                (content_w.min(260.0).round(), 48.0)
            };
            self.attachment_rects_rel
                .push(Rect::new(FEED_CONTENT_X_DP, cy, aw, ah));
            if att.kind != AttachmentKind::Image {
                let mut fp = Paragraph::new(Wrap::Words);
                let fname = truncate_single_line(&att.original_filename, 34);
                fp.push(&fname, TextStyle::sans(13.0, palette::TEXT));
                fp.layout(ts, (aw - 20.0).max(40.0), s);
                self.paragraphs.push(DrawnParagraph {
                    x_dp: FEED_CONTENT_X_DP + 10.0,
                    y_dp: (cy + 14.0).round(),
                    para: fp,
                });
            }
            cy = (cy + ah + 6.0).round();
        }

        if !self.reactions.is_empty() {
            let mut rx = FEED_CONTENT_X_DP;
            let pill_h = 26.0;
            for r in &self.reactions {
                let reacted_by_me = self.me_id.is_some_and(|me| r.user_ids.contains(&me));
                let label = format!("{} {}", r.emoji, r.user_ids.len());
                let pill_w = (36.0 + label.chars().count() as f32 * 5.0).round();
                if rx + pill_w > FEED_CONTENT_X_DP + content_w && rx > FEED_CONTENT_X_DP {
                    rx = FEED_CONTENT_X_DP;
                    cy = (cy + pill_h + 4.0).round();
                }
                let pr = Rect::new(rx, cy, pill_w, pill_h);
                let mut rp = Paragraph::new(Wrap::Words);
                rp.push(&label, TextStyle::sans(12.5, palette::TEXT));
                rp.layout(ts, pill_w, s);
                let tw = rp.max_line_width_px() / s;
                let th = rp.height_px() as f32 / s;
                self.paragraphs.push(DrawnParagraph {
                    x_dp: (pr.x + (pr.w - tw) * 0.5).round(),
                    y_dp: (pr.y + (pr.h - th) * 0.5).round(),
                    para: rp,
                });
                self.reaction_rects_rel
                    .push((r.emoji.clone(), reacted_by_me, pr));
                rx = (rx + pill_w + 6.0).round();
            }
            cy = (cy + pill_h + 6.0).round();
        }

        if let Some(OutboxStatus::Failed { error, .. }) = &self.outbox_status {
            let err_trimmed = error.trim();
            if !err_trimmed.is_empty() {
                let mut ep = Paragraph::new(Wrap::Words);
                ep.push(err_trimmed, TextStyle::sans(12.0, palette::ERROR));
                ep.layout(ts, content_w, s);
                let eh = (ep.height_px() as f32 / s).ceil().max(16.0);
                self.paragraphs.push(DrawnParagraph {
                    x_dp: FEED_CONTENT_X_DP,
                    y_dp: cy.round(),
                    para: ep,
                });
                cy = (cy + eh + 6.0).round();
            }
            let btn_w = 104.0;
            let btn_h = 30.0;
            let btn_r = Rect::new(FEED_CONTENT_X_DP, cy, btn_w, btn_h);
            let mut rp = Paragraph::new(Wrap::Words);
            rp.push("Повторить", TextStyle::sans_bold(12.5, palette::TEXT));
            rp.layout(ts, btn_w - 12.0, s);
            let tw = rp.max_line_width_px() / s;
            let th = rp.height_px() as f32 / s;
            self.paragraphs.push(DrawnParagraph {
                x_dp: (btn_r.x + (btn_r.w - tw) * 0.5).round(),
                y_dp: (btn_r.y + (btn_r.h - th) * 0.5).round(),
                para: rp,
            });
            self.retry_btn_rect_rel = Some(btn_r);
            cy = (cy + btn_h + 6.0).round();
        }

        let bottom_pad = if self.is_grouped { 3.0 } else { 8.0 };
        let total_dp = (cy + bottom_pad)
            .max(if self.is_grouped { 24.0 } else { 48.0 })
            .round();
        self.cached_height_px = (total_dp * s).round().max(1.0) as u32;
        (true, 1)
    }

    fn height_px(&self) -> u32 {
        self.cached_height_px
    }

    fn draw(&self, ts: &mut TextSystem, list: &mut DrawList, _width: i64, y: i64) {
        let s = self.scale.max(0.5);
        let y_dp = y as f32 / s;

        if let Some(rr) = self.reply_rect_rel {
            let r = snap_rect(Rect::new(rr.x, y_dp + rr.y, rr.w, rr.h), s);
            list.rounded_rect(r, [8.0; 4], palette::SURFACE);
            let bar = snap_rect(Rect::new(r.x, r.y + 4.0, 3.0, (r.h - 8.0).max(4.0)), s);
            list.rounded_rect(bar, [1.5; 4], palette::ACCENT);
        }

        for cr in &self.code_rects_rel {
            let r = snap_rect(Rect::new(cr.x, y_dp + cr.y, cr.w, cr.h), s);
            list.rounded_rect(r, [8.0; 4], palette::CODE_BG);
            list.rounded_rect_border(r, [8.0; 4], 1.0, palette::BORDER);
        }

        for ar in &self.attachment_rects_rel {
            let r = snap_rect(Rect::new(ar.x, y_dp + ar.y, ar.w, ar.h), s);
            list.rounded_rect(r, [10.0; 4], palette::SURFACE);
            list.rounded_rect_border(r, [10.0; 4], 1.0, palette::BORDER);
        }

        for (_, reacted_by_me, rr) in &self.reaction_rects_rel {
            let r = snap_rect(Rect::new(rr.x, y_dp + rr.y, rr.w, rr.h), s);
            let bg = if *reacted_by_me {
                palette::ACCENT.with_alpha(0.32)
            } else {
                palette::SURFACE
            };
            list.rounded_rect(r, [13.0; 4], bg);
            if *reacted_by_me {
                list.rounded_rect_border(r, [13.0; 4], 1.0, palette::ACCENT);
            }
        }

        if let Some(rr) = self.retry_btn_rect_rel {
            let r = snap_rect(Rect::new(rr.x, y_dp + rr.y, rr.w, rr.h), s);
            list.rounded_rect(r, [8.0; 4], palette::BTN_NEUTRAL);
            list.rounded_rect_border(r, [8.0; 4], 1.0, palette::ACCENT_FOCUS);
        }

        for dp in &self.paragraphs {
            let x = round_px(dp.x_dp, s) / s;
            let py = round_px(y_dp + dp.y_dp, s) / s;
            ts.draw_paragraph(list, &dp.para, x, py);
        }
    }

    fn release_layout(&mut self) {
        self.paragraphs.clear();
    }
}

/// Draw context for rendering overlays (avatars, images, hits) over the virtualized window.
pub(super) struct FeedOverlayCtx<'a> {
    pub(super) list: &'a mut DrawList,
    pub(super) text: &'a mut TextSystem,
    pub(super) avatars: &'a mut AvatarTextureCache,
    pub(super) images: &'a mut ImageTextureCache,
    pub(super) snapshot: &'a AppStateSnapshot,
    pub(super) feed_vp: Rect,
    pub(super) y0_px: i64,
    pub(super) scale: f32,
}

/// Rebuilds the [`Window<MobileMessageItem>`] for the active chat's messages.
pub(super) fn build_feed_window(
    chat_id: Uuid,
    snapshot: &AppStateSnapshot,
    scale: f32,
) -> Window<MobileMessageItem> {
    let msgs: Vec<&MessageDto> = snapshot
        .messages
        .iter()
        .filter(|m| m.chat_id == chat_id)
        .collect();
    let outbox_items: Vec<&OutboxItemView> = snapshot
        .outbox
        .iter()
        .filter(|o| o.chat_id == chat_id)
        .collect();
    let reply_lookup: HashMap<Uuid, &MessageDto> = msgs.iter().map(|m| (m.id, *m)).collect();
    let mut items = Vec::with_capacity(msgs.len() + outbox_items.len());
    for (idx, msg) in msgs.iter().enumerate() {
        let prev = idx.checked_sub(1).map(|p| msgs[p]);
        items.push(MobileMessageItem::from_dto(
            msg,
            prev,
            snapshot,
            &reply_lookup,
            scale,
        ));
    }
    for item in outbox_items {
        items.push(MobileMessageItem::from_outbox(item, snapshot, scale));
    }
    Window::new(items)
}

/// Output accumulators populated by [`render_feed_overlays`].
pub(super) struct FeedOverlayOut<'a> {
    pub(super) next_node: &'a mut u64,
    pub(super) hits: &'a mut Vec<(GestureNodeId, Rect, FeedHitAction)>,
    pub(super) long_hits: &'a mut Vec<(GestureNodeId, Rect, Uuid)>,
    pub(super) rendered_rows: &'a mut Vec<RenderedMessageRow>,
    pub(super) pinned_images: &'a mut HashSet<Uuid>,
    pub(super) pinned_avatars: &'a mut HashSet<Uuid>,
    pub(super) commands: &'a mut Vec<CoreCommand>,
}

/// Renders visible avatars, attachment textures, GIF `★` stars, hit-targets,
/// and collects pinned image/avatar IDs for `CoreCommand::TrimMemory`.
pub(super) fn render_feed_overlays(
    window: &Window<MobileMessageItem>,
    vis_a: usize,
    vis_b: usize,
    ctx: &mut FeedOverlayCtx<'_>,
    out: &mut FeedOverlayOut<'_>,
) {
    let s = ctx.scale.max(0.5);
    let (lo, hi) = window.range();
    for i in vis_a.max(lo)..vis_b.min(hi) {
        let item = window.item(i);
        let row_top_px = ctx.y0_px + window.top(i);
        let row_y = row_top_px as f32 / s;
        let row_h = item.height_px() as f32 / s;
        let row_rect = snap_rect(Rect::new(ctx.feed_vp.x, row_y, ctx.feed_vp.w, row_h), s);

        out.pinned_avatars.insert(item.sender_id);

        if !item.is_grouped {
            let av_rect = snap_rect(
                Rect::new(
                    FEED_AVATAR_X_DP,
                    row_y + 10.0,
                    FEED_AVATAR_SIZE_DP,
                    FEED_AVATAR_SIZE_DP,
                ),
                s,
            );
            let avatar_hash = resolve_user_avatar_hash(ctx.snapshot, None, item.sender_id);
            draw_user_avatar(
                ctx.list,
                ctx.text,
                ctx.avatars,
                ctx.snapshot,
                UserAvatarSpec {
                    user_id: item.sender_id,
                    display_name: &item.sender_name,
                    avatar_hash,
                    rect: av_rect,
                    is_group: false,
                    scale: s,
                },
            );
        }

        // Body tap target for reply (only for confirmed non-deleted messages, not outbox items).
        if item.outbox_status.is_none() && !item.is_deleted {
            out.hits.push((
                GestureNodeId(*out.next_node),
                row_rect,
                FeedHitAction::ReplyToMessage(item.id),
            ));
            *out.next_node += 1;
        }

        let mut outbox_retry_rect = None;
        if item.outbox_status.is_some()
            && let Some(rr) = item.retry_btn_rect_rel
        {
            let abs = snap_rect(Rect::new(rr.x, row_y + rr.y, rr.w, rr.h), s);
            outbox_retry_rect = Some(abs);
            out.hits.push((
                GestureNodeId(*out.next_node),
                abs,
                FeedHitAction::RetryOutbox(item.id),
            ));
            *out.next_node += 1;
        }

        // Long-press target for emoji reaction picker (only real server messages).
        if item.can_react() {
            out.long_hits
                .push((GestureNodeId(*out.next_node), row_rect, item.id));
            *out.next_node += 1;
        }

        if let (Some((reply_seq, _, _)), Some(rr)) = (&item.reply_quote, item.reply_rect_rel)
            && *reply_seq > 0
        {
            let abs = snap_rect(Rect::new(rr.x, row_y + rr.y, rr.w, rr.h), s);
            out.hits.push((
                GestureNodeId(*out.next_node),
                abs,
                FeedHitAction::JumpToReply { seq: *reply_seq },
            ));
            *out.next_node += 1;
        }

        let is_survival = ctx.snapshot.effective_network_mode == EffectiveNetworkMode::Survival;
        let mut att_rects = Vec::new();
        let mut att_badges = Vec::new();
        for (att, rel_r) in item
            .attachments
            .iter()
            .zip(item.attachment_rects_rel.iter())
        {
            let abs = snap_rect(Rect::new(rel_r.x, row_y + rel_r.y, rel_r.w, rel_r.h), s);
            att_rects.push((att.id, abs));
            let load_state = ctx.snapshot.attachment_states.get(&att.id);
            if att.kind == AttachmentKind::Image {
                out.pinned_images.insert(att.id);
                let is_gif =
                    att.mime_type.eq_ignore_ascii_case("image/gif") || att.source_gif_key.is_some();
                if let Some(decoded) = ctx.snapshot.decoded_images.get(&att.id)
                    && let Some(tid) = ctx.images.get_or_upload(
                        ImageCacheKey::Attachment {
                            id: att.id,
                            max_dim: THUMB_PX,
                        },
                        decoded.w,
                        decoded.h,
                        &decoded.rgba,
                        ctx.list,
                    )
                {
                    ctx.list.image(abs, tid, [0.0, 0.0, 1.0, 1.0], 10.0, 1.0);
                    out.hits.push((
                        GestureNodeId(*out.next_node),
                        abs,
                        FeedHitAction::OpenMedia(att.clone()),
                    ));
                    *out.next_node += 1;
                } else {
                    if let Some(hash) = att.thumbhash.as_deref()
                        && let Some(tid) = ctx.images.get_or_upload_with(
                            ImageCacheKey::Attachment {
                                id: att.id,
                                max_dim: 0,
                            },
                            ctx.list,
                            || {
                                decode_thumbhash_premul(hash)
                                    .ok()
                                    .map(|thumb| (thumb.w, thumb.h, thumb.rgba))
                            },
                        )
                    {
                        ctx.list.image(abs, tid, [0.0, 0.0, 1.0, 1.0], 10.0, 1.0);
                    }

                    match load_state {
                        Some(AttachmentLoadState::Loading { progress_pct }) => {
                            let label = format_loading_progress(*progress_pct);
                            draw_centered_progress_pill(
                                ctx.list,
                                ctx.text,
                                abs,
                                &label,
                                *progress_pct,
                                s,
                            );
                            att_badges.push((att.id, label));
                            out.hits.push((
                                GestureNodeId(*out.next_node),
                                abs,
                                if is_survival {
                                    FeedHitAction::CancelImagePreview(att.id)
                                } else {
                                    FeedHitAction::OpenMedia(att.clone())
                                },
                            ));
                            *out.next_node += 1;
                        }
                        Some(AttachmentLoadState::Failed(_)) => {
                            let label = "Ошибка · повторить".to_owned();
                            draw_centered_media_pill(ctx.list, ctx.text, abs, &label, s);
                            att_badges.push((att.id, label));
                            out.hits.push((
                                GestureNodeId(*out.next_node),
                                abs,
                                FeedHitAction::LoadImagePreview(att.id),
                            ));
                            *out.next_node += 1;
                        }
                        Some(AttachmentLoadState::Ready { .. }) => {
                            out.hits.push((
                                GestureNodeId(*out.next_node),
                                abs,
                                FeedHitAction::OpenMedia(att.clone()),
                            ));
                            *out.next_node += 1;
                        }
                        None | Some(AttachmentLoadState::Idle) => {
                            if is_survival {
                                let badge_text =
                                    format_survival_media_badge(is_gif, att.size_bytes);
                                draw_centered_media_pill(ctx.list, ctx.text, abs, &badge_text, s);
                                att_badges.push((att.id, badge_text));
                                out.hits.push((
                                    GestureNodeId(*out.next_node),
                                    abs,
                                    FeedHitAction::LoadImagePreview(att.id),
                                ));
                                *out.next_node += 1;
                            } else {
                                out.commands.push(CoreCommand::RequestImagePreview {
                                    attachment_id: att.id,
                                    user_initiated: false,
                                });
                                out.hits.push((
                                    GestureNodeId(*out.next_node),
                                    abs,
                                    FeedHitAction::OpenMedia(att.clone()),
                                ));
                                *out.next_node += 1;
                            }
                        }
                    }
                }

                if is_gif {
                    let badge = snap_rect(Rect::new(abs.x + 8.0, abs.y + 8.0, 34.0, 20.0), s);
                    ctx.list
                        .rounded_rect(badge, [6.0; 4], palette::CODE_BG.with_alpha(0.75));
                    draw_small_label(ctx.list, ctx.text, badge, "GIF", palette::TEXT, s);

                    let star = snap_rect(Rect::new(abs.right() - 32.0, abs.y + 8.0, 24.0, 24.0), s);
                    ctx.list
                        .rounded_rect(star, [12.0; 4], palette::CODE_BG.with_alpha(0.75));
                    draw_small_label(ctx.list, ctx.text, star, "★", palette::WARNING, s);
                    let gif_key = att
                        .source_gif_key
                        .clone()
                        .unwrap_or_else(|| att.id.to_string());
                    out.hits.push((
                        GestureNodeId(*out.next_node),
                        star,
                        FeedHitAction::ToggleFavoriteGif {
                            gif_key,
                            attachment_id: att.id,
                            title: att.original_filename.clone(),
                            width: att.width.unwrap_or(0),
                            height: att.height.unwrap_or(0),
                        },
                    ));
                    *out.next_node += 1;
                }
            } else {
                if let Some(AttachmentLoadState::Loading { progress_pct }) = load_state {
                    let label = format_loading_progress(*progress_pct);
                    draw_file_progress_overlay(ctx.list, ctx.text, abs, &label, *progress_pct, s);
                    att_badges.push((att.id, label));
                }
                out.hits.push((
                    GestureNodeId(*out.next_node),
                    abs,
                    FeedHitAction::DownloadFile {
                        attachment_id: att.id,
                        mime_type: att.mime_type.clone(),
                    },
                ));
                *out.next_node += 1;
            }
        }

        let mut react_rects = Vec::new();
        for (emoji, _, rel_r) in &item.reaction_rects_rel {
            let abs = snap_rect(Rect::new(rel_r.x, row_y + rel_r.y, rel_r.w, rel_r.h), s);
            react_rects.push((emoji.clone(), abs));
            out.hits.push((
                GestureNodeId(*out.next_node),
                abs,
                FeedHitAction::ToggleReaction {
                    message_id: item.id,
                    emoji: emoji.clone(),
                },
            ));
            *out.next_node += 1;
        }

        out.rendered_rows.push(RenderedMessageRow {
            message_id: item.id,
            seq: item.seq,
            sender_id: item.sender_id,
            is_own: item.is_own,
            is_grouped: item.is_grouped,
            content_x_dp: FEED_CONTENT_X_DP,
            row_rect,
            has_avatar: !item.is_grouped,
            has_read_checkmark: false,
            has_reply_quote: item.reply_quote.is_some(),
            attachment_rects: att_rects,
            attachment_badges: att_badges,
            reaction_rects: react_rects,
            outbox_retry_rect,
        });
    }
}

fn outbox_item_fingerprint(item: &OutboxItemView, sender_name: &str) -> u64 {
    let mut h = DefaultHasher::new();
    item.client_msg_id.hash(&mut h);
    item.chat_id.hash(&mut h);
    sender_name.hash(&mut h);
    item.body.hash(&mut h);
    item.attachment_ids.hash(&mut h);
    item.created_at.timestamp().hash(&mut h);
    item.created_at.timestamp_subsec_nanos().hash(&mut h);
    match &item.status {
        OutboxStatus::Sending => 0u8.hash(&mut h),
        OutboxStatus::Failed { error, retryable } => {
            1u8.hash(&mut h);
            error.hash(&mut h);
            retryable.hash(&mut h);
        }
    }
    h.finish()
}

fn message_item_fingerprint(
    msg: &MessageDto,
    is_grouped: bool,
    sender_name: &str,
    reply_quote: &Option<(i64, String, String)>,
) -> u64 {
    let mut h = DefaultHasher::new();
    msg.id.hash(&mut h);
    msg.seq.hash(&mut h);
    msg.sender_id.hash(&mut h);
    is_grouped.hash(&mut h);
    sender_name.hash(&mut h);
    msg.created_at.timestamp().hash(&mut h);
    msg.created_at.timestamp_subsec_nanos().hash(&mut h);
    msg.deleted_at.is_some().hash(&mut h);
    msg.body.hash(&mut h);
    reply_quote.hash(&mut h);
    msg.attachments.len().hash(&mut h);
    for att in &msg.attachments {
        att.id.hash(&mut h);
        std::mem::discriminant(&att.kind).hash(&mut h);
        att.width.hash(&mut h);
        att.height.hash(&mut h);
        att.original_filename.hash(&mut h);
        att.source_gif_key.hash(&mut h);
    }
    msg.reactions.len().hash(&mut h);
    for r in &msg.reactions {
        r.emoji.hash(&mut h);
        r.user_ids.hash(&mut h);
    }
    h.finish()
}

pub(super) fn resolve_sender_name(
    snapshot: &AppStateSnapshot,
    chat_id: Uuid,
    user_id: Uuid,
) -> String {
    if let Some(members) = snapshot.chat_members.get(&chat_id)
        && let Some(m) = members.iter().find(|m| m.user_id == user_id)
    {
        return m.display_name.clone();
    }
    if let Some(u) = snapshot.directory_users.iter().find(|u| u.id == user_id) {
        return u.display_name.clone();
    }
    if let Some(me) = &snapshot.me
        && me.id == user_id
    {
        return me.display_name.clone();
    }
    "Участник".to_owned()
}

pub(super) fn truncate_single_line(s: &str, max_chars: usize) -> String {
    let first_line = s.lines().next().unwrap_or("");
    let count = first_line.chars().count();
    if count <= max_chars {
        first_line.to_owned()
    } else {
        let mut out: String = first_line
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        out.push('…');
        out
    }
}

fn draw_small_label(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    text: &str,
    color: rudis_draw::Color,
    scale: f32,
) {
    let mut p = Paragraph::new(Wrap::Words);
    p.push(text, TextStyle::sans_bold(11.0, color));
    p.layout(ts, rect.w.max(12.0), scale);
    let tw = p.max_line_width_px() / scale;
    let th = p.height_px() as f32 / scale;
    let x = round_px(rect.x + (rect.w - tw) * 0.5, scale) / scale;
    let y = round_px(rect.y + (rect.h - th) * 0.5, scale) / scale;
    ts.draw_paragraph(list, &p, x, y);
}

fn format_media_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} МБ", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{} КБ", (bytes + KIB / 2) / KIB)
    } else {
        format!("{bytes} Б")
    }
}

fn format_survival_media_badge(is_gif: bool, size_bytes: i64) -> String {
    if size_bytes <= 0 {
        return "Загрузить".to_owned();
    }
    let size_str = format_media_size(size_bytes as u64);
    if is_gif {
        format!("GIF · {size_str}")
    } else {
        format!("Фото · {size_str}")
    }
}

fn format_loading_progress(progress_pct: Option<u8>) -> String {
    match progress_pct {
        Some(pct) => format!("{}%", pct.min(100)),
        None => "Загрузка…".to_owned(),
    }
}

fn draw_centered_media_pill(
    list: &mut DrawList,
    ts: &mut TextSystem,
    card: Rect,
    label: &str,
    scale: f32,
) {
    let pill_w = ((label.chars().count() as f32 * 7.0) + 24.0)
        .clamp(76.0, (card.w - 16.0).max(76.0))
        .round();
    let pill_h = 28.0;
    let pill = snap_rect(
        Rect::new(
            (card.x + (card.w - pill_w) * 0.5).round(),
            (card.y + (card.h - pill_h) * 0.5).round(),
            pill_w,
            pill_h,
        ),
        scale,
    );
    list.rounded_rect(pill, [14.0; 4], palette::CODE_BG.with_alpha(0.84));
    list.rounded_rect_border(pill, [14.0; 4], 1.0, palette::BORDER);
    draw_small_label(list, ts, pill, label, palette::TEXT, scale);
}

fn draw_centered_progress_pill(
    list: &mut DrawList,
    ts: &mut TextSystem,
    card: Rect,
    label: &str,
    progress_pct: Option<u8>,
    scale: f32,
) {
    let pill_w = ((label.chars().count() as f32 * 7.0) + 28.0)
        .clamp(76.0, (card.w - 16.0).max(76.0))
        .round();
    let pill_h = 32.0;
    let pill = snap_rect(
        Rect::new(
            (card.x + (card.w - pill_w) * 0.5).round(),
            (card.y + (card.h - pill_h) * 0.5).round(),
            pill_w,
            pill_h,
        ),
        scale,
    );
    list.rounded_rect(pill, [14.0; 4], palette::CODE_BG.with_alpha(0.88));
    list.rounded_rect_border(pill, [14.0; 4], 1.0, palette::ACCENT.with_alpha(0.8));
    let text_rect = Rect::new(pill.x, pill.y + 1.0, pill.w, pill.h - 6.0);
    draw_small_label(list, ts, text_rect, label, palette::TEXT, scale);

    if let Some(pct) = progress_pct {
        let frac = f32::from(pct.min(100)) / 100.0;
        let track_w = (pill.w - 20.0).max(16.0);
        let track = snap_rect(
            Rect::new(pill.x + 10.0, pill.bottom() - 6.0, track_w, 3.0),
            scale,
        );
        list.rounded_rect(track, [1.5; 4], palette::SURFACE);
        let fill_w = (track.w * frac).round();
        if fill_w > 0.0 {
            let fill = snap_rect(Rect::new(track.x, track.y, fill_w, track.h), scale);
            list.rounded_rect(fill, [1.5; 4], palette::ACCENT);
        }
    }
}

fn draw_file_progress_overlay(
    list: &mut DrawList,
    ts: &mut TextSystem,
    card: Rect,
    label: &str,
    progress_pct: Option<u8>,
    scale: f32,
) {
    let pill_w = ((label.chars().count() as f32 * 6.8) + 18.0)
        .clamp(48.0, (card.w * 0.45).max(48.0))
        .round();
    let pill_h = 22.0;
    let pill = snap_rect(
        Rect::new(
            (card.right() - pill_w - 8.0).max(card.x + 8.0).round(),
            (card.y + (card.h - pill_h) * 0.5).round(),
            pill_w,
            pill_h,
        ),
        scale,
    );
    list.rounded_rect(pill, [11.0; 4], palette::CODE_BG.with_alpha(0.86));
    list.rounded_rect_border(pill, [11.0; 4], 1.0, palette::ACCENT.with_alpha(0.75));
    draw_small_label(list, ts, pill, label, palette::TEXT, scale);

    if let Some(pct) = progress_pct {
        let frac = f32::from(pct.min(100)) / 100.0;
        let track_w = (card.w - 16.0).max(16.0);
        let track = snap_rect(
            Rect::new(card.x + 8.0, card.bottom() - 5.0, track_w, 3.0),
            scale,
        );
        list.rounded_rect(track, [1.5; 4], palette::BG);
        let fill_w = (track.w * frac).round();
        if fill_w > 0.0 {
            let fill = snap_rect(Rect::new(track.x, track.y, fill_w, track.h), scale);
            list.rounded_rect(fill, [1.5; 4], palette::ACCENT);
        }
    }
}
