//! Core pixel-stable UI widgets for Rudis: `TextInput`, `ScrollArea`, flat
//! buttons, and neutral cards.
//!
//! All text origins, baselines, selection rectangles, caret rectangles, and
//! scroll offsets are rounded to whole physical pixels so typography and
//! interactive highlights never shimmer or drift across fractional DPI scales.

use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};

use crate::scroll::{DEFAULT_SCROLL_ANIM_SPEED, ScrollState, ScrollbarGeometry};
use crate::{ElementState, KeyCode, Modifiers, MouseButtonKind, UiCursor, UiInputEvent};

/// Normalizes a scale factor to a safe finite positive value.
pub fn safe_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.5, 4.0)
    } else {
        1.0
    }
}

/// Converts a dp coordinate or step into a rounded physical pixel value.
pub fn round_px(dp: f32, scale: f32) -> f32 {
    let s = safe_scale(scale);
    if dp.is_finite() {
        (dp * s).round()
    } else {
        0.0
    }
}

/// Snaps a dp coordinate so that `result * scale` lands on an exact integer
/// physical pixel.
pub fn snap_dp(dp: f32, scale: f32) -> f32 {
    let s = safe_scale(scale);
    round_px(dp, s) / s
}

/// Snaps a dp rectangle's edges to whole physical pixels and converts back to dp.
pub fn snap_rect(r: Rect, scale: f32) -> Rect {
    let s = safe_scale(scale);
    let x1 = round_px(r.x, s);
    let y1 = round_px(r.y, s);
    let x2 = round_px(r.right(), s);
    let y2 = round_px(r.bottom(), s);
    Rect::new(
        x1 / s,
        y1 / s,
        (x2 - x1).max(0.0) / s,
        (y2 - y1).max(0.0) / s,
    )
}

/// Returns `true` when `(x, y)` is finite and lies inside `r`.
pub fn rect_contains(r: Rect, x: f32, y: f32) -> bool {
    x.is_finite()
        && y.is_finite()
        && r.w > 0.0
        && r.h > 0.0
        && x >= r.x
        && x <= r.right()
        && y >= r.y
        && y <= r.bottom()
}

/// Draws a neutral card with `palette::SURFACE` fill and `palette::BORDER` outline.
pub fn draw_card(list: &mut DrawList, rect: Rect, radius_dp: f32, scale: f32) {
    draw_card_with_fill(
        list,
        rect,
        radius_dp,
        palette::SURFACE,
        palette::BORDER,
        scale,
    );
}

/// Draws a flat rounded surface with an explicit fill and neutral border.
pub fn draw_card_with_fill(
    list: &mut DrawList,
    rect: Rect,
    radius_dp: f32,
    fill: Color,
    border: Color,
    scale: f32,
) {
    let snapped = snap_rect(rect, scale);
    let r = radius_dp.max(0.0);
    list.rounded_rect(snapped, [r; 4], fill);
    if border.a > 0.0 {
        list.rounded_rect_border(snapped, [r; 4], 1.0, border);
    }
}

/// Visual variant of a flat button (strictly no neon outlines or gradients).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonStyle {
    Primary,
    Secondary,
    Ghost,
    Danger,
    Success,
}

/// Interactive visual state of a button.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ButtonState {
    pub hovered: bool,
    pub pressed: bool,
    pub disabled: bool,
}

/// Visual descriptor for [`draw_button`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Button<'a> {
    pub label: &'a str,
    pub icon: Option<Icon>,
    pub style: ButtonStyle,
    pub state: ButtonState,
}

/// Sets `cursor` to [`UiCursor::Pointer`] when a button is hovered and enabled.
pub fn apply_button_cursor(state: ButtonState, cursor: &mut UiCursor) {
    if state.hovered && !state.disabled {
        *cursor = UiCursor::Pointer;
    }
}

/// Sets `cursor` to [`UiCursor::Pointer`] when `pointer` lies inside `rect` and not disabled.
pub fn apply_pointer_cursor(
    rect: Rect,
    pointer: Option<(f32, f32)>,
    disabled: bool,
    cursor: &mut UiCursor,
) {
    if !disabled && pointer.is_some_and(|(x, y)| rect_contains(rect, x, y)) {
        *cursor = UiCursor::Pointer;
    }
}

/// Sets `cursor` to [`UiCursor::Text`] when `pointer` lies inside `rect`.
pub fn apply_text_cursor(rect: Rect, pointer: Option<(f32, f32)>, cursor: &mut UiCursor) {
    if pointer.is_some_and(|(x, y)| rect_contains(rect, x, y)) {
        *cursor = UiCursor::Text;
    }
}

/// Measures the width in dp needed for a single-line button with `label` and optional `icon`.
pub fn measure_button_width(
    ts: &mut TextSystem,
    label: &str,
    icon: Option<Icon>,
    style: ButtonStyle,
    scale: f32,
) -> f32 {
    let s = safe_scale(scale);
    let font_size = 14.0;
    let icon_size = if icon.is_some() { 16.0 } else { 0.0 };
    let icon_gap = if icon.is_some() && !label.is_empty() {
        8.0
    } else {
        0.0
    };
    let text_w_dp = if label.is_empty() {
        0.0
    } else {
        let mut para = Paragraph::new(Wrap::Words);
        let text_style = if matches!(style, ButtonStyle::Primary) {
            TextStyle::sans_bold(font_size, palette::TEXT)
        } else {
            TextStyle::sans(font_size, palette::TEXT)
        };
        para.push(label, text_style);
        para.layout(ts, 10_000.0, s);
        (para.max_line_width_px() / s).ceil()
    };
    (icon_size + icon_gap + text_w_dp + 28.0).ceil()
}

/// Draws a flat rounded button with optional vector stroke icon and centered label.
pub fn draw_button(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    rect: Rect,
    button: Button<'_>,
    scale: f32,
) {
    let s = safe_scale(scale);
    let snapped = snap_rect(rect, s);
    let (fill, border, fg) = button_colors(button.style, button.state);

    let radius = 8.0;
    if fill.a > 0.0 {
        list.rounded_rect(snapped, [radius; 4], fill);
    }
    if border.a > 0.0 {
        list.rounded_rect_border(snapped, [radius; 4], 1.0, border);
    }

    let font_size = 14.0;
    let icon_size = if button.icon.is_some() { 16.0 } else { 0.0 };
    let icon_gap = if button.icon.is_some() && !button.label.is_empty() {
        8.0
    } else {
        0.0
    };

    let pad_x = if button.label.is_empty() { 4.0 } else { 8.0 };
    let inner_w = (snapped.w - pad_x * 2.0).max(0.0);
    let avail_text_w = (inner_w - icon_size - icon_gap).max(1.0);

    let mut para = Paragraph::new(Wrap::Words);
    if !button.label.is_empty() {
        let text_style = if matches!(button.style, ButtonStyle::Primary) {
            TextStyle::sans_bold(font_size, fg).ellipsis()
        } else {
            TextStyle::sans(font_size, fg).ellipsis()
        };
        para.push(button.label, text_style);
        para.layout(ts, avail_text_w, s);
    }

    let text_w_dp = para.max_line_width_px() / s;
    let content_w = icon_size + icon_gap + text_w_dp;
    let start_x_px = round_px(snapped.x + ((snapped.w - content_w) * 0.5).max(pad_x), s);

    let clip = snap_rect(
        Rect::new(
            snapped.x + pad_x,
            snapped.y + 1.0,
            inner_w,
            (snapped.h - 2.0).max(0.0),
        ),
        s,
    );
    list.push_clip(clip);

    if let Some(ic) = button.icon {
        let icon_y_px = round_px(snapped.y + ((snapped.h - icon_size) * 0.5).max(0.0), s);
        let icon_rect = Rect::new(start_x_px / s, icon_y_px / s, icon_size, icon_size);
        ts.draw_icon(list, icons, ic, icon_rect, fg);
    }

    if !button.label.is_empty() {
        let text_x_px = start_x_px + round_px(icon_size + icon_gap, s);
        let text_h_px = para.height_px() as f32;
        let text_y_px = (snapped.y * s + ((snapped.h * s - text_h_px) * 0.5).max(0.0)).round();
        ts.draw_paragraph(list, &para, text_x_px / s, text_y_px / s);
    }

    list.pop_clip();
}

