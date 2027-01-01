//! Mobile touch gesture recognizer and Android `OverScroller` scroll physics.
//!
//! Ported and adapted from `rlaude/crates/app-ui/src/{touch.rs,scroll.rs}`:
//! - [`VelocityTracker`]: 32-sample ring buffer, 100 ms horizon, 40 ms pause threshold.
//! - [`OverScroller`]: 100-point spline (`SCROLL_FRICTION = 0.015`, `INFLEXION = 0.35`)
//!   sampled from `frameTimeNanos` with integer-pixel rounding.
//! - [`GestureRecognizer`]: tap, long-press, vertical/horizontal scroll, fling,
//!   sheet drag/release, and two-finger pinch-to-zoom.
//! - [`PinchZoomState`]: clamped zoom/pan state for `MediaViewer` and fullscreen `LIVE`.

/// Spline samples (Android `NB_SAMPLES`).
const NB_SAMPLES: usize = 100;
/// Android `INFLEXION`.
const INFLEXION: f64 = 0.35;
const START_TENSION: f64 = 0.5;
const END_TENSION: f64 = 1.0;
/// Android `ViewConfiguration.getScrollFriction()`.
const SCROLL_FRICTION: f64 = 0.015;
/// Earth gravity (m/s^2), inches per metre, Android's 0.84 "look and feel"
/// tuning factor: `physical_coeff = G * 39.37 * ppi * 0.84`.
const GRAVITY_EARTH: f64 = 9.80665;
const INCHES_PER_METER: f64 = 39.37;
const LOOK_AND_FEEL: f64 = 0.84;

/// Velocity window (Android `VelocityTracker` horizon: 100 ms).
pub const VELOCITY_HORIZON_NS: u64 = 100_000_000;
/// No movement for this long before release means the finger had stopped (40 ms).
pub const POINTER_STOPPED_NS: u64 = 40_000_000;
/// Ring capacity for [`VelocityTracker`].
pub const TRACKER_CAPACITY: usize = 32;

pub const TOUCH_SLOP_LP: f32 = 8.0;
pub const TAP_MAX_NS: u64 = 400_000_000;
pub const LONG_PRESS_NS: u64 = 500_000_000;
pub const MIN_FLING_LP_S: f32 = 50.0;
pub const MAX_FLING_LP_S: f32 = 8_000.0;
pub const SHEET_CLOSE_LP: f32 = 80.0;
pub const SHEET_CLOSE_LP_S: f32 = 800.0;

/// Sanitizes display scale to a finite positive value.
#[inline]
#[must_use]
pub fn safe_mobile_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale >= 0.25 {
        scale
    } else {
        1.0
    }
}

/// Android spline deceleration rate `ln(0.78) / ln(0.9)`.
fn deceleration_rate() -> f64 {
    0.78_f64.ln() / 0.9_f64.ln()
}

/// Normalised spline position, `NB_SAMPLES + 1` points (Android `SPLINE_POSITION`).
#[derive(Clone, Debug)]
pub struct Spline {
    position: [f64; NB_SAMPLES + 1],
    /// `friction * physical_coeff` for the display density.
    friction_coeff: f64,
}

impl Spline {
    /// `scale`: px per dp (Android `density`); `ppi = density * 160`.
    #[must_use]
    pub fn new(scale: f32) -> Self {
        let p1 = START_TENSION * INFLEXION;
        let p2 = 1.0 - END_TENSION * (1.0 - INFLEXION);
        let mut position = [0.0; NB_SAMPLES + 1];
        let mut x_min = 0.0_f64;
        for (i, slot) in position.iter_mut().enumerate().take(NB_SAMPLES) {
            let alpha = i as f64 / NB_SAMPLES as f64;
            let mut x_max = 1.0_f64;
            let (mut x, mut coef);
            loop {
                x = x_min + (x_max - x_min) / 2.0;
                coef = 3.0 * x * (1.0 - x);
                let tx = coef * ((1.0 - x) * p1 + x * p2) + x * x * x;
                if (tx - alpha).abs() < 1e-5 {
                    break;
                }
                if tx > alpha {
                    x_max = x;
                } else {
                    x_min = x;
                }
            }
            *slot = coef * ((1.0 - x) * START_TENSION + x) + x * x * x;
        }
        position[NB_SAMPLES] = 1.0;
        let ppi = f64::from(safe_mobile_scale(scale)) * 160.0;
        let physical = GRAVITY_EARTH * INCHES_PER_METER * ppi * LOOK_AND_FEEL;
        Self {
            position,
            friction_coeff: SCROLL_FRICTION * physical,
        }
    }

