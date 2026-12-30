//! Auto-update modal dialog rendered above all other Rudis screens.

use std::fmt::Write as _;

use rudis_core::ui_contract::{CoreCommand, UpdateOfferView, UpdateUiState};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};

use crate::widgets::{
    Button, ButtonState, ButtonStyle, ScrollArea, apply_pointer_cursor, draw_button,
    draw_card_with_fill, measure_button_width, rect_contains, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiCursor, UiInputEvent, Viewport};

/// Semantic identifier of an action button rendered in [`UpdateModalState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateModalButtonKind {
    Update,
    Later,
    SwitchServer,
    Quit,
    CancelDownload,
    Retry,
    RevealPath,
    Busy,
}

/// Laid-out button geometry and enabled state inside [`UpdateModalLayout`].
#[derive(Clone, Debug)]
pub struct UpdateModalButtonLayout {
    pub kind: UpdateModalButtonKind,
    pub rect: Rect,
    pub disabled: bool,
}

/// Cached layout rectangles of the update modal from the latest frame.
#[derive(Clone, Debug, Default)]
pub struct UpdateModalLayout {
    pub card_rect: Rect,
    pub notes_viewport_rect: Option<Rect>,
    pub progress_bar_rect: Option<Rect>,
    pub error_banner_rect: Option<Rect>,
    pub path_box_rect: Option<Rect>,
    pub buttons: Vec<UpdateModalButtonLayout>,
}

impl UpdateModalLayout {
    /// Returns the rectangle for the first button matching `kind`, if present.
    pub fn button_rect(&self, kind: UpdateModalButtonKind) -> Option<Rect> {
        self.buttons
            .iter()
            .find(|btn| btn.kind == kind)
            .map(|btn| btn.rect)
    }
}

/// Truncates a long path in the middle using `"..."` so both prefix and filename
/// remain visible without breaking word-wrapped layouts.
pub fn truncate_path_middle(path: &str, max_chars: usize) -> String {
    let char_count = path.chars().count();
    if char_count <= max_chars {
        return path.to_string();
    }
    if max_chars <= 3 {
        return ".".repeat(max_chars);
    }
    let avail = max_chars - 3;
    let head_len = (avail * 2) / 5;
    let tail_len = avail - head_len;

    let mut out = String::with_capacity(max_chars + 4);
    for ch in path.chars().take(head_len) {
        out.push(ch);
    }
    out.push_str("...");
    let skip_tail = char_count.saturating_sub(tail_len);
    for ch in path.chars().skip(skip_tail) {
        out.push(ch);
    }
    out
}

/// Interactive state for the global auto-update modal.
#[derive(Clone, Debug, Default)]
pub struct UpdateModalState {
    layout: UpdateModalLayout,
    notes_scroll: ScrollArea,
    hovered_button: Option<UpdateModalButtonKind>,
    pointer_down: bool,
    last_state_tag: u8,
    meta_text_buf: String,
    progress_text_buf: String,
}