fn button_colors(style: ButtonStyle, state: ButtonState) -> (Color, Color, Color) {
    if state.disabled {
        return (
            palette::CODE_BG,
            palette::BORDER,
            palette::TEXT_MUTED.with_alpha(0.6),
        );
    }
    match style {
        ButtonStyle::Primary => {
            let bg = if state.pressed {
                Color::hex(0x5E4798)
            } else if state.hovered {
                Color::hex(0x7F65BE)
            } else {
                palette::ACCENT
            };
            let border = if state.hovered && !state.pressed {
                Color::hex(0x9A82D6)
            } else {
                Color::TRANSPARENT
            };
            (bg, border, palette::TEXT)
        }
        ButtonStyle::Secondary => {
            let bg = if state.pressed {
                palette::BG
            } else if state.hovered {
                Color::hex(0x3B3E4D)
            } else {
                palette::CODE_BG
            };
            let border = if state.hovered && !state.pressed {
                palette::TEXT_MUTED
            } else {
                palette::BORDER
            };
            (bg, border, palette::TEXT)
        }
        ButtonStyle::Ghost => {
            let bg = if state.pressed {
                palette::TEXT.with_alpha(0.14)
            } else if state.hovered {
                palette::TEXT.with_alpha(0.08)
            } else {
                Color::TRANSPARENT
            };
            let fg = if state.hovered || state.pressed {
                palette::TEXT
            } else {
                palette::TEXT_SECONDARY
            };
            (bg, Color::TRANSPARENT, fg)
        }
        ButtonStyle::Danger => {
            let bg = if state.pressed {
                Color::hex(0xB83C46)
            } else if state.hovered {
                Color::hex(0xE4606A)
            } else {
                Color::hex(0xD44D57)
            };
            let border = if state.hovered && !state.pressed {
                Color::hex(0xF0838B)
            } else {
                Color::TRANSPARENT
            };
            (bg, border, palette::TEXT)
        }
        ButtonStyle::Success => {
            let bg = if state.pressed {
                Color::hex(0x469261)
            } else if state.hovered {
                Color::hex(0x68BF87)
            } else {
                Color::hex(0x57AD75)
            };
            let border = if state.hovered && !state.pressed {
                Color::hex(0x88D4A2)
            } else {
                Color::TRANSPARENT
            };
            (bg, border, palette::TEXT)
        }
    }
}

/// Vertical scroll area with smooth velocity-damped physics, draggable
/// scrollbar, integer-pixel snapped offset, and NaN/Inf guards.
#[derive(Clone, Debug, PartialEq)]
pub struct ScrollArea {
    state: ScrollState,
    viewport_h: f32,
    content_h: f32,
    hovered: bool,
    last_viewport: Option<Rect>,
}

impl Default for ScrollArea {
    fn default() -> Self {
        Self::new()
    }
}

impl ScrollArea {
    pub fn new() -> Self {
        Self {
            state: ScrollState::new(DEFAULT_SCROLL_ANIM_SPEED),
            viewport_h: 0.0,
            content_h: 0.0,
            hovered: false,
            last_viewport: None,
        }
    }

    /// Updates viewport and content heights, clamping target and current offsets.
    pub fn set_bounds(&mut self, viewport_height_dp: f32, content_height_dp: f32, _scale: f32) {
        self.viewport_h = if viewport_height_dp.is_finite() {
            viewport_height_dp.max(0.0)
        } else {
            0.0
        };
        self.content_h = if content_height_dp.is_finite() {
            content_height_dp.max(0.0)
        } else {
            0.0
        };
        let max = self.max_scroll_dp();
        self.state.clamp_target(0.0, max);
        self.state.clamp_current(0.0, max);
    }

    /// Maximum scrollable distance in dp.
    pub fn max_scroll_dp(&self) -> f32 {
        (self.content_h - self.viewport_h).max(0.0)
    }

    /// Applies a smooth vertical wheel delta in dp (positive scrolls down).
    /// Non-finite (`NaN` / `±inf`) deltas are safely ignored.
    pub fn scroll_by(&mut self, delta_y_dp: f32, _scale: f32) {
        if !delta_y_dp.is_finite() {
            return;
        }
        self.state.scroll_by(delta_y_dp);
        let max = self.max_scroll_dp();
        self.state.clamp_target(0.0, max);
    }

    /// Instantly jumps to `offset_dp`, cancelling any active scroll animation or drag.
    pub fn jump_to(&mut self, offset_dp: f32) {
        if !offset_dp.is_finite() {
            return;
        }
        let clamped = offset_dp.clamp(0.0, self.max_scroll_dp());
        self.state.jump_to(clamped);
    }

    /// Smoothly animates the scroll offset to `target_dp`, clamped to `[0.0, max_scroll_dp()]`.
    pub fn animate_to_dp(&mut self, target_dp: f32, scale: f32) {
        if !target_dp.is_finite() {
            return;
        }
        let clamped = target_dp.clamp(0.0, self.max_scroll_dp());
        let s = safe_scale(scale);
        if (clamped - self.state.current).abs() * s < 0.5 {
            self.state.jump_to(clamped);
        } else {
            self.state.animate_to(clamped);
        }
    }

    /// Shifts both `current` and `target` scroll offsets by `delta_dp` so prepended
    /// content keeps the visible anchor pinned without a jump or animation restart.
    pub fn shift_offset_dp(&mut self, delta_dp: f32, _scale: f32) {
        if !delta_dp.is_finite() || delta_dp == 0.0 {
            return;
        }
        let max = self.max_scroll_dp();
        let cur = if self.state.current.is_finite() {
            self.state.current
        } else {
            0.0
        };
        let tgt = if self.state.target.is_finite() {
            self.state.target
        } else {
            cur
        };
        self.state.current = (cur + delta_dp).clamp(0.0, max);
        self.state.target = (tgt + delta_dp).clamp(0.0, max);
        if self.state.current == self.state.target {
            self.state.velocity = 0.0;
        }
    }

    /// Returns `true` when the current scroll offset is within `threshold_dp` of the bottom.
    pub fn is_near_bottom(&self, threshold_dp: f32, scale: f32) -> bool {
        let threshold = if threshold_dp.is_finite() {
            threshold_dp.max(0.0)
        } else {
            0.0
        };
        (self.max_scroll_dp() - self.offset_dp(scale)) <= threshold
    }

    /// Instantly sets the scroll offset in dp (alias for [`Self::jump_to`]).
    pub fn set_offset(&mut self, offset_dp: f32) {
        self.jump_to(offset_dp);
    }