    /// Fling distance (px, unsigned) and duration (ns) for `|velocity|` px/s.
    #[must_use]
    pub fn fling(&self, velocity: f64) -> (f64, u64) {
        if !velocity.is_finite() {
            return (0.0, 0);
        }
        let v = velocity.abs();
        if v <= 1e-3 {
            return (0.0, 0);
        }
        let rate = deceleration_rate();
        let l = (INFLEXION * v / self.friction_coeff).ln();
        if !l.is_finite() {
            return (0.0, 0);
        }
        let duration_s = (l / (rate - 1.0)).exp();
        let distance = self.friction_coeff * (rate / (rate - 1.0) * l).exp();
        if !duration_s.is_finite() || !distance.is_finite() || duration_s <= 0.0 || distance <= 0.0
        {
            return (0.0, 0);
        }
        (distance, (duration_s * 1e9) as u64)
    }

    /// Fraction of the distance covered at fraction `t` (`0..=1`) of the time.
    #[must_use]
    pub fn at(&self, t: f64) -> f64 {
        let t = if t.is_finite() {
            t.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let index = ((NB_SAMPLES as f64 * t) as usize).min(NB_SAMPLES - 1);
        let t_inf = index as f64 / NB_SAMPLES as f64;
        let t_sup = (index + 1) as f64 / NB_SAMPLES as f64;
        let d_inf = self.position[index];
        let d_sup = self.position[index + 1];
        d_inf + (t - t_inf) / (t_sup - t_inf) * (d_sup - d_inf)
    }
}

/// An active fling: scroll position is `start + distance * spline(t)`.
#[derive(Copy, Clone, Debug)]
pub struct Fling {
    pub start_ns: u64,
    pub start: f64,
    /// Signed distance in px.
    pub distance: f64,
    pub duration_ns: u64,
}

impl Fling {
    /// `velocity`: scroll velocity in px/s (positive = scroll offset grows).
    #[must_use]
    pub fn new(spline: &Spline, start_ns: u64, start: f64, velocity: f64) -> Self {
        let start = if start.is_finite() { start } else { 0.0 };
        let (d, duration_ns) = spline.fling(velocity);
        Self {
            start_ns,
            start,
            distance: d * velocity.signum(),
            duration_ns,
        }
    }

    /// Position at `now_ns` and whether the fling is over.
    #[must_use]
    pub fn sample(&self, spline: &Spline, now_ns: u64) -> (f64, bool) {
        if self.duration_ns == 0 {
            return (self.start + self.distance, true);
        }
        let elapsed = now_ns.saturating_sub(self.start_ns);
        if elapsed >= self.duration_ns {
            return (self.start + self.distance, true);
        }
        let t = elapsed as f64 / self.duration_ns as f64;
        (self.start + self.distance * spline.at(t), false)
    }
}

/// Stateful Android-style `OverScroller` with integer-pixel output and clamping.
#[derive(Clone, Debug)]
pub struct OverScroller {
    scale: f32,
    spline: Spline,
    fling: Option<Fling>,
    position: f64,
    min_px: i64,
    max_px: i64,
}

impl OverScroller {
    #[must_use]
    pub fn new(scale: f32) -> Self {
        let scale = safe_mobile_scale(scale);
        Self {
            scale,
            spline: Spline::new(scale),
            fling: None,
            position: 0.0,
            min_px: 0,
            max_px: 0,
        }
    }

    pub fn set_scale(&mut self, scale: f32) {
        let scale = safe_mobile_scale(scale);
        if (self.scale - scale).abs() > 1e-4 {
            self.scale = scale;
            self.spline = Spline::new(scale);
        }
    }

    pub fn set_position(&mut self, pos_px: f64) {
        if pos_px.is_finite() {
            self.position = pos_px;
        }
    }

    #[must_use]
    pub fn position_f64(&self) -> f64 {
        self.position
    }

    /// Current scroll position rounded to an integer physical pixel.
    #[must_use]
    pub fn position_px(&self) -> i64 {
        self.position.round() as i64
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.fling.is_some()
    }

    pub fn abort(&mut self) {
        self.fling = None;
    }

    /// Shifts the coordinate origin when content is prepended above the top,
    /// keeping `min_px` at its floor so an active upward fling continues
    /// smoothly into newly laid-out history without jumping.
    pub fn shift_origin_px(&mut self, delta_px: i64) {
        if delta_px == 0 {
            return;
        }
        self.max_px = self.max_px.saturating_add(delta_px).max(self.min_px);
        self.position += delta_px as f64;
        if let Some(fling) = &mut self.fling {
            fling.start += delta_px as f64;
        }
    }

