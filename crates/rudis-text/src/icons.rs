//! Vector icons: the `Icon` enum and its SVG paths are generated from
//! `src/icons/icons.txt` at build time, and the masks are rasterized on the
//! CPU with `zeno` on first use.
//!
//! Grid: 24x24, stroke 1.6, round caps and joins. A mask is an R8 alpha
//! bitmap of the icon at the requested pixel size; the cache key is
//! `(icon, pixel size)`, so an icon redrawn every frame rasterizes once.
//! Uploads into the shared alpha atlas happen through [`crate::TextSystem`]
//! and [`rudis_draw::DrawList`].

use std::collections::HashMap;

use rudis_draw::{Color, Rect};
use zeno::{Cap, Fill, Join, Mask, Transform};

pub mod parse;

/// Side of the icon grid, in lp (24x24 grid).
pub const GRID: f32 = 24.0;
/// Stroke width on the grid (1.6 stroke).
pub const STROKE: f32 = 1.6;

/// One SVG element of an icon, as path data on the 24x24 grid.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Prim {
    pub(crate) d: &'static str,
    pub(crate) fill: bool,
    /// 0..=255; 255 is opaque.
    pub(crate) opacity: u8,
}

include!(concat!(env!("OUT_DIR"), "/icons_gen.rs"));

/// A rasterized icon: an R8 alpha mask at the requested pixel size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raster {
    pub width: u32,
    pub height: u32,
    /// `width * height` bytes, row-major, top-left origin.
    pub mask: Vec<u8>,
}

/// An icon placed in a frame: the node index, the icon, its rect in lp, its
/// colour, and optional rotation angle in radians.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IconUse {
    pub node: usize,
    pub icon: Icon,
    pub rect: Rect,
    pub color: Color,
    /// Turn of the icon around its centre, radians; 0 for a still icon.
    pub angle: f32,
}

/// Rasterizes icon masks on first use and caches them by icon and pixel size.
#[derive(Debug)]
pub struct IconRasterizer {
    cache: HashMap<(Icon, u32), Raster>,
    rasterizations: usize,
    scale: f32,
}

impl IconRasterizer {
    /// `scale` is pixels per lp of the screen; masks are sized from it.
    pub fn new(scale: f32) -> Self {
        Self {
            cache: HashMap::new(),
            rasterizations: 0,
            scale,
        }
    }

    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Updates the screen scale used by [`Self::raster_for`].
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
    }

    /// The mask of `icon` at the pixel size that `size_lp` takes on this
    /// screen (at least one pixel). The first call rasterizes and counts;
    /// later calls with the same pair return the cached mask.
    pub fn raster_for(&mut self, icon: Icon, size_lp: f32) -> &Raster {
        let px = (size_lp.max(0.0) * self.scale).round().max(1.0) as u32;
        self.raster(icon, px)
    }

    /// The mask of `icon` at exactly `px` pixels; first use rasterizes.
    pub fn raster(&mut self, icon: Icon, px: u32) -> &Raster {
        let px = px.max(1);
        let rasterizations = &mut self.rasterizations;
        self.cache.entry((icon, px)).or_insert_with(|| {
            *rasterizations += 1;
            rasterize(icon, px)
        })
    }

    /// How many masks were rasterized so far (cache misses).
    pub fn rasterizations(&self) -> usize {
        self.rasterizations
    }

    /// Number of cached masks.
    pub fn len(&self) -> usize {
        self.cache.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cache.is_empty()
    }

    /// Drops every mask, so the next use rasterizes again. A lost GL context
    /// does not need to call this: masks stay cached and only their uploads
    /// into the fresh atlas are redone.
    pub fn reset(&mut self) {
        self.cache.clear();
    }
}