    /// Sets the scroll offset directly in dp, clamped to valid bounds.
    pub fn set_offset_dp(&mut self, offset_dp: f32, _scale: f32) {
        self.jump_to(offset_dp);
    }

    /// Advances smooth scroll physics by `dt_secs` seconds.
    /// Returns `true` when `current` changed on this tick.
    pub fn tick(&mut self, dt_secs: f32) -> bool {
        if self.state.is_dragging {
            return false;
        }
        let changed = self.state.update(dt_secs);
        let max = self.max_scroll_dp();
        self.state.clamp_target(0.0, max);
        self.state.clamp_current(0.0, max);
        changed
    }

    /// Returns `true` while smooth wheel animation is still converging.
    pub fn is_animating(&self) -> bool {
        !self.state.is_settled() && !self.state.is_dragging
    }

    /// Snaps any running smooth scroll animation immediately to its target.
    pub fn settle(&mut self) {
        let max = self.max_scroll_dp();
        self.state.clamp_target(0.0, max);
        self.state.jump_to(self.state.target);
    }

    /// Returns `true` while the user is actively dragging the scrollbar thumb.
    pub fn is_dragging(&self) -> bool {
        self.state.is_dragging
    }

    /// Returns `true` while the pointer hovers the interactive scrollbar lane.
    pub fn is_hovered(&self) -> bool {
        self.hovered
    }

    /// Pixel-stable rounded scroll offset in dp.
    pub fn offset(&self) -> f32 {
        self.state.current.round()
    }

    /// Current animation target offset in dp.
    pub fn target_dp(&self) -> f32 {
        self.state.target
    }

    /// Current scroll offset in exact integer physical pixels.
    pub fn offset_px(&self, scale: f32) -> f32 {
        round_px(self.state.current, scale)
    }

    /// Current scroll offset in dp, snapped to an integer physical pixel.
    pub fn offset_dp(&self, scale: f32) -> f32 {
        let s = safe_scale(scale);
        self.offset_px(s) / s
    }

    /// Computes shared scrollbar geometry for `viewport` at `scale`.
    pub fn geometry(&self, viewport: Rect, scale: f32) -> Option<ScrollbarGeometry> {
        ScrollbarGeometry::compute(
            viewport,
            self.viewport_h,
            self.content_h,
            self.state.current,
            self.hovered || self.state.is_dragging,
            scale,
        )
    }

    /// Handles a left mouse press in `viewport`. Returns `true` if the press
    /// landed in the scrollbar lane and initiated a thumb drag or track jump.
    pub fn handle_mouse_down(&mut self, x: f32, y: f32, viewport: Rect, scale: f32) -> bool {
        self.last_viewport = Some(viewport);
        if self.max_scroll_dp() <= 0.5 {
            return false;
        }
        let Some(geom) = self.geometry(viewport, scale) else {
            return false;
        };
        if !geom.lane_contains(x, y) {
            return false;
        }
        let Some((grab_offset, target)) = geom.press_target(y) else {
            return false;
        };
        self.state.stop_anim();
        self.state.current = target;
        self.state.target = target;
        self.state.velocity = 0.0;
        self.state.is_dragging = true;
        self.state.drag_offset = grab_offset;
        self.hovered = true;
        true
    }

    /// Updates scrollbar hover state and applies active thumb drag movement.
    /// Returns `true` while actively dragging (even if `x` leaves the lane).
    pub fn handle_mouse_move(&mut self, x: f32, y: f32, viewport: Rect, scale: f32) -> bool {
        self.last_viewport = Some(viewport);
        let Some(geom) = self.geometry(viewport, scale) else {
            self.hovered = false;
            if self.state.is_dragging {
                self.state.end_drag();
            }
            return false;
        };
        self.hovered = geom.lane_contains(x, y);
        if self.state.is_dragging {
            if let Some(target) = geom.drag_target(y, self.state.drag_offset) {
                self.state.current = target;
                self.state.target = target;
                self.state.velocity = 0.0;
            }
            return true;
        }
        false
    }

    /// Releases an active scrollbar thumb drag. Returns `true` if a drag ended.
    pub fn handle_mouse_up(&mut self) -> bool {
        if self.state.is_dragging {
            self.state.end_drag();
            true
        } else {
            false
        }
    }

    /// Draws a flat vertical scrollbar when content overflows the viewport.
    pub fn draw_scrollbar(&self, list: &mut DrawList, viewport: Rect, scale: f32) {
        if self.max_scroll_dp() <= 0.5 || viewport.h <= 16.0 {
            return;
        }
        let Some(geom) = self.geometry(viewport, scale) else {
            return;
        };
        let color = if self.state.is_dragging {
            palette::TEXT.with_alpha(0.85)
        } else if self.hovered {
            palette::TEXT_SECONDARY.with_alpha(0.75)
        } else {
            palette::TEXT_MUTED.with_alpha(0.45)
        };
        list.rounded_rect(geom.thumb_rect, [geom.radius; 4], color);
    }
}

/// Outcome of handling a single input event in [`TextInput`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TextInputOutcome {
    Ignored,
    Consumed,
    Changed,
    Submitted,
    CopyToClipboard(String),
    RequestPaste,
}

/// Computed pixel-snapped geometry for a [`TextInput`] frame.
///
/// Both rendering and tests use this exact structure so text, selection
/// rectangles, and caret rectangle always share one rounded baseline helper.
#[derive(Clone, Debug, PartialEq)]
pub struct TextInputGeometry {
    pub text_origin_px: (f32, f32),
    pub baseline_px: f32,
    pub selection_rects_px: Vec<Rect>,
    pub caret_rect_px: Rect,
    pub preedit_underline_px: Option<Rect>,
    pub content_height_dp: f32,
}

/// Single-line or multi-line editable text input with IME preedit, selection,
/// clipboard commands, password masking, and unified rounded baseline layout.
#[derive(Clone, Debug)]
pub struct TextInput {
    value: String,
    placeholder: String,
    cursor: usize,
    anchor: usize,
    focused: bool,
    masked: bool,
    multiline: bool,
    font_size: f32,
    pad_x: f32,
    pad_y: f32,
    dragging: bool,
    preedit: Option<(String, Option<(usize, usize)>)>,
    scroll_x_dp: f32,
    scroll_y: ScrollArea,
}

impl TextInput {
    pub fn single_line(placeholder: impl Into<String>) -> Self {
        Self {
            value: String::new(),
            placeholder: placeholder.into(),
            cursor: 0,
            anchor: 0,
            focused: false,
            masked: false,
            multiline: false,
            font_size: 14.0,
            pad_x: 12.0,
            pad_y: 8.0,
            dragging: false,
            preedit: None,
            scroll_x_dp: 0.0,
            scroll_y: ScrollArea::new(),
        }
    }

    pub fn multiline(placeholder: impl Into<String>) -> Self {
        let mut input = Self::single_line(placeholder);
        input.multiline = true;
        input
    }

    pub fn with_masked(mut self, masked: bool) -> Self {
        self.masked = masked;
        self
    }

    pub fn with_value(mut self, value: impl Into<String>) -> Self {
        self.set_value(value);
        self
    }

    pub fn with_font_size(mut self, font_size: f32) -> Self {
        if font_size.is_finite() && font_size >= 8.0 {
            self.font_size = font_size;
        }
        self
    }