    /// Starts a spline fling clamped to `[min_px, max_px]`.
    pub fn fling(
        &mut self,
        start_ns: u64,
        start_px: f64,
        velocity_px_s: f64,
        min_px: i64,
        max_px: i64,
    ) {
        let lo = min_px.min(max_px);
        let hi = min_px.max(max_px);
        self.min_px = lo;
        self.max_px = hi;
        let clamped_start = if start_px.is_finite() {
            start_px.clamp(lo as f64, hi as f64)
        } else {
            lo as f64
        };
        self.position = clamped_start;
        let fling = Fling::new(&self.spline, start_ns, clamped_start, velocity_px_s);
        if fling.duration_ns == 0 || fling.distance.abs() < 0.5 {
            self.fling = None;
        } else {
            self.fling = Some(fling);
        }
    }

    /// Advances the fling to `now_ns`. Returns `(rounded_px, still_active)`.
    pub fn advance(&mut self, now_ns: u64) -> (i64, bool) {
        let Some(fling) = self.fling else {
            return (self.position_px(), false);
        };
        let (raw, over) = fling.sample(&self.spline, now_ns);
        let lo = self.min_px as f64;
        let hi = self.max_px as f64;
        let clamped = raw.clamp(lo, hi);
        self.position = clamped;
        let hit_edge = (raw <= lo && fling.distance < 0.0) || (raw >= hi && fling.distance > 0.0);
        if over || hit_edge {
            self.fling = None;
            (self.position_px(), false)
        } else {
            (self.position_px(), true)
        }
    }
}

/// Fixed-size ring of recent pointer samples (no allocation).
#[derive(Clone, Debug)]
pub struct VelocityTracker {
    samples: [(u64, f32); TRACKER_CAPACITY],
    len: usize,
    head: usize,
}

impl Default for VelocityTracker {
    fn default() -> Self {
        Self {
            samples: [(0, 0.0); TRACKER_CAPACITY],
            len: 0,
            head: 0,
        }
    }
}

impl VelocityTracker {
    pub fn clear(&mut self) {
        self.len = 0;
        self.head = 0;
    }

    pub fn add(&mut self, t_ns: u64, y: f32) {
        if !y.is_finite() {
            return;
        }
        // Out-of-order timestamps are clamped so the fit stays well defined.
        let t_ns = match self.newest() {
            Some((last, _)) => t_ns.max(last),
            None => t_ns,
        };
        self.samples[self.head] = (t_ns, y);
        self.head = (self.head + 1) % TRACKER_CAPACITY;
        self.len = (self.len + 1).min(TRACKER_CAPACITY);
    }

    fn get(&self, back: usize) -> (u64, f32) {
        self.samples[(self.head + TRACKER_CAPACITY - 1 - back) % TRACKER_CAPACITY]
    }

    fn newest(&self) -> Option<(u64, f32)> {
        (self.len > 0).then(|| self.get(0))
    }

    /// Finger velocity in px/s: least-squares line through the samples of
    /// the last `VELOCITY_HORIZON_NS`; zero if the finger rested before the
    /// newest sample for longer than `POINTER_STOPPED_NS`.
    #[must_use]
    pub fn velocity(&self) -> f32 {
        if self.len < 2 {
            return 0.0;
        }
        let (t_new, _) = self.get(0);
        let (t_prev, _) = self.get(1);
        if t_new.saturating_sub(t_prev) > POINTER_STOPPED_NS {
            return 0.0;
        }
        let mut n = 0usize;
        let (mut st, mut sy) = (0.0_f64, 0.0_f64);
        while n < self.len {
            let (t, y) = self.get(n);
            if t_new.saturating_sub(t) > VELOCITY_HORIZON_NS {
                break;
            }
            st += (t as f64 - t_new as f64) * 1e-9;
            sy += f64::from(y);
            n += 1;
        }
        if n < 2 {
            return 0.0;
        }
        let (mt, my) = (st / n as f64, sy / n as f64);
        let (mut num, mut den) = (0.0_f64, 0.0_f64);
        for i in 0..n {
            let (t, y) = self.get(i);
            let dt = (t as f64 - t_new as f64) * 1e-9 - mt;
            num += dt * (f64::from(y) - my);
            den += dt * dt;
        }
        if den <= 1e-12 {
            return 0.0;
        }
        let v = (num / den) as f32;
        if v.is_finite() { v } else { 0.0 }
    }
}

/// Raw pointer action delivered from Android `MotionEvent` (or headless harness).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchAction {
    Down,
    Move,
    Up,
    Cancel,
}

/// Single pointer sample in physical surface pixels and monotonic nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TouchInput {
    pub action: TouchAction,
    pub pointer_id: i32,
    pub x: f32,
    pub y: f32,
    pub time_nanos: u64,
}

/// Opaque hit-target identifier for mobile gesture dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GestureNodeId(pub u64);

