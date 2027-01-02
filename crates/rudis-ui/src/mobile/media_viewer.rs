//! Fullscreen mobile media viewer (`ScreenId::MediaViewer`) for photos and GIFs.
//!
//! Features:
//! - Pinch-to-zoom and pan via [`PinchZoomState`].
//! - Dismiss via top-right `×` button, system `Back`, or downward swipe when at 1× zoom.
//! - Bottom action button «Сохранить в Загрузки» emitting
//!   [`ShellEffect::SaveToDownloads`] (or requesting [`CoreCommand::DownloadAttachment`]
//!   first if the file is not yet downloaded locally).

use rudis_core::ui_contract::{AppStateSnapshot, AttachmentLoadState, CoreCommand};
use rudis_draw::{DrawList, Rect, palette};
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::widgets::{rect_contains, round_px, snap_rect};

use super::gesture::{
    GestureDrag, GestureNodeId, GestureTarget, PinchZoomState, safe_mobile_scale,
};
use super::{ImageCacheKey, ImageTextureCache, MobileInsets, ShellEffect, VIEWER_PX};

/// Reserved `GestureNodeId` range for `MediaViewer`.
pub(crate) const VIEWER_NODE_MIN: u64 = 40_000;
pub(crate) const VIEWER_NODE_MAX: u64 = 49_999;

const NODE_VIEWER_CLOSE: GestureNodeId = GestureNodeId(40_000);
const NODE_VIEWER_SAVE: GestureNodeId = GestureNodeId(40_001);
const NODE_VIEWER_DRAG_SCROLL: GestureNodeId = GestureNodeId(40_002);
const NODE_VIEWER_DRAG_SHEET: u8 = 3;
const VIEWER_SWIPE_DISMISS_DP: f32 = 120.0;

/// Metadata for the photo or GIF currently shown in [`MobileMediaViewer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaViewerItem {
    pub attachment_id: Option<Uuid>,
    pub gif_key: Option<String>,
    pub filename: String,
    pub mime_type: String,
    pub local_path: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Recorded layout geometry from the last render of [`MobileMediaViewer`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MobileMediaViewerLayout {
    pub close_rect: Rect,
    pub save_rect: Rect,
    pub media_rect: Rect,
    pub title_text: String,
    pub save_label: String,
    pub zoom_badge: Option<String>,
}

/// Outcome of handling a tap on [`MobileMediaViewer`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaViewerTapOutcome {
    pub close_viewer: bool,
    pub commands: Vec<CoreCommand>,
    pub shell_effects: Vec<ShellEffect>,
}

/// Arguments for [`MobileMediaViewer::render`].
pub(crate) struct MediaViewerRenderArgs<'a> {
    pub list: &'a mut DrawList,
    pub text: &'a mut TextSystem,
    pub images: &'a mut ImageTextureCache,
    pub snapshot: &'a AppStateSnapshot,
    pub pinch_zoom: PinchZoomState,
    pub insets: MobileInsets,
    pub viewport_px: (u32, u32),
    pub scale: f32,
}

/// Stateful controller for the fullscreen mobile `MediaViewer`.
#[derive(Clone, Debug, Default)]
pub struct MobileMediaViewer {
    item: Option<MediaViewerItem>,
    dismiss_drag_px: f32,
    pending_save_after_download: bool,
    original_requested: bool,
    last_fitted_size_px: (f32, f32),
    layout: MobileMediaViewerLayout,
}

impl MobileMediaViewer {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open(&mut self, item: MediaViewerItem) {
        self.item = Some(item);
        self.dismiss_drag_px = 0.0;
        self.pending_save_after_download = false;
        self.original_requested = false;
        self.last_fitted_size_px = (0.0, 0.0);
    }

    pub fn reset(&mut self) {
        self.item = None;
        self.dismiss_drag_px = 0.0;
        self.pending_save_after_download = false;
        self.original_requested = false;
        self.last_fitted_size_px = (0.0, 0.0);
        self.layout = MobileMediaViewerLayout::default();
    }

    /// Returns the fitted media size in physical pixels for pan clamping.
    #[must_use]
    pub fn fitted_size_px(
        &self,
        viewport_px: (u32, u32),
        insets: MobileInsets,
        scale: f32,
    ) -> (f32, f32) {
        if self.last_fitted_size_px.0 > 0.0 && self.last_fitted_size_px.1 > 0.0 {
            return self.last_fitted_size_px;
        }
        let s = safe_mobile_scale(scale);
        let vw = (viewport_px.0 as f32 / s).round();
        let vh = (viewport_px.1 as f32 / s).round();
        let top_dp = (insets.top_px.max(0) as f32 / s).round();
        let bot_dp = (insets.bottom_px.max(0) as f32 / s).round();
        let header_y = (top_dp + 8.0).round();
        let save_y = (vh - bot_dp - 44.0 - 16.0).round();
        let area_top = (header_y + 52.0).round();
        let area_bot = (save_y - 12.0).round();
        let area_h = (area_bot - area_top).max(80.0);
        let (bw, bh) = self.compute_fitted_size((vw - 16.0).max(80.0), area_h);
        ((bw * s).round(), (bh * s).round())
    }