    pub fn with_padding(mut self, pad_x: f32, pad_y: f32) -> Self {
        if pad_x.is_finite() && pad_x >= 0.0 {
            self.pad_x = pad_x;
        }
        if pad_y.is_finite() && pad_y >= 0.0 {
            self.pad_y = pad_y;
        }
        self
    }

    pub fn value(&self) -> &str {
        &self.value
    }

    pub fn set_value(&mut self, value: impl Into<String>) {
        self.value = self.sanitize_input(&value.into());
        self.cursor = self.value.len();
        self.anchor = self.cursor;
        self.preedit = None;
    }

    pub fn placeholder(&self) -> &str {
        &self.placeholder
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
        if !focused {
            self.dragging = false;
            self.preedit = None;
        }
    }

    pub fn is_masked(&self) -> bool {
        self.masked
    }

    pub fn is_multiline(&self) -> bool {
        self.multiline
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn selection_range(&self) -> Option<(usize, usize)> {
        if self.cursor == self.anchor {
            None
        } else if self.cursor < self.anchor {
            Some((self.cursor, self.anchor))
        } else {
            Some((self.anchor, self.cursor))
        }
    }

    pub fn select_all(&mut self) {
        self.anchor = 0;
        self.cursor = self.value.len();
    }

    pub fn set_selection(&mut self, anchor: usize, cursor: usize) {
        self.anchor = clamp_char_boundary(&self.value, anchor);
        self.cursor = clamp_char_boundary(&self.value, cursor);
    }

    pub fn preedit_text(&self) -> Option<&str> {
        self.preedit.as_ref().map(|(s, _)| s.as_str())
    }

    /// Advances smooth vertical scroll animation for multiline inputs.
    pub fn tick_animations(&mut self, dt_secs: f32) -> bool {
        if self.multiline {
            self.scroll_y.tick(dt_secs)
        } else {
            false
        }
    }

    /// Returns `true` when multiline vertical scroll is still animating.
    pub fn is_animating(&self) -> bool {
        self.multiline && self.scroll_y.is_animating()
    }

    /// Immediately snaps multiline vertical scroll animation to its target.
    pub fn settle_animations(&mut self) {
        if self.multiline {
            self.scroll_y.settle();
        }
    }

    /// Returns `true` when multiline scrollbar is hovered or dragged.
    pub fn is_scrollbar_active(&self) -> bool {
        self.multiline && (self.scroll_y.is_hovered() || self.scroll_y.is_dragging())
    }

    /// Returns `true` while the multiline scrollbar thumb is actively dragged.
    pub fn is_scrollbar_dragging(&self) -> bool {
        self.multiline && self.scroll_y.is_dragging()
    }

    /// Returns [`UiCursor::Pointer`] on the multiline scrollbar, [`UiCursor::Text`]
    /// when `pointer` lies inside `rect`, else [`UiCursor::Default`].
    pub fn desired_cursor(&self, rect: Rect, pointer: Option<(f32, f32)>) -> UiCursor {
        if self.is_scrollbar_active() {
            UiCursor::Pointer
        } else if pointer.is_some_and(|(x, y)| rect_contains(rect, x, y)) {
            UiCursor::Text
        } else {
            UiCursor::Default
        }
    }

    /// Unified rounded baseline helper computing the exact integer physical
    /// pixel coordinates for the text origin, line baseline, selection
    /// rectangles, caret rectangle, and IME preedit underline.
    pub fn layout_geometry(
        &self,
        ts: &mut TextSystem,
        rect: Rect,
        scale: f32,
    ) -> TextInputGeometry {
        let s = safe_scale(scale);
        let snapped = snap_rect(rect, s);
        let (para, display_map) = self.build_paragraph(ts, snapped, s);
        self.compute_geometry_from_paragraph(&para, &display_map, snapped, s)
    }

    /// Handles pointer, keyboard, IME, and clipboard events for this input.
    pub fn handle_event(
        &mut self,
        event: &UiInputEvent,
        rect: Rect,
        ts: &mut TextSystem,
        scale: f32,
    ) -> TextInputOutcome {
        let s = safe_scale(scale);
        match event {
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                modifiers,
            } => {
                if self.multiline && self.scroll_y.handle_mouse_down(*x_dp, *y_dp, rect, s) {
                    return TextInputOutcome::Consumed;
                }
                if !rect_contains(rect, *x_dp, *y_dp) {
                    if self.focused {
                        self.set_focused(false);
                    }
                    return TextInputOutcome::Ignored;
                }
                self.focused = true;
                self.preedit = None;
                self.dragging = true;
                let byte = self.hit_test_value_byte(ts, rect, s, *x_dp, *y_dp);
                self.cursor = byte;
                if !modifiers.shift {
                    self.anchor = byte;
                }
                TextInputOutcome::Consumed
            }
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                if self.multiline && self.scroll_y.handle_mouse_move(*x_dp, *y_dp, rect, s) {
                    return TextInputOutcome::Consumed;
                }
                if !self.dragging || !self.focused {
                    return TextInputOutcome::Ignored;
                }
                if x_dp.is_finite() && y_dp.is_finite() {
                    self.cursor = self.hit_test_value_byte(ts, rect, s, *x_dp, *y_dp);
                }
                TextInputOutcome::Consumed
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                ..
            } => {
                let mut consumed = self.scroll_y.handle_mouse_up();
                if self.dragging {
                    self.dragging = false;
                    consumed = true;
                }
                if consumed {
                    TextInputOutcome::Consumed
                } else {
                    TextInputOutcome::Ignored
                }
            }
            UiInputEvent::Scroll {
                delta_y_dp,
                x_dp,
                y_dp,
                ..
            } => {
                if self.multiline && rect_contains(rect, *x_dp, *y_dp) {
                    self.scroll_y.scroll_by(*delta_y_dp, s);
                    TextInputOutcome::Consumed
                } else {
                    TextInputOutcome::Ignored
                }
            }
            UiInputEvent::FocusChanged(false) => {
                self.dragging = false;
                self.scroll_y.handle_mouse_up();
                TextInputOutcome::Ignored
            }
            _ => {
                if !self.focused {
                    return TextInputOutcome::Ignored;
                }
                self.handle_focused_event(event)
            }
        }
    }

    fn handle_focused_event(&mut self, event: &UiInputEvent) -> TextInputOutcome {
        match event {
            UiInputEvent::Text(text) => {
                self.preedit = None;
                let clean = self.sanitize_input(text);
                if clean.is_empty() {
                    return TextInputOutcome::Ignored;
                }
                self.insert_str(&clean);
                TextInputOutcome::Changed
            }
            UiInputEvent::ImePreedit { text, cursor } => {
                if text.is_empty() {
                    self.preedit = None;
                } else {
                    let clean = self.sanitize_input(text);
                    if clean.is_empty() {
                        self.preedit = None;
                    } else {
                        self.preedit = Some((clean, *cursor));
                    }
                }
                TextInputOutcome::Consumed
            }
            UiInputEvent::ImeCommit(text) => {
                self.preedit = None;
                let clean = self.sanitize_input(text);
                if clean.is_empty() {
                    return TextInputOutcome::Consumed;
                }
                self.insert_str(&clean);
                TextInputOutcome::Changed
            }
            UiInputEvent::ClipboardText(text) => {
                self.preedit = None;
                let clean = self.sanitize_input(text);
                if clean.is_empty() {
                    return TextInputOutcome::Consumed;
                }
                self.insert_str(&clean);
                TextInputOutcome::Changed
            }
            UiInputEvent::KeyDown { key, modifiers, .. } => self.handle_key_down(*key, *modifiers),
            _ => TextInputOutcome::Ignored,
        }
    }

    fn handle_key_down(&mut self, key: KeyCode, modifiers: Modifiers) -> TextInputOutcome {
        if modifiers.primary() {
            match key {
                KeyCode::A => {
                    self.select_all();
                    return TextInputOutcome::Consumed;
                }
                KeyCode::C => {
                    if !self.masked
                        && let Some((start, end)) = self.selection_range()
                    {
                        return TextInputOutcome::CopyToClipboard(
                            self.value[start..end].to_string(),
                        );
                    }
                    return TextInputOutcome::Consumed;
                }
                KeyCode::X => {
                    if !self.masked
                        && let Some((start, end)) = self.selection_range()
                    {
                        let copied = self.value[start..end].to_string();
                        self.delete_selection();
                        return TextInputOutcome::CopyToClipboard(copied);
                    }
                    return TextInputOutcome::Consumed;
                }
                KeyCode::V => {
                    return TextInputOutcome::RequestPaste;
                }
                _ => {}
            }
        }

        match key {
            KeyCode::Enter => {
                if self.preedit.is_some() {
                    return TextInputOutcome::Consumed;
                }
                if self.multiline && modifiers.shift {
                    self.insert_str("\n");
                    TextInputOutcome::Changed
                } else {
                    TextInputOutcome::Submitted
                }
            }
            KeyCode::Backspace => {
                self.preedit = None;
                if self.delete_selection() {
                    return TextInputOutcome::Changed;
                }
                if self.cursor > 0 {
                    let prev = prev_char_boundary(&self.value, self.cursor);
                    self.value.drain(prev..self.cursor);
                    self.cursor = prev;
                    self.anchor = prev;
                    return TextInputOutcome::Changed;
                }
                TextInputOutcome::Consumed
            }
            KeyCode::Delete => {
                self.preedit = None;
                if self.delete_selection() {
                    return TextInputOutcome::Changed;
                }
                if self.cursor < self.value.len() {
                    let next = next_char_boundary(&self.value, self.cursor);
                    self.value.drain(self.cursor..next);
                    return TextInputOutcome::Changed;
                }
                TextInputOutcome::Consumed
            }
            KeyCode::Left => {
                self.preedit = None;
                if !modifiers.shift
                    && let Some((start, _)) = self.selection_range()
                {
                    self.cursor = start;
                    self.anchor = start;
                    return TextInputOutcome::Consumed;
                }
                self.cursor = prev_char_boundary(&self.value, self.cursor);
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
                TextInputOutcome::Consumed
            }
            KeyCode::Right => {
                self.preedit = None;
                if !modifiers.shift
                    && let Some((_, end)) = self.selection_range()
                {
                    self.cursor = end;
                    self.anchor = end;
                    return TextInputOutcome::Consumed;
                }
                self.cursor = next_char_boundary(&self.value, self.cursor);
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
                TextInputOutcome::Consumed
            }
            KeyCode::Home => {
                self.preedit = None;
                self.cursor = if self.multiline {
                    line_start_byte(&self.value, self.cursor)
                } else {
                    0
                };
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
                TextInputOutcome::Consumed
            }
            KeyCode::End => {
                self.preedit = None;
                self.cursor = if self.multiline {
                    line_end_byte(&self.value, self.cursor)
                } else {
                    self.value.len()
                };
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
                TextInputOutcome::Consumed
            }
            KeyCode::Up if self.multiline => {
                if self.preedit.is_some() {
                    return TextInputOutcome::Consumed;
                }
                self.cursor = move_cursor_vertical(&self.value, self.cursor, -1);
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
                TextInputOutcome::Consumed
            }
            KeyCode::Down if self.multiline => {
                if self.preedit.is_some() {
                    return TextInputOutcome::Consumed;
                }
                self.cursor = move_cursor_vertical(&self.value, self.cursor, 1);
                if !modifiers.shift {
                    self.anchor = self.cursor;
                }
                TextInputOutcome::Consumed
            }
            _ => TextInputOutcome::Ignored,
        }
    }

    /// Renders the text input box, selection highlight, text/placeholder,
    /// IME preedit underline, and caret using the unified rounded baseline helper.
    pub fn render(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        rect: Rect,
        scale: f32,
    ) -> TextInputGeometry {
        let s = safe_scale(scale);
        let snapped = snap_rect(rect, s);

        let border_color = if self.focused {
            palette::ACCENT_FOCUS
        } else {
            palette::BORDER
        };
        list.rounded_rect(snapped, [8.0; 4], palette::CODE_BG);
        list.rounded_rect_border(snapped, [8.0; 4], 1.0, border_color);

        let (para, display_map) = self.build_paragraph(ts, snapped, s);
        let inner_h = (snapped.h - self.pad_y * 2.0).max(1.0);
        let content_h_dp = para.height_dp();
        if self.multiline {
            self.scroll_y.set_bounds(inner_h, content_h_dp, s);
        }

        let mut geom = self.compute_geometry_from_paragraph(&para, &display_map, snapped, s);

        // Keep caret horizontally visible in single-line inputs.
        if !self.multiline {
            let inner_left_px = round_px(snapped.x + self.pad_x, s);
            let inner_right_px = round_px(snapped.right() - self.pad_x, s);
            if geom.caret_rect_px.x > inner_right_px - 2.0 {
                let shift_px = (geom.caret_rect_px.x - (inner_right_px - 2.0)).round();
                self.scroll_x_dp = (round_px(self.scroll_x_dp, s) + shift_px).max(0.0) / s;
                geom = self.compute_geometry_from_paragraph(&para, &display_map, snapped, s);
            } else if geom.caret_rect_px.x < inner_left_px {
                let shift_px = (inner_left_px - geom.caret_rect_px.x).round();
                self.scroll_x_dp = (round_px(self.scroll_x_dp, s) - shift_px).max(0.0) / s;
                geom = self.compute_geometry_from_paragraph(&para, &display_map, snapped, s);
            }
        }

        let clip = snap_rect(
            Rect::new(
                snapped.x + self.pad_x - 2.0,
                snapped.y + 2.0,
                (snapped.w - self.pad_x * 2.0 + 4.0).max(0.0),
                (snapped.h - 4.0).max(0.0),
            ),
            s,
        );
        list.push_clip(clip);

        // 1. Selection highlights (integer px converted cleanly to dp).
        let sel_color = palette::ACCENT.with_alpha(0.38);
        for r_px in &geom.selection_rects_px {
            let r_dp = Rect::new(r_px.x / s, r_px.y / s, r_px.w / s, r_px.h / s);
            list.rect(r_dp, sel_color);
        }

        // 2. Text or placeholder at the exact same rounded pixel origin.
        let show_placeholder = self.value.is_empty() && self.preedit.is_none();
        if show_placeholder {
            if !self.placeholder.is_empty() {
                let wrap_w = (snapped.w - self.pad_x * 2.0).max(0.0);
                if wrap_w >= 8.0 {
                    let mut ph = Paragraph::new(Wrap::Words);
                    ph.push(
                        &self.placeholder,
                        TextStyle::sans(self.font_size, palette::TEXT_MUTED).ellipsis(),
                    );
                    ph.layout(ts, wrap_w, s);
                    ts.draw_paragraph(
                        list,
                        &ph,
                        geom.text_origin_px.0 / s,
                        geom.text_origin_px.1 / s,
                    );
                }
            }
        } else {
            ts.draw_paragraph(
                list,
                &para,
                geom.text_origin_px.0 / s,
                geom.text_origin_px.1 / s,
            );
        }

        // 3. IME preedit underline.
        if let Some(ul) = geom.preedit_underline_px {
            let ul_dp = Rect::new(ul.x / s, ul.y / s, ul.w / s, ul.h / s);
            list.rect(ul_dp, palette::ACCENT_FOCUS);
        }

        // 4. Caret rectangle (only when focused).
        if self.focused {
            let c = geom.caret_rect_px;
            let caret_dp = Rect::new(c.x / s, c.y / s, c.w / s, c.h / s);
            list.rect(caret_dp, palette::TEXT);
        }

        list.pop_clip();

        if self.multiline {
            self.scroll_y.draw_scrollbar(list, snapped, s);
        }

        geom
    }

    fn hit_test_value_byte(
        &self,
        ts: &mut TextSystem,
        rect: Rect,
        scale: f32,
        x_dp: f32,
        y_dp: f32,
    ) -> usize {
        if self.value.is_empty() {
            return 0;
        }
        let s = safe_scale(scale);
        let snapped = snap_rect(rect, s);
        let (para, display_map) = self.build_paragraph(ts, snapped, s);
        let geom = self.compute_geometry_from_paragraph(&para, &display_map, snapped, s);
        let rel_x_px = x_dp * s - geom.text_origin_px.0;
        let rel_y_px = y_dp * s - geom.text_origin_px.1;
        let disp_byte = para.hit_test(rel_x_px, rel_y_px);
        display_map.display_byte_to_value_byte(&self.value, disp_byte)
    }

    fn build_paragraph(
        &self,
        ts: &mut TextSystem,
        rect: Rect,
        scale: f32,
    ) -> (Paragraph, DisplayMap) {
        let display_map = DisplayMap::build(
            &self.value,
            self.masked,
            self.cursor,
            self.anchor,
            self.preedit.as_ref().map(|(t, c)| (t.as_str(), *c)),
        );
        let mut para = Paragraph::new(Wrap::Words);
        let text_to_shape = if display_map.display_text.is_empty() {
            // Shape a space purely to measure line height / baseline when empty.
            " "
        } else {
            display_map.display_text.as_str()
        };
        para.push(
            text_to_shape,
            TextStyle::sans(self.font_size, palette::TEXT),
        );
        let max_w = if self.multiline {
            (rect.w - self.pad_x * 2.0).max(16.0)
        } else {
            100_000.0
        };
        para.layout(ts, max_w, scale);
        (para, display_map)
    }

    fn compute_geometry_from_paragraph(
        &self,
        para: &Paragraph,
        display_map: &DisplayMap,
        rect: Rect,
        scale: f32,
    ) -> TextInputGeometry {
        let s = safe_scale(scale);
        let line_h_px = para
            .lines()
            .first()
            .map_or((self.font_size * 1.3 * s).round(), |l| l.height as f32);

        let origin_x_px = if self.multiline {
            round_px(rect.x + self.pad_x, s)
        } else {
            round_px(rect.x + self.pad_x, s) - round_px(self.scroll_x_dp, s)
        };
        let origin_y_px = if self.multiline {
            round_px(rect.y + self.pad_y, s) - self.scroll_y.offset_px(s)
        } else {
            let rect_top_px = round_px(rect.y, s);
            let rect_h_px = round_px(rect.h, s);
            (rect_top_px + ((rect_h_px - line_h_px) * 0.5).max(0.0)).round()
        };

        let first_baseline_offset = para
            .lines()
            .first()
            .map_or((self.font_size * s).round(), |l| l.baseline as f32);
        let baseline_px = (origin_y_px + first_baseline_offset).round();

        let mut selection_rects_px = Vec::new();
        if !display_map.display_text.is_empty()
            && let Some((sel_start, sel_end)) = display_map.selection_bytes
            && sel_start < sel_end
        {
            let mut raw = Vec::new();
            para.range_rects(sel_start as u32..sel_end as u32, &mut raw);
            for r in raw {
                let sx = (origin_x_px + r.x * s).round();
                let sy = (origin_y_px + r.y * s).round();
                let sw = (r.w * s).round().max(1.0);
                let sh = (r.h * s).round().max(1.0);
                selection_rects_px.push(Rect::new(sx, sy, sw, sh));
            }
        }

        let caret_byte = if display_map.display_text.is_empty() {
            0
        } else {
            display_map.caret_byte
        };
        let cr = para.caret_rect(caret_byte as u32);
        let caret_w_px = (1.5 * s).round().max(1.0);
        let caret_h_px = if cr.h > 0.0 {
            (cr.h * s).round().max(1.0)
        } else {
            line_h_px.max(1.0)
        };
        let caret_rect_px = Rect::new(
            (origin_x_px + cr.x * s).round(),
            (origin_y_px + cr.y * s).round(),
            caret_w_px,
            caret_h_px,
        );

        let preedit_underline_px = display_map.preedit_bytes.and_then(|(ps, pe)| {
            if ps >= pe {
                return None;
            }
            let mut raw = Vec::new();
            para.range_rects(ps as u32..pe as u32, &mut raw);
            raw.first().map(|r| {
                let ux = (origin_x_px + r.x * s).round();
                let uy = (origin_y_px + (r.y + r.h) * s).round();
                let uw = (r.w * s).round().max(1.0);
                let uh = (1.5 * s).round().max(1.0);
                Rect::new(ux, uy, uw, uh)
            })
        });

        TextInputGeometry {
            text_origin_px: (origin_x_px, origin_y_px),
            baseline_px,
            selection_rects_px,
            caret_rect_px,
            preedit_underline_px,
            content_height_dp: para.height_dp(),
        }
    }

    fn insert_str(&mut self, text: &str) {
        self.delete_selection();
        let idx = clamp_char_boundary(&self.value, self.cursor);
        self.value.insert_str(idx, text);
        self.cursor = idx + text.len();
        self.anchor = self.cursor;
    }

    fn delete_selection(&mut self) -> bool {
        if let Some((start, end)) = self.selection_range() {
            self.value.drain(start..end);
            self.cursor = start;
            self.anchor = start;
            true
        } else {
            false
        }
    }

    fn sanitize_input(&self, raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut prev_cr = false;
        for ch in raw.chars() {
            if ch == '\r' {
                if self.multiline {
                    out.push('\n');
                }
                prev_cr = true;
                continue;
            }
            if ch == '\n' {
                if self.multiline && !prev_cr {
                    out.push('\n');
                }
                prev_cr = false;
                continue;
            }
            prev_cr = false;
            if ch == '\t' {
                out.push(' ');
            } else if !ch.is_control() {
                out.push(ch);
            }
        }
        out
    }
}

