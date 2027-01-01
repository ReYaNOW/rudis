//! Basic geometry and colour types shared by the UI side and the executors.

/// Axis-aligned rectangle. Units depend on the API that takes it: `DrawList`
/// methods take dp, the recorded `Quad`s are in physical pixels.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(&self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }

    /// Multiplies every component by `s` (dp -> px).
    pub fn scaled(&self, s: f32) -> Self {
        Self::new(self.x * s, self.y * s, self.w * s, self.h * s)
    }

    /// Snaps the edges to whole pixels (pixel-stable fills and clips).
    pub fn snapped(&self) -> Self {
        let x1 = self.x.round();
        let y1 = self.y.round();
        Self::new(
            x1,
            y1,
            (self.right().round() - x1).max(0.0),
            (self.bottom().round() - y1).max(0.0),
        )
    }

    /// Intersection; empty rectangles get zero size.
    pub fn intersect(&self, other: &Rect) -> Rect {
        let x1 = self.x.max(other.x);
        let y1 = self.y.max(other.y);
        let x2 = self.right().min(other.right());
        let y2 = self.bottom().min(other.bottom());
        Rect::new(x1, y1, (x2 - x1).max(0.0), (y2 - y1).max(0.0))
    }
}

/// Integer pixel rectangle (top-left origin), used for clips and atlas regions.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct IRect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl IRect {
    pub fn from_rect(r: &Rect) -> Self {
        let s = r.snapped();
        IRect {
            x: s.x as i32,
            y: s.y as i32,
            w: s.w as i32,
            h: s.h as i32,
        }
    }

    pub fn intersect(&self, o: &IRect) -> IRect {
        let x1 = self.x.max(o.x);
        let y1 = self.y.max(o.y);
        let x2 = (self.x + self.w).min(o.x + o.w);
        let y2 = (self.y + self.h).min(o.y + o.h);
        IRect {
            x: x1,
            y: y1,
            w: (x2 - x1).max(0),
            h: (y2 - y1).max(0),
        }
    }
}

/// Straight (non-premultiplied) sRGB colour, components 0..=1.
#[derive(Copy, Clone, Debug, Default, PartialEq)]
#[repr(C)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const TRANSPARENT: Color = Color {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };

    /// `0xRRGGBB`, opaque.
    pub const fn hex(rgb: u32) -> Self {
        Self {
            r: ((rgb >> 16) & 0xff) as f32 / 255.0,
            g: ((rgb >> 8) & 0xff) as f32 / 255.0,
            b: (rgb & 0xff) as f32 / 255.0,
            a: 1.0,
        }
    }

    pub const fn with_alpha(self, a: f32) -> Self {
        Self { a, ..self }
    }

    /// 8-bit RGBA, rounded.
    pub fn to_rgba8(&self) -> [u8; 4] {
        let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
        [c(self.r), c(self.g), c(self.b), c(self.a)]
    }
}

/// Default dark theme palette.
pub mod palette {
    use super::Color;
    pub const BG: Color = Color::hex(0x282A36);
    pub const SURFACE: Color = Color::hex(0x31333F);
    pub const CODE_BG: Color = Color::hex(0x1F2129);
    pub const BG_PANEL: Color = Color::hex(0x262933);
    pub const BTN_NEUTRAL: Color = Color::hex(0x383A47);
    pub const BORDER: Color = Color::hex(0x393B40);
    pub const TEXT: Color = Color::hex(0xF8F8F2);
    pub const TEXT_SECONDARY: Color = Color::hex(0xADB2C7);
    pub const TEXT_MUTED: Color = Color::hex(0x8C91A3);
    pub const ACCENT: Color = Color::hex(0x7259AF);
    pub const ACCENT_FOCUS: Color = Color::hex(0x9959D9);
    pub const ERROR: Color = Color::hex(0xF2616B);
    pub const WARNING: Color = Color::hex(0xFFAB29);
    pub const SUCCESS: Color = Color::hex(0x75D194);
    pub const SYN_COMMENT: Color = Color::hex(0x6272A4);
    pub const SYN_KEYWORD: Color = Color::hex(0x8BE9FD);
    pub const SYN_CONTROL: Color = Color::hex(0xFF79C6);
    pub const SYN_FUNCTION: Color = Color::hex(0x50FA7B);
    pub const SYN_STRING: Color = Color::hex(0xF1FA8C);
    pub const SYN_CONSTANT: Color = Color::hex(0xBD93F9);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_scales_and_snaps() {
        let r = Rect::new(1.2, 2.6, 10.1, 4.3);
        assert_eq!(r.scaled(2.0), Rect::new(2.4, 5.2, 20.2, 8.6));
        // Edges snap independently: 1.2 -> 1, right 11.3 -> 11.
        assert_eq!(r.snapped(), Rect::new(1.0, 3.0, 10.0, 4.0));
        let empty = Rect::new(0.0, 0.0, 0.0, 0.0).snapped();
        assert_eq!(empty, Rect::new(0.0, 0.0, 0.0, 0.0));
    }

    #[test]
    fn rect_intersection_clamps_to_zero() {
        let a = Rect::new(0.0, 0.0, 10.0, 10.0);
        let b = Rect::new(5.0, 5.0, 10.0, 10.0);
        assert_eq!(a.intersect(&b), Rect::new(5.0, 5.0, 5.0, 5.0));
        let far = Rect::new(20.0, 20.0, 1.0, 1.0);
        assert_eq!(a.intersect(&far), Rect::new(20.0, 20.0, 0.0, 0.0));
    }

    #[test]
    fn irect_intersection_and_conversion() {
        let r = IRect {
            x: 0,
            y: 0,
            w: 10,
            h: 10,
        };
        let s = IRect {
            x: -5,
            y: 4,
            w: 10,
            h: 10,
        };
        assert_eq!(
            r.intersect(&s),
            IRect {
                x: 0,
                y: 4,
                w: 5,
                h: 6
            }
        );
        assert_eq!(
            IRect::from_rect(&Rect::new(1.4, 2.5, 3.3, 4.6)),
            IRect {
                x: 1,
                y: 3,
                w: 4,
                h: 4
            }
        );
    }

    #[test]
    fn colour_hex_alpha_and_bytes() {
        assert_eq!(
            Color::hex(0x336699),
            Color {
                r: 0.2,
                g: 0.4,
                b: 0.6,
                a: 1.0
            }
        );
        assert_eq!(
            Color::hex(0xFF0000).with_alpha(0.5).to_rgba8(),
            [255, 0, 0, 128]
        );
        assert_eq!(Color::TRANSPARENT.to_rgba8(), [0, 0, 0, 0]);
        assert_eq!(palette::BG, Color::hex(0x282A36));
    }

    #[test]
    fn test_palette_android_colors() {
        assert_eq!(palette::BG_PANEL, Color::hex(0x262933));
        assert_eq!(palette::BTN_NEUTRAL, Color::hex(0x383A47));
    }
}