/// What a drag starting at the down point moves.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GestureDrag {
    #[default]
    None,
    Scroll(GestureNodeId),
    ScrollX(GestureNodeId),
    /// Free 2D pan without single-axis lock (used for zoomed media/video).
    Pan2D(GestureNodeId),
    /// Bottom sheet at this overlay layer index.
    Sheet(u8),
}

/// Hit-test description at the touch-down coordinate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GestureTarget {
    pub tap: Option<GestureNodeId>,
    pub long: Option<GestureNodeId>,
    pub pressed: Option<GestureNodeId>,
    pub drag: GestureDrag,
    pub scroll_x: Option<GestureNodeId>,
}

/// Recognized high-level mobile gesture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gesture {
    Tap(GestureNodeId),
    LongPress(GestureNodeId),
    /// Vertical drag delta in physical pixels (positive = finger moved down).
    Scroll {
        node: GestureNodeId,
        dy_px: f32,
    },
    /// Horizontal drag delta in physical pixels (positive = finger moved right).
    ScrollX {
        node: GestureNodeId,
        dx_px: f32,
    },
    ScrollXEnd {
        node: GestureNodeId,
    },
    /// Free 2D pan delta in physical pixels (positive `dx_px` = right, `dy_px` = down).
    Pan {
        node: GestureNodeId,
        dx_px: f32,
        dy_px: f32,
    },
    /// Release velocity in px/s (positive = finger moved down).
    Fling {
        node: GestureNodeId,
        v_px_s: f32,
    },
    /// Bottom sheet follows finger, `offset_px >= 0` below resting position.
    SheetDrag {
        layer: u8,
        offset_px: f32,
    },
    SheetRelease {
        layer: u8,
        close: bool,
    },
    /// Two-finger pinch scale factor around `(x_px, y_px)`.
    Pinch {
        factor: f32,
        x_px: f32,
        y_px: f32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Pending,
    Scroll(GestureNodeId),
    ScrollX(GestureNodeId),
    Pan2D(GestureNodeId),
    Sheet(u8),
    Pinch,
    Dead,
}

#[derive(Clone, Copy, Debug)]
struct Press {
    pointer: i32,
    x0: f32,
    y0: f32,
    t0: u64,
    pos: (f32, f32),
    last_x: f32,
    last_y: f32,
    mode: Mode,
    target: GestureTarget,
    second: Option<(i32, f32, f32)>,
    pinch_d: f32,
}

/// Stateful gesture recognizer shared by Android and `rudis-headless`.
#[derive(Clone, Debug)]
pub struct GestureRecognizer {
    scale: f32,
    press: Option<Press>,
    tracker: VelocityTracker,
}

impl GestureRecognizer {
    #[must_use]
    pub fn new(scale: f32) -> Self {
        Self {
            scale: safe_mobile_scale(scale),
            press: None,
            tracker: VelocityTracker::default(),
        }
    }

    pub fn set_scale(&mut self, scale: f32) {
        self.scale = safe_mobile_scale(scale);
    }

    #[must_use]
    pub fn idle(&self) -> bool {
        self.press.is_none()
    }

    pub fn reset(&mut self) {
        self.press = None;
        self.tracker.clear();
    }

    /// Node currently shown in pressed state while the touch is still pending.
    #[must_use]
    pub fn pressed(&self) -> Option<GestureNodeId> {
        match self.press {
            Some(p) if p.mode == Mode::Pending => p.target.pressed,
            _ => None,
        }
    }

    /// Monotonic timestamp (ns) when a resting finger becomes a long press.
    #[must_use]
    pub fn deadline(&self) -> Option<u64> {
        match self.press {
            Some(p) if p.mode == Mode::Pending && p.target.long.is_some() => {
                Some(p.t0.saturating_add(LONG_PRESS_NS))
            }
            _ => None,
        }
    }