impl UpdateModalState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when the update modal should be shown and capture input.
    pub fn is_visible(state: &UpdateUiState) -> bool {
        match state {
            UpdateUiState::Idle => false,
            UpdateUiState::Available { info, dismissed } => info.mandatory || !*dismissed,
            UpdateUiState::MandatoryUnsupported { .. }
            | UpdateUiState::Downloading { .. }
            | UpdateUiState::Verifying { .. }
            | UpdateUiState::Installing { .. }
            | UpdateUiState::ReadyToRestart { .. }
            | UpdateUiState::ManualActionRequired { .. }
            | UpdateUiState::Failed { .. } => true,
        }
    }

    pub fn layout(&self) -> &UpdateModalLayout {
        &self.layout
    }

    pub fn notes_scroll(&self) -> &ScrollArea {
        &self.notes_scroll
    }

    /// Advances active smooth scroll animation for release notes.
    pub fn tick_animations(&mut self, dt_secs: f32) -> bool {
        self.notes_scroll.tick(dt_secs)
    }

    /// Returns `true` while release notes smooth scroll is still converging.
    pub fn has_active_animations(&self) -> bool {
        self.notes_scroll.is_animating()
    }

    /// Immediately snaps release notes scroll animation to its target offset.
    pub fn settle_animations(&mut self) {
        self.notes_scroll.settle();
    }

    /// Returns the desired mouse cursor for the update modal at `pointer`.
    pub fn desired_cursor(&self, state: &UpdateUiState, pointer: Option<(f32, f32)>) -> UiCursor {
        let mut cursor = UiCursor::Default;
        if !Self::is_visible(state) {
            return cursor;
        }
        for btn in &self.layout.buttons {
            if !btn.disabled {
                apply_pointer_cursor(btn.rect, pointer, false, &mut cursor);
            }
        }
        cursor
    }

    /// Handles a single input event while the update modal is visible.
    pub fn handle_event(
        &mut self,
        event: &UiInputEvent,
        state: &UpdateUiState,
        viewport: Viewport,
    ) -> Vec<UiAction> {
        if !Self::is_visible(state) {
            return Vec::new();
        }
        let mut actions = Vec::new();
        let s = safe_scale(viewport.scale);

        match event {
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } if is_dismissible(state) => {
                actions.push(UiAction::Core(CoreCommand::DismissUpdate));
            }
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                self.update_hover(*x_dp, *y_dp);
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: btn_state,
                x_dp,
                y_dp,
                ..
            } => {
                self.update_hover(*x_dp, *y_dp);
                self.pointer_down = *btn_state == ElementState::Pressed;
                if *btn_state == ElementState::Pressed {
                    if let Some(kind) = self.hit_enabled_button(*x_dp, *y_dp) {
                        if let Some(action) = action_for_button(kind, state) {
                            actions.push(action);
                        }
                    } else if self.layout.card_rect.w > 0.0
                        && !rect_contains(self.layout.card_rect, *x_dp, *y_dp)
                        && is_dismissible(state)
                    {
                        actions.push(UiAction::Core(CoreCommand::DismissUpdate));
                    }
                }
            }
            UiInputEvent::Scroll {
                delta_y_dp,
                x_dp,
                y_dp,
                ..
            } => {
                if let Some(notes_rect) = self.layout.notes_viewport_rect
                    && rect_contains(notes_rect, *x_dp, *y_dp)
                {
                    self.notes_scroll.scroll_by(*delta_y_dp, s);
                }
            }
            UiInputEvent::FocusChanged(false) => {
                self.pointer_down = false;
            }
            _ => {}
        }

        actions
    }

    /// Renders the dimmed backdrop and centered update modal card.
    pub fn render(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        state: &UpdateUiState,
        viewport: Viewport,
    ) {
        if !Self::is_visible(state) {
            self.layout = UpdateModalLayout::default();
            return;
        }
        let s = safe_scale(viewport.scale);
        let vw = viewport.width_dp();
        let vh = viewport.height_dp();

        let state_tag = state_discriminant(state);
        if self.last_state_tag != state_tag {
            self.last_state_tag = state_tag;
            self.notes_scroll.set_offset_dp(0.0, s);
            self.hovered_button = None;
            self.pointer_down = false;
        }

        // Full-viewport dimmed backdrop.
        list.rect(
            Rect::new(0.0, 0.0, vw, vh),
            Color::hex(0x0B0C10).with_alpha(0.72),
        );

        let pad_x = 20.0;
        let top_pad = 18.0;
        let bottom_pad = 18.0;
        let btn_h = 36.0;
        let btn_gap = 10.0;
        let card_w = 480.0_f32.min((vw - 32.0).max(260.0));
        let inner_w = (card_w - pad_x * 2.0).max(80.0);

        // Prepare content paragraphs according to the active state.
        let title_text = modal_title(state);
        let mut title_para = Paragraph::new(Wrap::Words);
        title_para.push(title_text, TextStyle::sans_bold(17.0, palette::TEXT));
        title_para.layout(ts, inner_w, s);
        let title_h = (title_para.height_px() as f32 / s).ceil();

        let explanation_para = modal_explanation(state).map(|text| {
            let mut p = Paragraph::new(Wrap::Words);
            p.push(text, TextStyle::sans(13.5, palette::TEXT_SECONDARY));
            p.layout(ts, inner_w, s);
            p
        });

        self.format_meta_line(state);
        let meta_para = if !self.meta_text_buf.is_empty() {
            let mut p = Paragraph::new(Wrap::Words);
            p.push(
                self.meta_text_buf.as_str(),
                TextStyle::sans(13.0, palette::TEXT_MUTED),
            );
            p.layout(ts, inner_w, s);
            Some(p)
        } else {
            None
        };

        let notes_text = modal_release_notes(state).filter(|n| !n.trim().is_empty());
        let max_notes_h = (vh - 300.0).clamp(84.0, 180.0);
        let notes_pad_x = 10.0;
        let notes_pad_y = 8.0;
        let notes_inner_w = (inner_w - notes_pad_x * 2.0 - 10.0).max(60.0);
        let notes_para = notes_text.map(|raw| {
            let normalized = normalize_line_endings(raw.trim());
            let mut p = Paragraph::new(Wrap::Words);
            p.push(&normalized, TextStyle::sans(13.0, palette::TEXT_SECONDARY));
            p.layout(ts, notes_inner_w, s);
            p
        });
        let notes_box_h = notes_para.as_ref().map(|p| {
            let content_h = (p.height_px() as f32 / s).ceil();
            let viewport_h = content_h.min(max_notes_h);
            self.notes_scroll.set_bounds(viewport_h, content_h, s);
            (viewport_h + notes_pad_y * 2.0).ceil()
        });

        let progress_spec = self.prepare_progress(state);
        let progress_para = progress_spec.as_ref().map(|_| {
            let mut p = Paragraph::new(Wrap::Words);
            p.push(
                self.progress_text_buf.as_str(),
                TextStyle::sans(13.0, palette::TEXT_SECONDARY),
            );
            p.layout(ts, inner_w, s);
            p
        });

        let error_para = if let UpdateUiState::Failed { message, .. } = state {
            let err_text_w = (inner_w - 42.0).max(60.0);
            let mut p = Paragraph::new(Wrap::Words);
            p.push(message, TextStyle::sans(13.0, palette::TEXT));
            p.layout(ts, err_text_w, s);
            Some(p)
        } else {
            None
        };
        let error_box_h = error_para
            .as_ref()
            .map(|p| ((p.height_px() as f32 / s).ceil() + 18.0).max(38.0));

        let path_para = if let UpdateUiState::ManualActionRequired {
            archive_path: Some(raw_path),
            ..
        } = state
        {
            let path_inner_w = (inner_w - 20.0).max(60.0);
            let mut max_chars = ((path_inner_w / 7.2).floor() as usize).clamp(18, 72);
            let p = loop {
                let truncated = truncate_path_middle(raw_path, max_chars);
                let mut candidate = Paragraph::new(Wrap::Words);
                candidate.push(&truncated, TextStyle::sans(12.5, palette::TEXT));
                candidate.layout(ts, path_inner_w, s);
                let fits = (candidate.max_line_width_px() / s) <= path_inner_w + 1.0
                    && candidate.lines().len() <= 1;
                if fits || max_chars <= 16 {
                    break candidate;
                }
                max_chars = max_chars.saturating_sub(4);
            };
            Some(p)
        } else {
            None
        };
        let path_box_h = path_para
            .as_ref()
            .map(|p| ((p.height_px() as f32 / s).ceil() + 16.0).max(34.0));

        // Compute total content height.
        let mut cursor_y = top_pad + title_h;
        if let Some(p) = &explanation_para {
            cursor_y += 10.0 + (p.height_px() as f32 / s).ceil();
        }
        if let Some(p) = &meta_para {
            cursor_y += 8.0 + (p.height_px() as f32 / s).ceil();
        }
        if let Some(h) = notes_box_h {
            cursor_y += 12.0 + h;
        }
        if let Some(p) = &progress_para {
            cursor_y += 14.0 + 10.0 + 8.0 + (p.height_px() as f32 / s).ceil();
        }
        if let Some(h) = error_box_h {
            cursor_y += 12.0 + h;
        }
        if let Some(h) = path_box_h {
            cursor_y += 12.0 + h;
        }

        let btn_specs = button_specs(state);
        let buttons_area_h = if btn_specs.is_empty() {
            0.0
        } else {
            18.0 + btn_h
        };
        let raw_card_h = cursor_y + buttons_area_h + bottom_pad;
        let card_h = raw_card_h.max(150.0).min((vh - 32.0).max(150.0));

        let card_rect = snap_rect(
            Rect::new((vw - card_w) * 0.5, (vh - card_h) * 0.5, card_w, card_h),
            s,
        );
        draw_card_with_fill(list, card_rect, 12.0, palette::SURFACE, palette::BORDER, s);

        let content_x = snap_dp(card_rect.x + pad_x, s);
        let mut y = snap_dp(card_rect.y + top_pad, s);

        // Title.
        ts.draw_paragraph(list, &title_para, content_x, y);
        y = snap_dp(y + title_h, s);

        // Explanation paragraph.
        if let Some(p) = &explanation_para {
            y = snap_dp(y + 10.0, s);
            ts.draw_paragraph(list, p, content_x, y);
            y = snap_dp(y + (p.height_px() as f32 / s).ceil(), s);
        }

        // Version / size / source host metadata.
        if let Some(p) = &meta_para {
            y = snap_dp(y + 8.0, s);
            ts.draw_paragraph(list, p, content_x, y);
            y = snap_dp(y + (p.height_px() as f32 / s).ceil(), s);
        }

        // Scrollable release notes box.
        let mut notes_viewport_rect = None;
        if let (Some(p), Some(box_h)) = (&notes_para, notes_box_h) {
            y = snap_dp(y + 12.0, s);
            let box_rect = snap_rect(Rect::new(content_x, y, inner_w, box_h), s);
            list.rounded_rect(box_rect, [8.0; 4], palette::CODE_BG);
            list.rounded_rect_border(box_rect, [8.0; 4], 1.0, palette::BORDER);

            let vp_rect = snap_rect(
                Rect::new(
                    box_rect.x + notes_pad_x,
                    box_rect.y + notes_pad_y,
                    (box_rect.w - notes_pad_x * 2.0 - 8.0).max(0.0),
                    (box_rect.h - notes_pad_y * 2.0).max(0.0),
                ),
                s,
            );
            list.push_clip(vp_rect);
            let text_y = snap_dp(vp_rect.y - self.notes_scroll.offset_dp(s), s);
            ts.draw_paragraph(list, p, vp_rect.x, text_y);
            list.pop_clip();
            self.notes_scroll.draw_scrollbar(list, box_rect, s);

            notes_viewport_rect = Some(box_rect);
            y = snap_dp(box_rect.bottom(), s);
        }

        // Progress bar + status text (no per-frame heap allocations for the bar).
        let mut progress_bar_rect = None;
        if let (Some((ratio, fill_color)), Some(p)) = (progress_spec, &progress_para) {
            y = snap_dp(y + 14.0, s);
            let bar_rect = snap_rect(Rect::new(content_x, y, inner_w, 10.0), s);
            list.rounded_rect(bar_rect, [5.0; 4], palette::CODE_BG);
            list.rounded_rect_border(bar_rect, [5.0; 4], 1.0, palette::BORDER);
            let fill_w = snap_dp(bar_rect.w * ratio.clamp(0.0, 1.0), s).clamp(0.0, bar_rect.w);
            if fill_w > 0.0 {
                let fill_rect = Rect::new(bar_rect.x, bar_rect.y, fill_w, bar_rect.h);
                list.rounded_rect(fill_rect, [5.0; 4], fill_color);
            }
            progress_bar_rect = Some(bar_rect);
            y = snap_dp(bar_rect.bottom() + 8.0, s);
            ts.draw_paragraph(list, p, content_x, y);
            y = snap_dp(y + (p.height_px() as f32 / s).ceil(), s);
        }

        // Red error banner.
        let mut error_banner_rect = None;
        if let (Some(p), Some(box_h)) = (&error_para, error_box_h) {
            y = snap_dp(y + 12.0, s);
            let banner_rect = snap_rect(Rect::new(content_x, y, inner_w, box_h), s);
            list.rounded_rect(banner_rect, [8.0; 4], palette::ERROR.with_alpha(0.14));
            list.rounded_rect_border(banner_rect, [8.0; 4], 1.0, palette::ERROR.with_alpha(0.55));
            let icon_size = 16.0;
            let icon_rect = snap_rect(
                Rect::new(
                    banner_rect.x + 12.0,
                    banner_rect.y + (banner_rect.h - icon_size) * 0.5,
                    icon_size,
                    icon_size,
                ),
                s,
            );
            ts.draw_icon(list, icons, Icon::Alert, icon_rect, palette::ERROR);
            let text_x = snap_dp(banner_rect.x + 36.0, s);
            let text_h = (p.height_px() as f32 / s).ceil();
            let text_y = snap_dp(banner_rect.y + ((banner_rect.h - text_h) * 0.5).max(8.0), s);
            ts.draw_paragraph(list, p, text_x, text_y);
            error_banner_rect = Some(banner_rect);
            y = snap_dp(banner_rect.bottom(), s);
        }

        // Middle-truncated archive path box.
        let mut path_box_rect = None;
        if let (Some(p), Some(box_h)) = (&path_para, path_box_h) {
            y = snap_dp(y + 12.0, s);
            let box_rect = snap_rect(Rect::new(content_x, y, inner_w, box_h), s);
            list.rounded_rect(box_rect, [6.0; 4], palette::CODE_BG);
            list.rounded_rect_border(box_rect, [6.0; 4], 1.0, palette::BORDER);
            let text_h = (p.height_px() as f32 / s).ceil();
            let text_x = snap_dp(box_rect.x + 10.0, s);
            let text_y = snap_dp(box_rect.y + ((box_rect.h - text_h) * 0.5).max(6.0), s);
            list.push_clip(box_rect);
            ts.draw_paragraph(list, p, text_x, text_y);
            list.pop_clip();
            path_box_rect = Some(box_rect);
        }

        // Action buttons row (right-aligned, scaled down proportionally if needed).
        let mut buttons = Vec::with_capacity(btn_specs.len());
        if !btn_specs.is_empty() {
            let raw_widths: Vec<f32> = btn_specs
                .iter()
                .map(|spec| measure_button_width(ts, spec.label, None, spec.style, s))
                .collect();
            let total_gaps = btn_gap * (btn_specs.len().saturating_sub(1) as f32);
            let avail_w = (inner_w - total_gaps).max(60.0);
            let raw_sum: f32 = raw_widths.iter().copied().sum();
            let widths: Vec<f32> = if raw_sum > avail_w && raw_sum > 0.0 {
                let ratio = avail_w / raw_sum;
                raw_widths.iter().map(|w| (*w * ratio).floor()).collect()
            } else {
                raw_widths
            };

            let btn_y = snap_dp(card_rect.bottom() - bottom_pad - btn_h, s);
            let mut right_edge = card_rect.right() - pad_x;
            // Lay out from right to left so the primary action sits at the right edge.
            for (spec, width) in btn_specs.iter().zip(widths.iter()).rev() {
                let rect = snap_rect(Rect::new(right_edge - *width, btn_y, *width, btn_h), s);
                right_edge = rect.x - btn_gap;
                let hovered = !spec.disabled && self.hovered_button == Some(spec.kind);
                let pressed = hovered && self.pointer_down;
                draw_button(
                    list,
                    ts,
                    icons,
                    rect,
                    Button {
                        label: spec.label,
                        icon: None,
                        style: spec.style,
                        state: ButtonState {
                            hovered,
                            pressed,
                            disabled: spec.disabled,
                        },
                    },
                    s,
                );
                buttons.push(UpdateModalButtonLayout {
                    kind: spec.kind,
                    rect,
                    disabled: spec.disabled,
                });
            }
            buttons.reverse();
        }

        self.layout = UpdateModalLayout {
            card_rect,
            notes_viewport_rect,
            progress_bar_rect,
            error_banner_rect,
            path_box_rect,
            buttons,
        };
    }

    fn update_hover(&mut self, x_dp: f32, y_dp: f32) {
        self.hovered_button = self.hit_enabled_button(x_dp, y_dp);
    }

    fn hit_enabled_button(&self, x_dp: f32, y_dp: f32) -> Option<UpdateModalButtonKind> {
        self.layout
            .buttons
            .iter()
            .find(|btn| !btn.disabled && rect_contains(btn.rect, x_dp, y_dp))
            .map(|btn| btn.kind)
    }

    fn format_meta_line(&mut self, state: &UpdateUiState) {
        self.meta_text_buf.clear();
        match state {
            UpdateUiState::Available { info, .. }
            | UpdateUiState::Downloading { info, .. }
            | UpdateUiState::Verifying { info }
            | UpdateUiState::Installing { info }
            | UpdateUiState::ReadyToRestart { info }
            | UpdateUiState::ManualActionRequired { info, .. }
            | UpdateUiState::Failed { info, .. } => {
                write_offer_meta(&mut self.meta_text_buf, info);
            }
            UpdateUiState::MandatoryUnsupported {
                current_version,
                latest_version,
                source_host,
                ..
            } => {
                let _ = write!(
                    self.meta_text_buf,
                    "v{current_version} → v{latest_version} · {source_host}"
                );
            }
            UpdateUiState::Idle => {}
        }
    }

    fn prepare_progress(&mut self, state: &UpdateUiState) -> Option<(f32, Color)> {
        self.progress_text_buf.clear();
        match state {
            UpdateUiState::Downloading {
                info,
                downloaded_bytes,
                total_bytes,
            } => {
                let total = if *total_bytes > 0 {
                    *total_bytes
                } else {
                    info.size_bytes
                };
                let ratio = if total > 0 {
                    (*downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };
                let dl_mb = *downloaded_bytes as f64 / (1024.0 * 1024.0);
                if total > 0 {
                    let tot_mb = total as f64 / (1024.0 * 1024.0);
                    let pct = (ratio * 100.0).round().clamp(0.0, 100.0) as u32;
                    let _ = write!(
                        self.progress_text_buf,
                        "{dl_mb:.1} / {tot_mb:.1} МБ ({pct}%)"
                    );
                } else {
                    let _ = write!(self.progress_text_buf, "{dl_mb:.1} МБ");
                }
                Some((ratio, palette::ACCENT))
            }
            UpdateUiState::Verifying { .. } => {
                self.progress_text_buf
                    .push_str("Проверка целостности (SHA-256)...");
                Some((1.0, palette::ACCENT))
            }
            UpdateUiState::Installing { .. } | UpdateUiState::ReadyToRestart { .. } => {
                self.progress_text_buf
                    .push_str("Установка обновления и перезапуск...");
                Some((1.0, palette::SUCCESS))
            }
            _ => None,
        }
    }
}

