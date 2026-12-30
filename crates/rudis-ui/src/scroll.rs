//! Smooth scroll physics and shared vertical scrollbar geometry.
//!
//! Physics ported 1-to-1 from `rriter/src/scroll.rs`: exponential velocity
//! smoothing with a square-root landing curve below 15 dp so scrolls feel
//! responsive on wheel impulses and settle cleanly to exact targets with zero
//! residual idle ticks.

use rudis_draw::Rect;

use crate::widgets::{rect_contains, safe_scale};

/// Default animation speed for smooth wheel scrolling (matches `rriter`).
pub const DEFAULT_SCROLL_ANIM_SPEED: f32 = 7.0;

/// Interactive hit-test width (in dp) for vertical scrollbars.
pub const SCROLLBAR_LANE_WIDTH_DP: f32 = 12.0;

/// Visual thumb thickness (in dp) at rest.
pub const SCROLLBAR_THUMB_WIDTH_DP: f32 = 5.0;

/// Visual thumb thickness (in dp) while hovered or dragged.
pub const SCROLLBAR_THUMB_ACTIVE_WIDTH_DP: f32 = 7.0;

/// Minimum thumb length (in dp) along the vertical axis.
pub const SCROLLBAR_MIN_THUMB_DP: f32 = 28.0;

/// Vertical track padding (in dp) from the top and bottom of the viewport.
pub const SCROLLBAR_TRACK_PAD_DP: f32 = 4.0;

/// Smooth 1D scroll state with velocity damping and scrollbar drag tracking.
#[derive(Clone, Debug, PartialEq)]
pub struct ScrollState {
    pub current: f32,
    pub target: f32,
    pub velocity: f32,
    pub anim_speed: f32,
    pub is_dragging: bool,
    pub drag_offset: f32,
}

impl Default for ScrollState {
    fn default() -> Self {
        Self::new(DEFAULT_SCROLL_ANIM_SPEED)
    }
}

impl ScrollState {
    pub fn new(anim_speed: f32) -> Self {
        let speed = if anim_speed.is_finite() && anim_speed > 0.0 {
            anim_speed
        } else {
            DEFAULT_SCROLL_ANIM_SPEED
        };
        Self {
            current: 0.0,
            target: 0.0,
            velocity: 0.0,
            anim_speed: speed,
            is_dragging: false,
            drag_offset: 0.0,
        }
    }

    /// Advances smooth scroll physics by `dt` seconds.
    ///
    /// Returns `true` when `current` changed or non-finite state was sanitized.
    pub fn update(&mut self, dt: f32) -> bool {
        if self.sanitize_non_finite() {
            return true;
        }
        if !dt.is_finite() || dt <= 0.0 {
            return false;
        }
        let dt = dt.min(0.016);
        let diff = self.target - self.current;
        let abs_diff = diff.abs();
        if abs_diff > 0.0 {
            let target_v = if abs_diff > 15.0 {
                diff * self.anim_speed
            } else {
                diff.signum() * abs_diff.sqrt() * (15.0_f32.sqrt() * self.anim_speed)
            };
            let v_factor = 1.0 - (-self.anim_speed * 4.0 * dt).exp();
            self.velocity += (target_v - self.velocity) * v_factor;
            let step = self.velocity * dt;

            if step.abs() >= abs_diff || diff.signum() != (diff - step).signum() || abs_diff < 0.01
            {
                self.current = self.target;
                self.velocity = 0.0;
            } else {
                self.current += step;
            }
            return true;
        }
        false
    }

    /// Returns `true` when not dragging and `current` has reached `target`.
    pub fn is_settled(&self) -> bool {
        !self.is_dragging
            && self.current.is_finite()
            && self.target.is_finite()
            && self.current == self.target
    }

    pub fn clamp_target(&mut self, min: f32, max: f32) {
        let (min, max) = finite_bounds(min, max);
        if !self.target.is_finite() {
            self.target = min;
            self.velocity = 0.0;
        }
        self.target = self.target.clamp(min, max);
        if self.target == self.current {
            self.velocity = 0.0;
        }
    }

    pub fn clamp_current(&mut self, min: f32, max: f32) {
        let (min, max) = finite_bounds(min, max);
        if !self.current.is_finite() {
            self.current = min;
            self.velocity = 0.0;
        }
        self.current = self.current.clamp(min, max);
        if self.current == self.target {
            self.velocity = 0.0;
        }
    }

    pub fn scroll_by(&mut self, delta: f32) {
        if delta.is_finite() {
            if !self.target.is_finite() {
                self.target = self.current.max(0.0);
            }
            self.target += delta;
        }
    }