    pub fn down(&mut self, pointer: i32, x: f32, y: f32, t: u64, target: GestureTarget) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        match &mut self.press {
            None => {
                self.tracker.clear();
                self.tracker.add(t, y);
                self.press = Some(Press {
                    pointer,
                    x0: x,
                    y0: y,
                    t0: t,
                    pos: (x, y),
                    last_x: x,
                    last_y: y,
                    mode: Mode::Pending,
                    target,
                    second: None,
                    pinch_d: 0.0,
                });
            }
            Some(p) => {
                if p.pointer == pointer || p.second.is_some() {
                    return;
                }
                p.second = Some((pointer, x, y));
                p.pinch_d = dist(p.pos, (x, y));
                p.mode = if matches!(
                    p.mode,
                    Mode::Pending | Mode::Scroll(_) | Mode::ScrollX(_) | Mode::Pan2D(_)
                ) {
                    Mode::Pinch
                } else {
                    Mode::Dead
                };
            }
        }
    }

    pub fn moved(&mut self, pointer: i32, x: f32, y: f32, t: u64, out: &mut Vec<Gesture>) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let Some(p) = &mut self.press else { return };
        if p.pointer == pointer {
            p.pos = (x, y);
        } else if let Some((id, sx, sy)) = &mut p.second {
            if *id != pointer {
                return;
            }
            (*sx, *sy) = (x, y);
        } else {
            return;
        }
        if p.mode == Mode::Pinch {
            if let Some((_, sx, sy)) = p.second {
                let d = dist(p.pos, (sx, sy));
                if p.pinch_d > 0.0 && d > 0.0 && (d - p.pinch_d).abs() > f32::EPSILON {
                    let factor = d / p.pinch_d;
                    if factor.is_finite() && factor > 0.0 {
                        out.push(Gesture::Pinch {
                            factor,
                            x_px: (p.pos.0 + sx) * 0.5,
                            y_px: (p.pos.1 + sy) * 0.5,
                        });
                    }
                }
                p.pinch_d = d;
            }
            return;
        }
        if p.pointer != pointer {
            return;
        }
        self.tracker.add(t, y);
        self.drag(t, out);
    }

    fn drag(&mut self, t: u64, out: &mut Vec<Gesture>) {
        let scale = self.scale;
        let Some(p) = &mut self.press else { return };
        let (x, y) = p.pos;
        if p.mode == Mode::Pending {
            if let (Some(node), true) = (p.target.long, t >= p.t0.saturating_add(LONG_PRESS_NS)) {
                out.push(Gesture::LongPress(node));
                p.mode = Mode::Dead;
                return;
            }
            let slop = TOUCH_SLOP_LP * scale;
            let dx = x - p.x0;
            let dy = y - p.y0;
            let d = dist((p.x0, p.y0), (x, y));
            if d <= slop {
                return;
            }
            if let GestureDrag::Pan2D(node) = p.target.drag {
                let step = slop.min(d);
                p.last_x = p.x0 + dx * (step / d);
                p.last_y = p.y0 + dy * (step / d);
                p.mode = Mode::Pan2D(node);
            } else {
                let horizontal = dx.abs() >= dy.abs();
                let scroll_x = p.target.scroll_x.or(match p.target.drag {
                    GestureDrag::ScrollX(node) => Some(node),
                    GestureDrag::None
                    | GestureDrag::Scroll(_)
                    | GestureDrag::Pan2D(_)
                    | GestureDrag::Sheet(_) => None,
                });
                p.mode = match (horizontal, scroll_x) {
                    (true, Some(node)) => {
                        p.last_x = p.x0 + slop.min(dx.abs()) * dx.signum();
                        Mode::ScrollX(node)
                    }
                    _ => match p.target.drag {
                        GestureDrag::None | GestureDrag::ScrollX(_) => Mode::Dead,
                        GestureDrag::Scroll(node) => {
                            p.last_y = p.y0 + slop.min(dy.abs()) * dy.signum();
                            Mode::Scroll(node)
                        }
                        GestureDrag::Pan2D(node) => Mode::Pan2D(node),
                        GestureDrag::Sheet(layer) => Mode::Sheet(layer),
                    },
                };
            }
        }
        match p.mode {
            Mode::Scroll(node) => {
                let dy = y - p.last_y;
                p.last_y = y;
                if dy != 0.0 {
                    out.push(Gesture::Scroll { node, dy_px: dy });
                }
            }
            Mode::ScrollX(node) => {
                let dx = x - p.last_x;
                p.last_x = x;
                if dx != 0.0 {
                    out.push(Gesture::ScrollX { node, dx_px: dx });
                }
            }
            Mode::Pan2D(node) => {
                let dx = x - p.last_x;
                let dy = y - p.last_y;
                p.last_x = x;
                p.last_y = y;
                if dx != 0.0 || dy != 0.0 {
                    out.push(Gesture::Pan {
                        node,
                        dx_px: dx,
                        dy_px: dy,
                    });
                }
            }
            Mode::Sheet(layer) => out.push(Gesture::SheetDrag {
                layer,
                offset_px: (y - p.y0).max(0.0),
            }),
            Mode::Pending | Mode::Pinch | Mode::Dead => {}
        }
    }

    pub fn up(&mut self, pointer: i32, x: f32, y: f32, t: u64, out: &mut Vec<Gesture>) {
        let Some(p) = &mut self.press else { return };
        if p.pointer != pointer {
            if p.second.is_some_and(|(id, _, _)| id == pointer) {
                p.second = None;
                p.mode = Mode::Dead;
            }
            return;
        }
        let safe_x = if x.is_finite() { x } else { p.pos.0 };
        let safe_y = if y.is_finite() { y } else { p.pos.1 };
        if p.mode != Mode::Pinch && p.mode != Mode::Dead {
            p.pos = (safe_x, safe_y);
            self.tracker.add(t, safe_y);
            self.drag(t, out);
        }
        let Some(p) = self.press.take() else { return };
        let scale = self.scale;
        match p.mode {
            Mode::Pending => {
                if t.saturating_sub(p.t0) <= TAP_MAX_NS
                    && let Some(node) = p.target.tap
                {
                    out.push(Gesture::Tap(node));
                }
            }
            Mode::Scroll(node) => {
                let max = MAX_FLING_LP_S * scale;
                let v = self.tracker.velocity().clamp(-max, max);
                if v.abs() >= MIN_FLING_LP_S * scale {
                    out.push(Gesture::Fling { node, v_px_s: v });
                }
            }
            Mode::Sheet(layer) => {
                let v = self.tracker.velocity();
                let fast = v >= SHEET_CLOSE_LP_S * scale * (1.0 - 1e-4);
                let far = safe_y - p.y0 >= SHEET_CLOSE_LP * scale;
                out.push(Gesture::SheetRelease {
                    layer,
                    close: fast || far,
                });
            }
            Mode::ScrollX(node) => {
                out.push(Gesture::ScrollXEnd { node });
            }
            Mode::Pan2D(_) | Mode::Pinch | Mode::Dead => {}
        }
        self.tracker.clear();
    }

    pub fn cancel(&mut self, pointer: i32, out: &mut Vec<Gesture>) {
        let Some(p) = &mut self.press else { return };
        if p.pointer != pointer {
            if p.second.is_some_and(|(id, _, _)| id == pointer) {
                p.second = None;
                p.mode = Mode::Dead;
            }
            return;
        }
        match p.mode {
            Mode::Sheet(layer) => {
                out.push(Gesture::SheetRelease {
                    layer,
                    close: false,
                });
            }
            Mode::ScrollX(node) => {
                out.push(Gesture::ScrollXEnd { node });
            }
            _ => {}
        }
        self.reset();
    }

    /// Frame/timer tick at `t` (ns): fires `LongPress` when resting past 500 ms.
    pub fn tick(&mut self, t: u64, out: &mut Vec<Gesture>) {
        if let Some(p) = &mut self.press
            && let (Mode::Pending, Some(node)) = (p.mode, p.target.long)
            && t >= p.t0.saturating_add(LONG_PRESS_NS)
        {
            out.push(Gesture::LongPress(node));
            p.mode = Mode::Dead;
        }
    }
}