struct ButtonSpec {
    kind: UpdateModalButtonKind,
    label: &'static str,
    style: ButtonStyle,
    disabled: bool,
}

fn button_specs(state: &UpdateUiState) -> Vec<ButtonSpec> {
    match state {
        UpdateUiState::Idle => Vec::new(),
        UpdateUiState::Available { info, .. } => {
            if info.mandatory {
                let mut v = vec![ButtonSpec {
                    kind: UpdateModalButtonKind::Quit,
                    label: "Выйти",
                    style: ButtonStyle::Danger,
                    disabled: false,
                }];
                if info.can_switch_server {
                    v.push(ButtonSpec {
                        kind: UpdateModalButtonKind::SwitchServer,
                        label: "Сменить сервер",
                        style: ButtonStyle::Secondary,
                        disabled: false,
                    });
                }
                v.push(ButtonSpec {
                    kind: UpdateModalButtonKind::Update,
                    label: "Обновить сейчас",
                    style: ButtonStyle::Primary,
                    disabled: false,
                });
                v
            } else {
                vec![
                    ButtonSpec {
                        kind: UpdateModalButtonKind::Later,
                        label: "Позже",
                        style: ButtonStyle::Secondary,
                        disabled: false,
                    },
                    ButtonSpec {
                        kind: UpdateModalButtonKind::Update,
                        label: "Обновить",
                        style: ButtonStyle::Primary,
                        disabled: false,
                    },
                ]
            }
        }
        UpdateUiState::MandatoryUnsupported {
            can_switch_server, ..
        } => {
            let mut v = Vec::new();
            if *can_switch_server {
                v.push(ButtonSpec {
                    kind: UpdateModalButtonKind::SwitchServer,
                    label: "Сменить сервер",
                    style: ButtonStyle::Secondary,
                    disabled: false,
                });
            }
            v.push(ButtonSpec {
                kind: UpdateModalButtonKind::Quit,
                label: "Выйти",
                style: ButtonStyle::Danger,
                disabled: false,
            });
            v
        }
        UpdateUiState::Downloading { .. } => vec![ButtonSpec {
            kind: UpdateModalButtonKind::CancelDownload,
            label: "Отмена",
            style: ButtonStyle::Secondary,
            disabled: false,
        }],
        UpdateUiState::Verifying { .. } => vec![ButtonSpec {
            kind: UpdateModalButtonKind::Busy,
            label: "Проверка...",
            style: ButtonStyle::Secondary,
            disabled: true,
        }],
        UpdateUiState::Installing { .. } | UpdateUiState::ReadyToRestart { .. } => {
            vec![ButtonSpec {
                kind: UpdateModalButtonKind::Busy,
                label: "Установка...",
                style: ButtonStyle::Secondary,
                disabled: true,
            }]
        }
        UpdateUiState::Failed { info, .. } => {
            let mut v = Vec::new();
            if info.mandatory {
                v.push(ButtonSpec {
                    kind: UpdateModalButtonKind::Quit,
                    label: "Выйти",
                    style: ButtonStyle::Danger,
                    disabled: false,
                });
                if info.can_switch_server {
                    v.push(ButtonSpec {
                        kind: UpdateModalButtonKind::SwitchServer,
                        label: "Сменить сервер",
                        style: ButtonStyle::Secondary,
                        disabled: false,
                    });
                }
            } else {
                v.push(ButtonSpec {
                    kind: UpdateModalButtonKind::Later,
                    label: "Позже",
                    style: ButtonStyle::Secondary,
                    disabled: false,
                });
            }
            v.push(ButtonSpec {
                kind: UpdateModalButtonKind::Retry,
                label: "Повторить",
                style: ButtonStyle::Primary,
                disabled: false,
            });
            v
        }
        UpdateUiState::ManualActionRequired {
            info, archive_path, ..
        } => {
            let mut v = Vec::new();
            if info.mandatory {
                v.push(ButtonSpec {
                    kind: UpdateModalButtonKind::Quit,
                    label: "Выйти",
                    style: ButtonStyle::Danger,
                    disabled: false,
                });
                if info.can_switch_server {
                    v.push(ButtonSpec {
                        kind: UpdateModalButtonKind::SwitchServer,
                        label: "Сменить сервер",
                        style: ButtonStyle::Secondary,
                        disabled: false,
                    });
                }
            } else {
                v.push(ButtonSpec {
                    kind: UpdateModalButtonKind::Later,
                    label: "Позже",
                    style: ButtonStyle::Secondary,
                    disabled: false,
                });
            }
            if archive_path.is_some() {
                v.push(ButtonSpec {
                    kind: UpdateModalButtonKind::RevealPath,
                    label: "Открыть папку",
                    style: ButtonStyle::Primary,
                    disabled: false,
                });
            }
            v
        }
    }
}