    #[must_use]
    pub fn item(&self) -> Option<&MediaViewerItem> {
        self.item.as_ref()
    }

    #[must_use]
    pub fn layout(&self) -> &MobileMediaViewerLayout {
        &self.layout
    }

    #[must_use]
    pub fn dismiss_drag_px(&self) -> f32 {
        self.dismiss_drag_px
    }

    pub fn set_dismiss_drag_px(&mut self, offset_px: f32) {
        if offset_px.is_finite() {
            self.dismiss_drag_px = offset_px.max(0.0).round();
        }
    }

    /// Evaluates whether a downward swipe release should dismiss the viewer.
    #[must_use]
    pub fn release_swipe_drag(&mut self, close_hint: bool, scale: f32) -> bool {
        let s = safe_mobile_scale(scale);
        let threshold_px = (VIEWER_SWIPE_DISMISS_DP * s).round();
        let should_close = close_hint || self.dismiss_drag_px >= threshold_px;
        self.dismiss_drag_px = 0.0;
        should_close
    }

    /// Returns a hit-test target at `(x_px, y_px)` in physical pixels.
    #[must_use]
    pub fn hit_test(&self, x_px: f32, y_px: f32, scale: f32, pinch_scale: f32) -> GestureTarget {
        let s = safe_mobile_scale(scale);
        let x = x_px / s;
        let y = y_px / s;
        if rect_contains(self.layout.close_rect, x, y) {
            return GestureTarget {
                tap: Some(NODE_VIEWER_CLOSE),
                ..GestureTarget::default()
            };
        }
        if rect_contains(self.layout.save_rect, x, y) {
            return GestureTarget {
                tap: Some(NODE_VIEWER_SAVE),
                ..GestureTarget::default()
            };
        }
        let drag = if pinch_scale > 1.01 {
            GestureDrag::Pan2D(NODE_VIEWER_DRAG_SCROLL)
        } else {
            GestureDrag::Sheet(NODE_VIEWER_DRAG_SHEET)
        };
        GestureTarget {
            drag,
            ..GestureTarget::default()
        }
    }

    /// Handles a tap on `close` (`×`) or «Сохранить в Загрузки».
    pub fn handle_tap(&mut self, node_id: GestureNodeId) -> MediaViewerTapOutcome {
        let mut out = MediaViewerTapOutcome::default();
        if node_id == NODE_VIEWER_CLOSE {
            out.close_viewer = true;
            return out;
        }
        if node_id == NODE_VIEWER_SAVE
            && let Some(item) = &self.item
        {
            if let Some(local_path) = item.local_path.clone() {
                out.shell_effects.push(ShellEffect::SaveToDownloads {
                    local_path,
                    filename: item.filename.clone(),
                    mime: item.mime_type.clone(),
                });
                self.pending_save_after_download = false;
            } else if let Some(att_id) = item.attachment_id {
                out.commands.push(CoreCommand::DownloadAttachment {
                    attachment_id: att_id,
                    save_path: None,
                });
                self.pending_save_after_download = true;
            }
        }
        out
    }

    /// Refreshes `item.local_path` from `snapshot.attachment_states` and emits
    /// [`ShellEffect::SaveToDownloads`] if a queued download just finished.
    pub fn sync_pending_save(&mut self, snapshot: &AppStateSnapshot) -> Option<ShellEffect> {
        let item = self.item.as_mut()?;
        let att_id = item.attachment_id?;
        if let Some(AttachmentLoadState::Ready {
            local_path: Some(path),
        }) = snapshot.attachment_states.get(&att_id)
        {
            item.local_path = Some(path.clone());
            if self.pending_save_after_download {
                self.pending_save_after_download = false;
                return Some(ShellEffect::SaveToDownloads {
                    local_path: path.clone(),
                    filename: item.filename.clone(),
                    mime: item.mime_type.clone(),
                });
            }
        }
        None
    }