    pub fn set_target(&mut self, target: f32) {
        if target.is_finite() {
            self.target = target;
        }
    }

    pub fn stop_anim(&mut self) {
        self.sanitize_non_finite();
        self.target = self.current.round();
        self.current = self.target;
        self.velocity = 0.0;
    }

    pub fn jump_to(&mut self, target: f32) {
        if !target.is_finite() {
            return;
        }
        self.current = target;
        self.target = target;
        self.velocity = 0.0;
        self.is_dragging = false;
        self.drag_offset = 0.0;
    }

    pub fn animate_to(&mut self, target: f32) {
        if !target.is_finite() {
            return;
        }
        self.target = target;
        self.velocity = 0.0;
        self.is_dragging = false;
        self.drag_offset = 0.0;
    }

    pub fn end_drag(&mut self) {
        self.is_dragging = false;
        self.drag_offset = 0.0;
    }

    pub fn reset(&mut self) {
        self.current = 0.0;
        self.target = 0.0;
        self.velocity = 0.0;
        self.is_dragging = false;
        self.drag_offset = 0.0;
    }

    fn sanitize_non_finite(&mut self) -> bool {
        let mut changed = false;
        if !self.current.is_finite() {
            self.current = 0.0;
            changed = true;
        }
        if !self.target.is_finite() {
            self.target = self.current;
            changed = true;
        }
        if !self.velocity.is_finite() {
            self.velocity = 0.0;
            changed = true;
        }
        if !self.anim_speed.is_finite() || self.anim_speed <= 0.0 {
            self.anim_speed = DEFAULT_SCROLL_ANIM_SPEED;
            changed = true;
        }
        if !self.drag_offset.is_finite() {
            self.drag_offset = 0.0;
            changed = true;
        }
        if changed {
            self.is_dragging = false;
            self.drag_offset = 0.0;
        }
        changed
    }
}

fn finite_bounds(min: f32, max: f32) -> (f32, f32) {
    let min = if min.is_finite() { min } else { 0.0 };
    let max = if max.is_finite() { max.max(min) } else { min };
    (min, max)
}

/// Exact 1D thumb interval along the scrollbar track.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarThumb {
    pub start: f32,
    pub len: f32,
}

/// Computes the exact thumb position and length along a track.
pub fn scrollbar_thumb(
    track_start: f32,
    track_len: f32,
    viewport_len: f32,
    content_len: f32,
    current_scroll: f32,
    min_thumb_len: f32,
) -> Option<ScrollbarThumb> {
    if !track_start.is_finite()
        || !track_len.is_finite()
        || !viewport_len.is_finite()
        || !content_len.is_finite()
        || !current_scroll.is_finite()
        || !min_thumb_len.is_finite()
        || track_len <= 0.0
        || viewport_len <= 0.0
        || content_len <= viewport_len
    {
        return None;
    }
    let max_scroll = content_len - viewport_len;
    let len = (viewport_len / content_len * track_len)
        .max(min_thumb_len)
        .min(track_len);
    let ratio = (current_scroll / max_scroll).clamp(0.0, 1.0);
    Some(ScrollbarThumb {
        start: track_start + ratio * (track_len - len),
        len,
    })
}

/// Maps a pointer coordinate along the track to `(grab_offset, target_scroll)`.
pub fn scrollbar_drag_target(
    pointer: f32,
    track_start: f32,
    track_len: f32,
    thumb: ScrollbarThumb,
    max_scroll: f32,
    drag_offset: Option<f32>,
) -> Option<(f32, f32)> {
    if !pointer.is_finite()
        || !track_start.is_finite()
        || !track_len.is_finite()
        || !thumb.start.is_finite()
        || !thumb.len.is_finite()
        || !max_scroll.is_finite()
        || drag_offset.is_some_and(|offset| !offset.is_finite())
        || track_len <= 0.0
        || max_scroll <= 0.0
        || thumb.len >= track_len
    {
        return None;
    }
    let default_offset = if pointer >= thumb.start && pointer <= thumb.start + thumb.len {
        pointer - thumb.start
    } else {
        thumb.len * 0.5
    };
    let offset = drag_offset.unwrap_or(default_offset);
    let ratio = (pointer - track_start - offset) / (track_len - thumb.len).max(0.0001);
    Some((offset, (ratio * max_scroll).clamp(0.0, max_scroll)))
}

/// Resolved, pixel-rounded layout of a vertical scrollbar in dp coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarGeometry {
    /// Interactive lane hitbox along the right edge of the viewport (dp).
    pub lane: Rect,
    pub track_start: f32,
    pub track_len: f32,
    /// Exact thumb along the vertical axis (dp); press/drag math uses this so grabs never jump.
    pub thumb: ScrollbarThumb,
    /// Painted thumb rectangle, snapped to integer physical pixels (expressed in dp).
    pub thumb_rect: Rect,
    /// Corner radius in dp (`thickness * 0.5`).
    pub radius: f32,
    pub max_scroll: f32,
    /// Current scroll offset clamped to `[0, max_scroll]`.
    pub offset: f32,
}