fn action_for_button(kind: UpdateModalButtonKind, state: &UpdateUiState) -> Option<UiAction> {
    match kind {
        UpdateModalButtonKind::Update => Some(UiAction::Core(CoreCommand::StartUpdateDownload)),
        UpdateModalButtonKind::Later | UpdateModalButtonKind::SwitchServer => {
            Some(UiAction::Core(CoreCommand::DismissUpdate))
        }
        UpdateModalButtonKind::Quit => Some(UiAction::Quit),
        UpdateModalButtonKind::CancelDownload => {
            Some(UiAction::Core(CoreCommand::CancelUpdateDownload))
        }
        UpdateModalButtonKind::Retry => Some(UiAction::Core(CoreCommand::RetryUpdate)),
        UpdateModalButtonKind::RevealPath => {
            if let UpdateUiState::ManualActionRequired {
                archive_path: Some(path),
                ..
            } = state
            {
                Some(UiAction::RevealPath(path.clone()))
            } else {
                None
            }
        }
        UpdateModalButtonKind::Busy => None,
    }
}

fn is_dismissible(state: &UpdateUiState) -> bool {
    match state {
        UpdateUiState::Available { info, .. }
        | UpdateUiState::Failed { info, .. }
        | UpdateUiState::ManualActionRequired { info, .. } => !info.mandatory,
        UpdateUiState::Idle
        | UpdateUiState::MandatoryUnsupported { .. }
        | UpdateUiState::Downloading { .. }
        | UpdateUiState::Verifying { .. }
        | UpdateUiState::Installing { .. }
        | UpdateUiState::ReadyToRestart { .. } => false,
    }
}