struct DisplayMap {
    display_text: String,
    masked: bool,
    caret_byte: usize,
    selection_bytes: Option<(usize, usize)>,
    preedit_bytes: Option<(usize, usize)>,
}

impl DisplayMap {
    fn build(
        value: &str,
        masked: bool,
        cursor: usize,
        anchor: usize,
        preedit: Option<(&str, Option<(usize, usize)>)>,
    ) -> Self {
        let cursor = clamp_char_boundary(value, cursor);
        let anchor = clamp_char_boundary(value, anchor);
        let mask_char = '•';

        if let Some((preedit_str, preedit_cursor)) = preedit {
            let (sel_start, sel_end) = if cursor <= anchor {
                (cursor, anchor)
            } else {
                (anchor, cursor)
            };
            let prefix = &value[..sel_start];
            let suffix = &value[sel_end..];
            let mut display_text = String::new();
            if masked {
                for _ in prefix.chars() {
                    display_text.push(mask_char);
                }
                let ps = display_text.len();
                for _ in preedit_str.chars() {
                    display_text.push(mask_char);
                }
                let pe = display_text.len();
                for _ in suffix.chars() {
                    display_text.push(mask_char);
                }
                return Self {
                    display_text,
                    masked,
                    caret_byte: pe,
                    selection_bytes: None,
                    preedit_bytes: Some((ps, pe)),
                };
            }
            display_text.push_str(prefix);
            let ps = display_text.len();
            display_text.push_str(preedit_str);
            let pe = display_text.len();
            display_text.push_str(suffix);
            let caret_in_preedit = preedit_cursor
                .map(|(_, end)| clamp_char_boundary(preedit_str, end))
                .unwrap_or(preedit_str.len());
            return Self {
                display_text,
                masked,
                caret_byte: ps + caret_in_preedit,
                selection_bytes: None,
                preedit_bytes: Some((ps, pe)),
            };
        }

        if !masked {
            let selection_bytes = if cursor == anchor {
                None
            } else if cursor < anchor {
                Some((cursor, anchor))
            } else {
                Some((anchor, cursor))
            };
            return Self {
                display_text: value.to_string(),
                masked: false,
                caret_byte: cursor,
                selection_bytes,
                preedit_bytes: None,
            };
        }

        let mask_len = mask_char.len_utf8();
        let char_count = value.chars().count();
        let mut display_text = String::with_capacity(char_count * mask_len);
        for _ in 0..char_count {
            display_text.push(mask_char);
        }
        let cursor_chars = value[..cursor].chars().count();
        let anchor_chars = value[..anchor].chars().count();
        let caret_byte = cursor_chars * mask_len;
        let anchor_byte = anchor_chars * mask_len;
        let selection_bytes = if caret_byte == anchor_byte {
            None
        } else if caret_byte < anchor_byte {
            Some((caret_byte, anchor_byte))
        } else {
            Some((anchor_byte, caret_byte))
        };
        Self {
            display_text,
            masked: true,
            caret_byte,
            selection_bytes,
            preedit_bytes: None,
        }
    }