impl ScrollbarGeometry {
    /// Computes vertical scrollbar geometry for `viewport` at `scale`.
    ///
    /// Returns `None` when content does not overflow or inputs are invalid.
    pub fn compute(
        viewport: Rect,
        viewport_h: f32,
        content_h: f32,
        offset: f32,
        active: bool,
        scale: f32,
    ) -> Option<Self> {
        let s = safe_scale(scale);
        if !(viewport.x.is_finite()
            && viewport.y.is_finite()
            && viewport.w.is_finite()
            && viewport.h.is_finite()
            && viewport_h.is_finite()
            && content_h.is_finite()
            && offset.is_finite())
            || viewport.w <= 0.0
            || viewport.h <= 16.0
            || viewport_h <= 0.0
        {
            return None;
        }
        let max_scroll = content_h - viewport_h;
        if max_scroll <= 0.5 {
            return None;
        }
        let offset = offset.clamp(0.0, max_scroll);
        let lane_w = SCROLLBAR_LANE_WIDTH_DP.min(viewport.w);
        let lane = Rect::new(viewport.right() - lane_w, viewport.y, lane_w, viewport.h);
        let track_start = lane.y + SCROLLBAR_TRACK_PAD_DP;
        let track_len = (lane.h - 2.0 * SCROLLBAR_TRACK_PAD_DP).max(0.0);
        let thumb = scrollbar_thumb(
            track_start,
            track_len,
            viewport_h,
            content_h,
            offset,
            SCROLLBAR_MIN_THUMB_DP,
        )?;

        let thickness_dp = if active {
            SCROLLBAR_THUMB_ACTIVE_WIDTH_DP
        } else {
            SCROLLBAR_THUMB_WIDTH_DP
        }
        .min(lane.w);
        // Keep thumb centered at `viewport.right() - 5.5` across 5 dp and 7 dp widths.
        let right_gap_dp = if active { 2.0 } else { 3.0 };

        let track_start_px = (track_start * s).round();
        let track_end_px = ((track_start + track_len) * s).round();
        let thumb_y0_px = (thumb.start * s)
            .round()
            .clamp(track_start_px, track_end_px);
        let thumb_y1_px = ((thumb.start + thumb.len) * s)
            .round()
            .max(thumb_y0_px + 1.0)
            .min(track_end_px);
        let thumb_w_px = (thickness_dp * s).round().max(1.0);
        let thumb_x0_px = ((viewport.right() - right_gap_dp) * s).round() - thumb_w_px;

        let thumb_rect = Rect::new(
            thumb_x0_px / s,
            thumb_y0_px / s,
            thumb_w_px / s,
            (thumb_y1_px - thumb_y0_px).max(1.0) / s,
        );

        Some(Self {
            lane,
            track_start,
            track_len,
            thumb,
            thumb_rect,
            radius: thickness_dp * 0.5,
            max_scroll,
            offset,
        })
    }

    #[inline]
    pub fn lane_contains(&self, x: f32, y: f32) -> bool {
        rect_contains(self.lane, x, y)
    }

    #[inline]
    pub fn on_thumb(&self, y: f32) -> bool {
        y >= self.thumb_rect.y && y <= self.thumb_rect.bottom()
    }

    /// Maps a press in the lane to `(grab_offset, target_scroll)`.
    ///
    /// Pressing on the thumb preserves the grab point and current offset;
    /// pressing on the track centers the thumb under `y`.
    pub fn press_target(&self, y: f32) -> Option<(f32, f32)> {
        if !y.is_finite() {
            return None;
        }
        if self.on_thumb(y) {
            return Some((y - self.thumb.start, self.offset));
        }
        let grab_offset = self.thumb.len * 0.5;
        Some((grab_offset, self.drag_target(y, grab_offset)?))
    }