fn modal_title(state: &UpdateUiState) -> &'static str {
    match state {
        UpdateUiState::Idle => "",
        UpdateUiState::Available { info, .. } => {
            if info.mandatory {
                "Требуется обновление Rudis"
            } else {
                "Доступно обновление Rudis"
            }
        }
        UpdateUiState::MandatoryUnsupported { .. } => "Требуется обновление Rudis",
        UpdateUiState::Downloading { .. } => "Загрузка обновления...",
        UpdateUiState::Verifying { .. } => "Проверка обновления...",
        UpdateUiState::Installing { .. } | UpdateUiState::ReadyToRestart { .. } => {
            "Установка обновления..."
        }
        UpdateUiState::ManualActionRequired { .. } => "Требуется ручная установка",
        UpdateUiState::Failed { .. } => "Ошибка обновления",
    }
}

fn modal_explanation(state: &UpdateUiState) -> Option<&str> {
    match state {
        UpdateUiState::Available { info, .. } if info.mandatory => Some(
            "Текущая версия больше не поддерживается сервером. Чтобы продолжить, установите обновление.",
        ),
        UpdateUiState::MandatoryUnsupported { .. } => Some(
            "Текущая версия больше не поддерживается сервером, а автоматическое обновление для вашей платформы недоступно. Установите новую версию вручную.",
        ),
        UpdateUiState::ManualActionRequired { message, .. } => Some(message.as_str()),
        _ => None,
    }
}