/// Clamped pinch-to-zoom and pan state for `MediaViewer` and fullscreen `LIVE`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PinchZoomState {
    pub scale: f32,
    pub pan_x_px: f32,
    pub pan_y_px: f32,
    pub min_scale: f32,
    pub max_scale: f32,
}

impl Default for PinchZoomState {
    fn default() -> Self {
        Self::new(1.0, 4.0)
    }
}

impl PinchZoomState {
    #[must_use]
    pub fn new(min_scale: f32, max_scale: f32) -> Self {
        let min_s = if min_scale.is_finite() && min_scale > 0.0 {
            min_scale
        } else {
            1.0
        };
        let max_s = if max_scale.is_finite() && max_scale >= min_s {
            max_scale
        } else {
            min_s.max(4.0)
        };
        Self {
            scale: min_s,
            pan_x_px: 0.0,
            pan_y_px: 0.0,
            min_scale: min_s,
            max_scale: max_s,
        }
    }

    pub fn reset(&mut self) {
        self.scale = self.min_scale;
        self.pan_x_px = 0.0;
        self.pan_y_px = 0.0;
    }

    /// Applies a pinch scale `factor` around `(focal_x, focal_y)` within a
    /// viewport of `(viewport_w, viewport_h)` physical pixels, clamping both
    /// scale and pan to valid bounds. Non-finite or non-positive inputs are
    /// safely ignored/clamped without panicking.
    pub fn apply_pinch(
        &mut self,
        factor: f32,
        focal_x: f32,
        focal_y: f32,
        viewport_w: f32,
        viewport_h: f32,
    ) {
        if !factor.is_finite() || factor <= 0.0 {
            self.clamp_pan(viewport_w, viewport_h);
            return;
        }
        let old_scale = self.scale;
        let new_scale = (old_scale * factor).clamp(self.min_scale, self.max_scale);
        let ratio = if old_scale > 0.0 {
            new_scale / old_scale
        } else {
            1.0
        };
        if focal_x.is_finite()
            && focal_y.is_finite()
            && viewport_w.is_finite()
            && viewport_h.is_finite()
            && viewport_w > 0.0
            && viewport_h > 0.0
        {
            let cx = focal_x - viewport_w * 0.5;
            let cy = focal_y - viewport_h * 0.5;
            self.pan_x_px = (self.pan_x_px - cx) * ratio + cx;
            self.pan_y_px = (self.pan_y_px - cy) * ratio + cy;
        }
        self.scale = new_scale;
        self.clamp_pan(viewport_w, viewport_h);
    }