    /// Requests the full-resolution original attachment once per opened viewer session when the
    /// image is not yet decoded or only its 480 px preview is currently cached.
    pub fn sync_original_request(&mut self, snapshot: &AppStateSnapshot) -> Option<CoreCommand> {
        if self.original_requested {
            return None;
        }
        let att_id = self.item.as_ref()?.attachment_id?;
        let is_decoded = snapshot.decoded_images.contains_key(&att_id);
        let is_preview_only = snapshot.decoded_image_is_preview.contains(&att_id);
        if !is_decoded || is_preview_only {
            self.original_requested = true;
            return Some(CoreCommand::RequestImageOriginal {
                attachment_id: att_id,
            });
        }
        None
    }

    /// Renders the fullscreen media viewer and records interactive layout rects.
    pub(crate) fn render(&mut self, args: MediaViewerRenderArgs<'_>) {
        let s = safe_mobile_scale(args.scale);
        let vw = (args.viewport_px.0 as f32 / s).round();
        let vh = (args.viewport_px.1 as f32 / s).round();
        let top_dp = (args.insets.top_px.max(0) as f32 / s).round();
        let bot_dp = (args.insets.bottom_px.max(0) as f32 / s).round();
        let drag_dp = (self.dismiss_drag_px / s).round();
        let bg_alpha = (1.0 - (drag_dp / 360.0).clamp(0.0, 0.55)).clamp(0.45, 1.0);
        let full = Rect::new(0.0, 0.0, vw, vh);
        args.list
            .rounded_rect(full, [0.0; 4], palette::CODE_BG.with_alpha(bg_alpha));

        // Header bar with filename and close `×` button.
        let header_y = (top_dp + 8.0).round();
        let close_rect = snap_rect(Rect::new(vw - 56.0, header_y, 44.0, 44.0), s);
        args.list
            .rounded_rect(close_rect, [22.0; 4], palette::BTN_NEUTRAL);
        draw_centered_text(
            args.list,
            args.text,
            close_rect,
            "×",
            20.0,
            palette::TEXT,
            s,
        );

        let title = self
            .item
            .as_ref()
            .map(|i| i.filename.clone())
            .unwrap_or_else(|| "Просмотр".to_owned());
        let title_rect = snap_rect(Rect::new(16.0, header_y, (vw - 84.0).max(80.0), 44.0), s);
        draw_left_text(
            args.list,
            args.text,
            title_rect,
            &title,
            15.0,
            palette::TEXT,
            s,
        );

        // Bottom save bar.
        let save_h = 44.0;
        let save_y = (vh - bot_dp - save_h - 16.0).round();
        let save_rect = snap_rect(Rect::new(16.0, save_y, (vw - 32.0).max(120.0), save_h), s);
        let save_label = "Сохранить в Загрузки".to_owned();
        args.list
            .rounded_rect(save_rect, [10.0; 4], palette::ACCENT);
        draw_centered_text(
            args.list,
            args.text,
            save_rect,
            &save_label,
            14.5,
            palette::TEXT,
            s,
        );

        // Media canvas between top header and bottom bar.
        let area_top = (header_y + 52.0).round();
        let area_bot = (save_y - 12.0).round();
        let area_h = (area_bot - area_top).max(80.0);
        let (base_w, base_h) = self.compute_fitted_size((vw - 16.0).max(80.0), area_h);
        self.last_fitted_size_px = ((base_w * s).round(), (base_h * s).round());
        let zoom = args.pinch_zoom.scale.clamp(1.0, 4.0);
        let scaled_w = (base_w * zoom).round();
        let scaled_h = (base_h * zoom).round();
        let max_pan_x_dp = ((base_w * (zoom - 1.0)) * 0.5).max(0.0);
        let max_pan_y_dp = ((base_h * (zoom - 1.0)) * 0.5).max(0.0);
        let pan_x_dp = (args.pinch_zoom.pan_x_px / s)
            .clamp(-max_pan_x_dp, max_pan_x_dp)
            .round();
        let pan_y_dp = (args.pinch_zoom.pan_y_px / s)
            .clamp(-max_pan_y_dp, max_pan_y_dp)
            .round();
        let media_x = ((vw - scaled_w) * 0.5 + pan_x_dp).round();
        let media_y = (area_top + (area_h - scaled_h) * 0.5 + pan_y_dp + drag_dp).round();
        let media_rect = snap_rect(Rect::new(media_x, media_y, scaled_w, scaled_h), s);

        let drawn = self.draw_media_texture(args.list, args.images, args.snapshot, media_rect);
        if !drawn {
            args.list
                .rounded_rect(media_rect, [10.0; 4], palette::BG_PANEL);
            args.list
                .rounded_rect_border(media_rect, [10.0; 4], 1.0, palette::BORDER);
            draw_centered_text(
                args.list,
                args.text,
                media_rect,
                "Загрузка изображения…",
                14.0,
                palette::TEXT_SECONDARY,
                s,
            );
        }

        let zoom_badge = if zoom > 1.01 {
            let badge = format!("{zoom:.1}×");
            let br = snap_rect(Rect::new((vw - 64.0) * 0.5, area_top + 8.0, 64.0, 26.0), s);
            args.list
                .rounded_rect(br, [13.0; 4], palette::BG_PANEL.with_alpha(0.85));
            draw_centered_text(args.list, args.text, br, &badge, 12.5, palette::TEXT, s);
            Some(badge)
        } else {
            None
        };

        self.layout = MobileMediaViewerLayout {
            close_rect,
            save_rect,
            media_rect,
            title_text: title,
            save_label,
            zoom_badge,
        };
    }