fn modal_release_notes(state: &UpdateUiState) -> Option<&str> {
    match state {
        UpdateUiState::Available { info, .. } => info.release_notes.as_deref(),
        UpdateUiState::MandatoryUnsupported { release_notes, .. } => release_notes.as_deref(),
        _ => None,
    }
}

fn write_offer_meta(buf: &mut String, info: &UpdateOfferView) {
    let mb = info.size_bytes as f64 / (1024.0 * 1024.0);
    let _ = write!(
        buf,
        "v{} → v{} · {mb:.1} МБ · {}",
        info.current_version, info.latest_version, info.source_host
    );
    if !info.download_host.is_empty() && info.download_host != info.source_host {
        let _ = write!(buf, " (загрузка: {})", info.download_host);
    }
}

fn normalize_line_endings(input: &str) -> String {
    if !input.contains('\r') {
        return input.to_string();
    }
    input.replace("\r\n", "\n").replace('\r', "\n")
}

fn state_discriminant(state: &UpdateUiState) -> u8 {
    match state {
        UpdateUiState::Idle => 0,
        UpdateUiState::Available { .. } => 1,
        UpdateUiState::MandatoryUnsupported { .. } => 2,
        UpdateUiState::Downloading { .. } => 3,
        UpdateUiState::Verifying { .. } => 4,
        UpdateUiState::Installing { .. } => 5,
        UpdateUiState::ReadyToRestart { .. } => 6,
        UpdateUiState::ManualActionRequired { .. } => 7,
        UpdateUiState::Failed { .. } => 8,
    }
}