/// Rasterizes one icon at `px` pixels: strokes are 1.6/24 of the grid with
/// round caps and joins, filled elements go through the non-zero fill rule.
pub fn rasterize(icon: Icon, px: u32) -> Raster {
    let px = px.max(1);
    let mut mask = vec![0u8; (px as usize) * (px as usize)];
    let k = px as f32 / GRID;
    let mut scratch = Vec::new();
    for prim in icon.primitives() {
        scratch.clear();
        scratch.resize(mask.len(), 0);
        let mut m = Mask::new(prim.d);
        m.transform(Some(Transform::new(k, 0.0, 0.0, k, 0.0, 0.0)));
        m.size(px, px);
        if prim.fill {
            m.style(Fill::NonZero);
        } else {
            // The stroke width is in grid units: `transform` already scales
            // the stroked geometry, so scaling the width here would apply
            // the screen scale twice.
            let mut stroke = zeno::Stroke::new(STROKE);
            stroke.join(Join::Round).cap(Cap::Round);
            m.style(stroke);
        }
        m.render_into(&mut scratch, None);
        if prim.opacity == 255 {
            for (dst, src) in mask.iter_mut().zip(&scratch) {
                let a = *src as u32;
                let d = *dst as u32;
                *dst = (a + d * (255 - a) / 255) as u8;
            }
        } else {
            for (dst, src) in mask.iter_mut().zip(&scratch) {
                let a = *src as u32 * prim.opacity as u32 / 255;
                let d = *dst as u32;
                *dst = (a + d * (255 - a) / 255) as u8;
            }
        }
    }
    Raster {
        width: px,
        height: px,
        mask,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_rasterizes_to_something() {
        for icon in Icon::ALL {
            let r = rasterize(icon, 48);
            assert_eq!(r.mask.len(), 48 * 48, "{}", icon.key());
            assert!(r.mask.iter().any(|&a| a > 0), "{}", icon.key());
        }
    }

    #[test]
    fn plus_stroke_is_one_grid_stroke_wide() {
        // `plus` is `M12 5v14M5 12h14` on the 24 grid, so a 1.6 grid stroke
        // at 65 px is 1.6 * 65 / 24 = 4.33 px wide.
        let r = rasterize(Icon::Plus, 65);
        let k = 65.0 / GRID;
        // A column of the horizontal bar away from the vertical one (grid
        // x=8); the ink around grid y=12 is that bar only.
        let col = (8.0 * k) as usize;
        let rows = (10.0 * k) as usize..(14.0 * k) as usize;
        let coverage: f32 = rows
            .map(|row| f32::from(r.mask[row * 65 + col]) / 255.0)
            .sum();
        assert!(
            (coverage - 4.33).abs() <= 0.3,
            "plus stroke at px=65 is {coverage} px wide, expected 4.33 +- 0.3"
        );
    }

    #[test]
    fn plus_round_cap_keeps_the_corner_empty() {
        // The round cap of the top end of plus's vertical bar (grid 12,5)
        // reaches 0.8 grid out, so the top-left corner of its bounding
        // square (grid 11.2, 4.2) stays empty.
        let r = rasterize(Icon::Plus, 65);
        let k = 65.0 / GRID;
        let x = ((12.0 - STROKE / 2.0) * k) as usize;
        let y = ((5.0 - STROKE / 2.0) * k) as usize;
        let alpha = r.mask[y * 65 + x];
        assert!(
            alpha <= 16,
            "round cap corner at ({x},{y}) has alpha {alpha}, expected ~0"
        );
    }

    #[test]
    fn cache_rasterizes_each_pair_once() {
        let mut r = IconRasterizer::new(3.25);
        r.raster(Icon::Back, 65);
        r.raster(Icon::Back, 65);
        assert_eq!(r.rasterizations(), 1);
        assert_eq!(r.len(), 1);
        r.raster(Icon::Back, 52);
        assert_eq!(r.rasterizations(), 2);
        r.reset();
        assert!(r.is_empty());
    }

    #[test]
    fn icon_monitor_exists_and_parses() {
        assert_eq!(Icon::Monitor.key(), "monitor");
        assert!(!Icon::Monitor.primitives().is_empty());
        let r = rasterize(Icon::Monitor, 48);
        assert_eq!(r.mask.len(), 48 * 48);
        assert!(r.mask.iter().any(|&a| a > 0));
    }
}