    fn compute_fitted_size(&self, max_w: f32, max_h: f32) -> (f32, f32) {
        let (iw, ih) = self
            .item
            .as_ref()
            .and_then(|i| Some((i.width? as f32, i.height? as f32)))
            .filter(|(w, h)| *w > 0.0 && *h > 0.0)
            .unwrap_or((max_w, (max_w * 0.75).min(max_h)));
        let ratio = (max_w / iw).min(max_h / ih).min(1.0);
        (
            (iw * ratio).max(48.0).round(),
            (ih * ratio).max(48.0).round(),
        )
    }

    fn draw_media_texture(
        &self,
        list: &mut DrawList,
        images: &mut ImageTextureCache,
        snapshot: &AppStateSnapshot,
        media_rect: Rect,
    ) -> bool {
        let Some(item) = &self.item else {
            return false;
        };
        if let Some(att_id) = item.attachment_id
            && let Some(decoded) = snapshot.decoded_images.get(&att_id)
            && let Some(tid) = images.get_or_upload(
                ImageCacheKey::Attachment {
                    id: att_id,
                    max_dim: VIEWER_PX,
                },
                decoded.w,
                decoded.h,
                &decoded.rgba,
                list,
            )
        {
            list.image(media_rect, tid, [0.0, 0.0, 1.0, 1.0], 8.0, 1.0);
            return true;
        }
        if let Some(gif_key) = &item.gif_key
            && let Some(preview) = snapshot.gif_previews.get(gif_key)
            && let Some(decoded) = preview.decoded()
            && let Some(tid) = images.get_or_upload(
                ImageCacheKey::Gif {
                    id: gif_key.clone(),
                    frame_index: 0,
                },
                decoded.w,
                decoded.h,
                &decoded.rgba,
                list,
            )
        {
            list.image(media_rect, tid, [0.0, 0.0, 1.0, 1.0], 8.0, 1.0);
            return true;
        }
        false
    }
}

fn draw_centered_text(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    text: &str,
    size: f32,
    color: rudis_draw::Color,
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
    color: rudis_draw::Color,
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
mod tests {
    use std::sync::Arc;

    use rudis_core::{AppStateSnapshot, CoreCommand};
    use rudis_media::DecodedRgba;
    use uuid::Uuid;

    use super::{MediaViewerItem, MobileMediaViewer};

    fn sample_item(att_id: Uuid) -> MediaViewerItem {
        MediaViewerItem {
            attachment_id: Some(att_id),
            gif_key: None,
            filename: "photo.webp".to_owned(),
            mime_type: "image/webp".to_owned(),
            local_path: None,
            width: Some(1920),
            height: Some(1080),
        }
    }

    #[test]
    fn mobile_media_viewer_requests_original_once_when_preview_only_is_cached() {
        let att_id = Uuid::new_v4();
        let mut snap = AppStateSnapshot::default();
        snap.decoded_images.insert(
            att_id,
            Arc::new(DecodedRgba {
                w: 480,
                h: 270,
                has_alpha: false,
                rgba: vec![255; 480 * 270 * 4],
                frames: Vec::new(),
            }),
        );
        snap.decoded_image_is_preview.insert(att_id);

        let mut viewer = MobileMediaViewer::new();
        viewer.open(sample_item(att_id));

        assert_eq!(
            viewer.sync_original_request(&snap),
            Some(CoreCommand::RequestImageOriginal {
                attachment_id: att_id,
            })
        );
        // Subsequent frames while viewer stays open must not spam duplicate requests.
        assert_eq!(viewer.sync_original_request(&snap), None);

        // Once full original is cached (preview flag cleared), reopening emits no request.
        snap.decoded_image_is_preview.remove(&att_id);
        viewer.reset();
        viewer.open(sample_item(att_id));
        assert_eq!(viewer.sync_original_request(&snap), None);
    }
}