    /// Maps a drag pointer `y` with `grab_offset` to the clamped target scroll offset.
    pub fn drag_target(&self, y: f32, grab_offset: f32) -> Option<f32> {
        let (_, target) = scrollbar_drag_target(
            y,
            self.track_start,
            self.track_len,
            self.thumb,
            self.max_scroll,
            Some(grab_offset),
        )?;
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smooth_scroll_converges_and_settles() {
        assert_eq!(DEFAULT_SCROLL_ANIM_SPEED, 7.0);
        let mut s = ScrollState::new(DEFAULT_SCROLL_ANIM_SPEED);
        assert!(s.is_settled());
        s.scroll_by(120.0);
        assert!(!s.is_settled());

        let mut ticks = 0;
        while !s.is_settled() && ticks < 240 {
            let changed = s.update(1.0 / 120.0);
            assert!(changed);
            ticks += 1;
        }
        assert!(s.is_settled(), "scroll must settle within 2 seconds");
        assert_eq!(s.current, 120.0);
        assert_eq!(s.velocity, 0.0);
        assert!(!s.update(1.0 / 120.0));
    }

    #[test]
    fn smooth_scroll_sub_15_landing_curve_settles() {
        let mut s = ScrollState::new(DEFAULT_SCROLL_ANIM_SPEED);
        s.scroll_by(8.0);
        for _ in 0..120 {
            s.update(1.0 / 120.0);
            if s.is_settled() {
                break;
            }
        }
        assert!(s.is_settled());
        assert_eq!(s.current, 8.0);
    }

    #[test]
    fn smooth_scroll_clamps_large_dt_to_16ms_step() {
        let mut s_large = ScrollState::new(DEFAULT_SCROLL_ANIM_SPEED);
        let mut s_16ms = ScrollState::new(DEFAULT_SCROLL_ANIM_SPEED);
        s_large.scroll_by(400.0);
        s_16ms.scroll_by(400.0);

        assert!(s_large.update(0.1));
        assert!(s_16ms.update(0.016));
        assert!(
            (s_large.current - s_16ms.current).abs() < 1e-6,
            "update(0.1) must clamp dt to 0.016 (got {} vs {})",
            s_large.current,
            s_16ms.current
        );
        assert!((s_large.velocity - s_16ms.velocity).abs() < 1e-6);
    }

    #[test]
    fn non_finite_inputs_are_sanitized() {
        let mut s = ScrollState::new(DEFAULT_SCROLL_ANIM_SPEED);
        s.scroll_by(f32::NAN);
        s.scroll_by(f32::INFINITY);
        assert_eq!(s.target, 0.0);
        s.current = f32::NAN;
        assert!(s.update(0.016));
        assert_eq!(s.current, 0.0);
        assert!(s.is_settled());
    }

    #[test]
    fn scrollbar_geometry_press_and_drag_math() {
        let vp = Rect::new(0.0, 20.0, 300.0, 400.0);
        let geom = ScrollbarGeometry::compute(vp, 400.0, 2000.0, 400.0, false, 1.333)
            .expect("overflowing scrollbar");

        // Lane sits at right edge of viewport.
        assert!(geom.lane_contains(295.0, 100.0));
        assert!(!geom.lane_contains(200.0, 100.0));

        // Pixel-rounded thumb coordinates at scale 1.333.
        let s = 1.333_f32;
        assert!(((geom.thumb_rect.x * s) - (geom.thumb_rect.x * s).round()).abs() < 1e-3);
        assert!(((geom.thumb_rect.y * s) - (geom.thumb_rect.y * s).round()).abs() < 1e-3);
        assert!(((geom.thumb_rect.w * s) - (geom.thumb_rect.w * s).round()).abs() < 1e-3);
        assert!(((geom.thumb_rect.h * s) - (geom.thumb_rect.h * s).round()).abs() < 1e-3);

        // Press on thumb keeps exact current offset without jumping.
        let thumb_mid = geom.thumb_rect.y + geom.thumb_rect.h * 0.5;
        assert!(geom.on_thumb(thumb_mid));
        let (grab, target) = geom.press_target(thumb_mid).expect("thumb press");
        assert!((target - 400.0).abs() < 1e-3);

        // Dragging to bottom clamps to max_scroll.
        let bottom_target = geom.drag_target(vp.bottom() + 100.0, grab).expect("drag");
        assert_eq!(bottom_target, 1600.0);

        // Dragging to top clamps to 0.
        let top_target = geom.drag_target(vp.y - 100.0, grab).expect("drag");
        assert_eq!(top_target, 0.0);

        // Press on track below thumb jumps forward.
        let track_y = geom.thumb_rect.bottom() + 80.0;
        assert!(!geom.on_thumb(track_y));
        let (_, jumped) = geom.press_target(track_y).expect("track press");
        assert!(jumped > 400.0);
    }

    #[test]
    fn no_overflow_returns_none() {
        let vp = Rect::new(0.0, 0.0, 300.0, 400.0);
        assert!(ScrollbarGeometry::compute(vp, 400.0, 400.0, 0.0, false, 1.0).is_none());
        assert!(ScrollbarGeometry::compute(vp, 400.0, 200.0, 0.0, false, 1.0).is_none());
    }
}