    fn display_byte_to_value_byte(&self, value: &str, disp_byte: usize) -> usize {
        if !self.masked {
            return clamp_char_boundary(value, disp_byte);
        }
        let mask_len = '•'.len_utf8();
        let target_chars = disp_byte / mask_len;
        value
            .char_indices()
            .nth(target_chars)
            .map_or(value.len(), |(idx, _)| idx)
    }
}

/// Clamps `byte` to the nearest valid UTF-8 character boundary `<= byte`.
pub fn clamp_char_boundary(text: &str, byte: usize) -> usize {
    let mut idx = byte.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn prev_char_boundary(text: &str, byte: usize) -> usize {
    let idx = clamp_char_boundary(text, byte);
    if idx == 0 {
        return 0;
    }
    text[..idx]
        .char_indices()
        .next_back()
        .map_or(0, |(pos, _)| pos)
}

fn next_char_boundary(text: &str, byte: usize) -> usize {
    let idx = clamp_char_boundary(text, byte);
    if idx >= text.len() {
        return text.len();
    }
    let mut chars = text[idx..].chars();
    let Some(ch) = chars.next() else {
        return text.len();
    };
    idx + ch.len_utf8()
}

fn line_start_byte(text: &str, byte: usize) -> usize {
    let idx = clamp_char_boundary(text, byte);
    text[..idx].rfind('\n').map_or(0, |pos| pos + 1)
}

fn line_end_byte(text: &str, byte: usize) -> usize {
    let idx = clamp_char_boundary(text, byte);
    text[idx..].find('\n').map_or(text.len(), |rel| idx + rel)
}

fn char_col_to_byte(line: &str, col_chars: usize) -> usize {
    line.char_indices()
        .nth(col_chars)
        .map_or(line.len(), |(byte, _)| byte)
}

fn move_cursor_vertical(text: &str, byte: usize, delta_lines: isize) -> usize {
    let idx = clamp_char_boundary(text, byte);
    let cur_start = line_start_byte(text, idx);
    let cur_end = line_end_byte(text, idx);
    let col_chars = text[cur_start..idx].chars().count();

    if delta_lines < 0 {
        if cur_start == 0 {
            return 0;
        }
        let prev_end = cur_start - 1;
        let prev_start = line_start_byte(text, prev_end);
        prev_start + char_col_to_byte(&text[prev_start..prev_end], col_chars)
    } else if delta_lines > 0 {
        if cur_end >= text.len() {
            return text.len();
        }
        let next_start = cur_end + 1;
        let next_end = line_end_byte(text, next_start);
        next_start + char_col_to_byte(&text[next_start..next_end], col_chars)
    } else {
        idx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enter_event(shift: bool) -> UiInputEvent {
        UiInputEvent::KeyDown {
            key: KeyCode::Enter,
            modifiers: Modifiers {
                shift,
                ..Modifiers::default()
            },
            physical_key: None,
        }
    }

    #[test]
    fn single_line_ime_enter_consumes_without_submitting_or_clearing_preedit() {
        let mut ts = TextSystem::without_fallback();
        let rect = Rect::new(0.0, 0.0, 320.0, 40.0);
        let mut input = TextInput::single_line("placeholder");
        input.set_focused(true);

        let preedit = input.handle_event(
            &UiInputEvent::ImePreedit {
                text: "に".to_string(),
                cursor: Some((0, "に".len())),
            },
            rect,
            &mut ts,
            1.0,
        );
        assert_eq!(preedit, TextInputOutcome::Consumed);
        assert_eq!(input.preedit_text(), Some("に"));

        let enter_during_ime = input.handle_event(&enter_event(false), rect, &mut ts, 1.0);
        assert_eq!(enter_during_ime, TextInputOutcome::Consumed);
        assert_eq!(input.preedit_text(), Some("に"));
        assert!(input.value().is_empty());

        let commit = input.handle_event(
            &UiInputEvent::ImeCommit("日本".to_string()),
            rect,
            &mut ts,
            1.0,
        );
        assert_eq!(commit, TextInputOutcome::Changed);
        assert_eq!(input.preedit_text(), None);
        assert_eq!(input.value(), "日本");

        let enter_after_commit = input.handle_event(&enter_event(false), rect, &mut ts, 1.0);
        assert_eq!(enter_after_commit, TextInputOutcome::Submitted);
    }

    #[test]
    fn multiline_ime_enter_consumes_until_preedit_cleared() {
        let mut ts = TextSystem::without_fallback();
        let rect = Rect::new(0.0, 0.0, 320.0, 80.0);
        let mut input = TextInput::multiline("message");
        input.set_focused(true);

        let preedit = input.handle_event(
            &UiInputEvent::ImePreedit {
                text: "に".to_string(),
                cursor: Some((0, "に".len())),
            },
            rect,
            &mut ts,
            1.0,
        );
        assert_eq!(preedit, TextInputOutcome::Consumed);
        assert_eq!(input.preedit_text(), Some("に"));

        let enter_during_ime = input.handle_event(&enter_event(false), rect, &mut ts, 1.0);
        assert_eq!(enter_during_ime, TextInputOutcome::Consumed);
        assert_eq!(input.preedit_text(), Some("に"));

        let shift_enter_during_ime = input.handle_event(&enter_event(true), rect, &mut ts, 1.0);
        assert_eq!(shift_enter_during_ime, TextInputOutcome::Consumed);
        assert_eq!(input.preedit_text(), Some("に"));
        assert!(input.value().is_empty());

        let clear = input.handle_event(
            &UiInputEvent::ImePreedit {
                text: String::new(),
                cursor: None,
            },
            rect,
            &mut ts,
            1.0,
        );
        assert_eq!(clear, TextInputOutcome::Consumed);
        assert_eq!(input.preedit_text(), None);

        let enter_after_clear = input.handle_event(&enter_event(false), rect, &mut ts, 1.0);
        assert_eq!(enter_after_clear, TextInputOutcome::Submitted);
    }

    fn key_event(key: KeyCode, shift: bool) -> UiInputEvent {
        UiInputEvent::KeyDown {
            key,
            modifiers: Modifiers {
                shift,
                ..Modifiers::default()
            },
            physical_key: None,
        }
    }

    #[test]
    fn multiline_home_end_and_vertical_navigation_ascii_and_accented() {
        let mut ts = TextSystem::without_fallback();
        let rect = Rect::new(0.0, 0.0, 320.0, 120.0);
        let mut input = TextInput::multiline("message").with_value("ab\ncd\né");
        input.set_focused(true);
        assert_eq!(input.cursor(), "ab\ncd\né".len());

        // Home moves to start of current line ("é"), not byte 0.
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Home, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "ab\ncd\n".len());
        assert_eq!(input.selection_range(), None);

        // End moves to end of current line ("é").
        assert_eq!(
            input.handle_event(&key_event(KeyCode::End, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "ab\ncd\né".len());

        // Down on last line stays at end of last line.
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Down, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "ab\ncd\né".len());

        // Up from col 1 of "é" goes to col 1 of "cd" ("ab\nc|d\né").
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "ab\nc".len());
        assert!(input.value().is_char_boundary(input.cursor()));

        // End on middle line goes to end of "cd", not end of whole value.
        assert_eq!(
            input.handle_event(&key_event(KeyCode::End, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "ab\ncd".len());

        // Down from col 2 of "cd" clamps to end of 1-char "é" on UTF-8 boundary.
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Down, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "ab\ncd\né".len());
        assert!(input.value().is_char_boundary(input.cursor()));

        // Up twice reaches col 1 of first line ("a|b"), third Up moves to byte 0.
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "ab\nc".len());
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "a".len());
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), 0);
    }

    #[test]
    fn multiline_vertical_navigation_cyrillic_and_empty_lines() {
        let mut ts = TextSystem::without_fallback();
        let rect = Rect::new(0.0, 0.0, 320.0, 120.0);
        let text = "привет\nмир\n!";
        let mut input = TextInput::multiline("message").with_value(text);
        input.set_focused(true);

        // Start at end of "!", col 1 -> Up to col 1 of "мир" ("привет\nм|ир").
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "привет\nм".len());
        assert!(text.is_char_boundary(input.cursor()));

        // Up to col 1 of "привет" ("п|ривет").
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "п".len());
        assert!(text.is_char_boundary(input.cursor()));

        // End of "привет" (col 6) -> Down clamps to end of "мир" (col 3), then "!" (col 1).
        assert_eq!(
            input.handle_event(&key_event(KeyCode::End, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "привет".len());
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Down, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "привет\nмир".len());
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Down, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), text.len());

        // Empty middle line: "a\n\nb".
        let mut empty_mid = TextInput::multiline("message").with_value("a\n\nb");
        empty_mid.set_focused(true);
        // Move to end of first line ("a|").
        assert_eq!(
            empty_mid.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(empty_mid.cursor(), "a\n".len());
        assert_eq!(
            empty_mid.handle_event(&key_event(KeyCode::Home, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(empty_mid.cursor(), "a\n".len());
        assert_eq!(
            empty_mid.handle_event(&key_event(KeyCode::End, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(empty_mid.cursor(), "a\n".len());
        // Down from empty middle line goes to start of "b".
        assert_eq!(
            empty_mid.handle_event(&key_event(KeyCode::Down, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(empty_mid.cursor(), "a\n\n".len());
        // Up twice reaches start of "a".
        assert_eq!(
            empty_mid.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(empty_mid.cursor(), "a\n".len());
        assert_eq!(
            empty_mid.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(empty_mid.cursor(), 0);
    }

    #[test]
    fn multiline_shift_navigation_selects_and_ime_preedit_is_preserved() {
        let mut ts = TextSystem::without_fallback();
        let rect = Rect::new(0.0, 0.0, 320.0, 120.0);
        let text = "ab\ncd\né";
        let mut input = TextInput::multiline("message").with_value(text);
        input.set_focused(true);

        // Shift+Home selects current line ("é").
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Home, true), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(
            input.selection_range(),
            Some(("ab\ncd\n".len(), text.len()))
        );

        // Shift+Up extends selection to start of "cd".
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Up, true), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.selection_range(), Some(("ab\n".len(), text.len())));

        // Shift+Down shrinks selection back to start of "é".
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Down, true), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(
            input.selection_range(),
            Some(("ab\ncd\n".len(), text.len()))
        );

        // Collapse to start of middle line, then Shift+End selects "cd".
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "ab\n".len());
        assert_eq!(input.selection_range(), None);
        assert_eq!(
            input.handle_event(&key_event(KeyCode::End, true), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(
            input.selection_range(),
            Some(("ab\n".len(), "ab\ncd".len()))
        );

        // While IME preedit is active, Up/Down are consumed without clearing preedit or moving cursor.
        let cursor_before_ime = input.cursor();
        assert_eq!(
            input.handle_event(
                &UiInputEvent::ImePreedit {
                    text: "に".to_string(),
                    cursor: Some((0, "に".len())),
                },
                rect,
                &mut ts,
                1.0,
            ),
            TextInputOutcome::Consumed
        );
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.preedit_text(), Some("に"));
        assert_eq!(input.cursor(), cursor_before_ime);
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Down, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.preedit_text(), Some("に"));
        assert_eq!(input.cursor(), cursor_before_ime);
    }

    #[test]
    fn single_line_home_end_and_vertical_keys() {
        let mut ts = TextSystem::without_fallback();
        let rect = Rect::new(0.0, 0.0, 320.0, 40.0);
        let mut input = TextInput::single_line("search").with_value("привет");
        input.set_focused(true);

        // Single-line Up/Down are ignored.
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Up, false), rect, &mut ts, 1.0),
            TextInputOutcome::Ignored
        );
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Down, false), rect, &mut ts, 1.0),
            TextInputOutcome::Ignored
        );

        // Home/End move to start/end of full value, Shift+Home selects all.
        assert_eq!(
            input.handle_event(&key_event(KeyCode::Home, true), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), 0);
        assert_eq!(input.selection_range(), Some((0, "привет".len())));

        assert_eq!(
            input.handle_event(&key_event(KeyCode::End, false), rect, &mut ts, 1.0),
            TextInputOutcome::Consumed
        );
        assert_eq!(input.cursor(), "привет".len());
        assert_eq!(input.selection_range(), None);
    }
}