    /// Pans the zoomed content by `(dx_px, dy_px)` and clamps to viewport bounds.
    pub fn apply_pan(&mut self, dx_px: f32, dy_px: f32, viewport_w: f32, viewport_h: f32) {
        if dx_px.is_finite() {
            self.pan_x_px += dx_px;
        }
        if dy_px.is_finite() {
            self.pan_y_px += dy_px;
        }
        self.clamp_pan(viewport_w, viewport_h);
    }

    pub fn clamp_pan(&mut self, viewport_w: f32, viewport_h: f32) {
        if !self.scale.is_finite() || self.scale < self.min_scale {
            self.scale = self.min_scale;
        }
        let vw = if viewport_w.is_finite() && viewport_w > 0.0 {
            viewport_w
        } else {
            0.0
        };
        let vh = if viewport_h.is_finite() && viewport_h > 0.0 {
            viewport_h
        } else {
            0.0
        };
        let max_pan_x = ((vw * (self.scale - 1.0)) * 0.5).max(0.0);
        let max_pan_y = ((vh * (self.scale - 1.0)) * 0.5).max(0.0);
        self.pan_x_px = if self.pan_x_px.is_finite() {
            self.pan_x_px.clamp(-max_pan_x, max_pan_x).round()
        } else {
            0.0
        };
        self.pan_y_px = if self.pan_y_px.is_finite() {
            self.pan_y_px.clamp(-max_pan_y, max_pan_y).round()
        } else {
            0.0
        };
    }
}

fn dist(a: (f32, f32), b: (f32, f32)) -> f32 {
    ((a.0 - b.0).powi(2) + (a.1 - b.1).powi(2)).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_velocity_tracker_zeroes_after_40ms_pause() {
        let mut tracker = VelocityTracker::default();
        tracker.add(0, 0.0);
        tracker.add(8_000_000, 24.0);
        tracker.add(16_000_000, 48.0);
        assert!(tracker.velocity() > 2_000.0);

        // Resting for >40 ms (41 ms) zeroes velocity.
        tracker.add(57_000_000, 48.0);
        assert_eq!(tracker.velocity(), 0.0);
    }

    #[test]
    fn test_overscroller_monotonic_deceleration_integer_px() {
        let mut scroller = OverScroller::new(2.0);
        scroller.fling(1_000_000, 100.0, 4_000.0, 0, 50_000);
        assert!(scroller.is_active());

        let mut prev_pos = scroller.position_px();
        let mut prev_step = i64::MAX;
        let mut t = 1_000_000_u64;
        let step_ns = 8_333_333_u64; // 120 Hz
        let mut steps = 0usize;

        loop {
            t += step_ns;
            let (pos, active) = scroller.advance(t);
            assert!(pos >= prev_pos, "fling must move monotonically forward");
            let delta = pos - prev_pos;
            // Allow +1 px rounding jitter when comparing integer pixel steps.
            assert!(
                delta <= prev_step.saturating_add(1),
                "deceleration step grew: {delta} > {prev_step}"
            );
            prev_step = delta;
            prev_pos = pos;
            steps += 1;
            if !active || steps > 600 {
                break;
            }
        }
        assert!(!scroller.is_active());
        assert!(prev_pos > 100);
    }

    #[test]
    fn test_overscroller_shift_origin_px_preserves_upward_fling() {
        let mut scroller = OverScroller::new(2.0);
        scroller.fling(1_000_000, 1_500.0, -6_000.0, 0, 2_000);
        assert!(scroller.is_active());

        let step_ns = 8_333_333_u64;
        let (p1, a1) = scroller.advance(1_000_000 + step_ns);
        assert!(a1);
        assert!(p1 < 1_500);

        // Simulate 600 px of older history prepended above the top.
        scroller.shift_origin_px(600);
        let (p2, a2) = scroller.advance(1_000_000 + 2 * step_ns);
        assert!(a2);
        // In world coordinates (`p - origin_shift`), p2 - 600 must continue decreasing smoothly.
        let world1 = p1;
        let world2 = p2 - 600;
        assert!(
            world2 < world1 && (world1 - world2) <= (1_500 - p1) + 1,
            "world scroll must continue smoothly across origin shift: world1={world1}, world2={world2}"
        );
    }

    #[test]
    fn test_pinch_zoom_clamps_scale_and_pan() {
        let mut zoom = PinchZoomState::new(1.0, 4.0);
        zoom.apply_pinch(10.0, 400.0, 800.0, 824.0, 1830.0);
        assert_eq!(zoom.scale, 4.0);
        assert!(zoom.pan_x_px.abs() <= 824.0 * 1.5);
        assert!(zoom.pan_y_px.abs() <= 1830.0 * 1.5);

        // Huge pan clamps cleanly to bounds.
        zoom.apply_pan(99_999.0, -99_999.0, 824.0, 1830.0);
        assert_eq!(zoom.pan_x_px, (824.0_f32 * 1.5).round());
        assert_eq!(zoom.pan_y_px, -(1830.0_f32 * 1.5).round());

        // Zooming back below min clamps to min_scale and resets pan to 0.
        zoom.apply_pinch(0.01, 400.0, 800.0, 824.0, 1830.0);
        assert_eq!(zoom.scale, 1.0);
        assert_eq!(zoom.pan_x_px, 0.0);
        assert_eq!(zoom.pan_y_px, 0.0);

        // Negative cases: NaN/inf/zero inputs must not panic or corrupt state.
        let mut bad_zoom = PinchZoomState::new(0.0, f32::NAN);
        assert_eq!(bad_zoom.scale, 1.0);
        bad_zoom.apply_pinch(f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 824.0, 1830.0);
        bad_zoom.apply_pinch(0.0, 100.0, 100.0, 0.0, -10.0);
        bad_zoom.apply_pan(f32::NAN, f32::INFINITY, 824.0, 1830.0);
        assert!(bad_zoom.scale.is_finite());
        assert!(bad_zoom.pan_x_px.is_finite());
        assert!(bad_zoom.pan_y_px.is_finite());

        // GestureRecognizer with zero scale and NaN coordinates does not panic.
        let mut rec = GestureRecognizer::new(0.0);
        let mut out = Vec::new();
        rec.down(0, f32::NAN, f32::INFINITY, 100, GestureTarget::default());
        rec.moved(0, 10.0, f32::NAN, 200, &mut out);
        rec.up(0, f32::INFINITY, 20.0, 300, &mut out);
        assert!(rec.idle());
    }

    #[test]
    fn test_long_press_and_sheet_drag_release() {
        let mut rec = GestureRecognizer::new(2.0);
        let mut out = Vec::new();
        let node = GestureNodeId(7);
        rec.down(
            0,
            100.0,
            200.0,
            1_000,
            GestureTarget {
                long: Some(node),
                ..GestureTarget::default()
            },
        );
        rec.tick(1_000 + LONG_PRESS_NS, &mut out);
        assert_eq!(out, vec![Gesture::LongPress(node)]);
        rec.up(0, 100.0, 200.0, 2_000 + LONG_PRESS_NS, &mut out);
        assert_eq!(out.len(), 1);

        // Sheet drag past 80 dp (160 px at scale 2.0) triggers close=true.
        out.clear();
        rec.down(
            1,
            200.0,
            400.0,
            10_000_000,
            GestureTarget {
                drag: GestureDrag::Sheet(1),
                ..GestureTarget::default()
            },
        );
        rec.moved(1, 200.0, 600.0, 30_000_000, &mut out);
        rec.up(1, 200.0, 620.0, 40_000_000, &mut out);
        assert!(matches!(
            out.last(),
            Some(Gesture::SheetRelease {
                layer: 1,
                close: true
            })
        ));
    }

    #[test]
    fn test_gesture_drag_scroll_x_emits_scroll_x_and_end() {
        let mut rec = GestureRecognizer::new(2.0);
        let mut out = Vec::new();
        let node = GestureNodeId(42);

        // Horizontal drag with GestureDrag::ScrollX(node) and scroll_x: None.
        rec.down(
            0,
            100.0,
            200.0,
            1_000,
            GestureTarget {
                drag: GestureDrag::ScrollX(node),
                ..GestureTarget::default()
            },
        );
        rec.moved(0, 140.0, 202.0, 10_000_000, &mut out);
        rec.up(0, 160.0, 202.0, 20_000_000, &mut out);
        assert_eq!(
            out,
            vec![
                Gesture::ScrollX { node, dx_px: 24.0 },
                Gesture::ScrollX { node, dx_px: 20.0 },
                Gesture::ScrollXEnd { node },
            ]
        );

        // Vertical drag on a horizontal-only GestureDrag::ScrollX target stays dead.
        out.clear();
        rec.down(
            1,
            100.0,
            200.0,
            30_000_000,
            GestureTarget {
                drag: GestureDrag::ScrollX(node),
                ..GestureTarget::default()
            },
        );
        rec.moved(1, 102.0, 250.0, 40_000_000, &mut out);
        rec.up(1, 102.0, 270.0, 50_000_000, &mut out);
        assert!(out.is_empty());
    }
}
