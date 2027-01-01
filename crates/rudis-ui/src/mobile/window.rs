//! Virtualized layout window for mobile feeds (`Window<I>`).
//!
//! Ported from `rlaude/crates/app-ui/src/window.rs`:
//! - Keeps laid-out items in a contiguous range `[lo, hi)` with world tops.
//! - Retains paragraph layouts only within `[y0 - 2*vh, y1 + 2*vh]` plus
//!   `pin = vh` at the range edges, releasing offscreen layouts via
//!   [`WindowItem::release_layout`] while preserving exact `height_px: u32`.
//! - Enforces `WORK_BUDGET_NS = 2_000_000` (2 ms) for incremental layout work.

use rudis_draw::DrawList;
use rudis_text::TextSystem;

/// Per-frame time budget (2 ms) for incremental feed layout/prefetch work.
pub const WORK_BUDGET_NS: u64 = 2_000_000;

/// Capacity of `resident` reserved up front to avoid steady-frame allocations.
const RESIDENT_RESERVE: usize = 1024;

/// One virtualized element inside a [`Window`]: a message row or list item.
pub trait WindowItem {
    /// Shapes up to `budget` more layout steps (at least one) and reports
    /// `(done, spent)`. With `usize::MAX`, layout finishes in one call.
    fn layout_step(&mut self, ts: &mut TextSystem, width: i64, budget: usize) -> (bool, usize);

    /// Exact slot height in physical pixels at the width of the last layout.
    /// Must remain unchanged across [`WindowItem::release_layout`].
    fn height_px(&self) -> u32;

    /// Draws the item whose slot top is at screen `y` physical pixels.
    fn draw(&self, ts: &mut TextSystem, list: &mut DrawList, width: i64, y: i64);

    /// Drops heavy paragraph/glyph layout while preserving `height_px()`.
    fn release_layout(&mut self);
}

#[derive(Clone, Copy)]
enum Side {
    Down,
    Up,
}

/// Contiguous laid-out range plus memory-bounded layout window in world px.
pub struct Window<I: WindowItem> {
    items: Vec<I>,
    tops: Vec<i64>,
    lo: usize,
    hi: usize,
    range_top: i64,
    range_bottom: i64,
    width: i64,
    laid: Vec<i64>,
    height_width: Vec<i64>,
    pub layouts: u64,
    pub sync_layouts: u64,
    resident: Vec<usize>,
    want: (i64, i64),
    keep: (i64, i64),
    pin: i64,
    keep_all: bool,
    prefetch_pending: bool,
    pending: Option<(usize, Side)>,
}

impl<I: WindowItem> Window<I> {
    #[must_use]
    pub fn new(items: Vec<I>) -> Self {
        let n = items.len();
        Self {
            items,
            tops: vec![0; n],
            lo: n,
            hi: n,
            range_top: 0,
            range_bottom: 0,
            width: 0,
            laid: vec![0; n],
            height_width: vec![0; n],
            layouts: 0,
            sync_layouts: 0,
            resident: Vec::with_capacity(RESIDENT_RESERVE),
            want: (i64::MIN / 4, i64::MAX / 4),
            keep: (i64::MIN / 4, i64::MAX / 4),
            pin: 0,
            keep_all: false,
            prefetch_pending: false,
            pending: None,
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    #[must_use]
    pub fn width(&self) -> i64 {
        self.width
    }

    #[must_use]
    pub fn range(&self) -> (usize, usize) {
        (self.lo, self.hi)
    }

    #[must_use]
    pub fn item(&self, i: usize) -> &I {
        &self.items[i]
    }

    #[must_use]
    pub fn items(&self) -> &[I] {
        &self.items
    }

    pub fn items_mut(&mut self) -> &mut [I] {
        &mut self.items
    }

    #[must_use]
    pub fn complete(&self) -> bool {
        self.width > 0 && self.lo == 0 && self.hi == self.items.len()
    }

    #[must_use]
    pub fn at_start(&self) -> bool {
        self.lo == 0
    }

    #[must_use]
    pub fn at_end(&self) -> bool {
        self.hi == self.items.len()
    }

    #[must_use]
    pub fn content_top(&self) -> i64 {
        self.range_top
    }

    #[must_use]
    pub fn content_bottom(&self) -> i64 {
        self.range_bottom
    }

    #[must_use]
    pub fn height(&self, i: usize) -> u32 {
        self.items[i].height_px()
    }

    #[must_use]
    pub fn top(&self, i: usize) -> i64 {
        debug_assert!(i >= self.lo && i < self.hi);
        self.tops[i]
    }

    fn layout_block(&mut self, ts: &mut TextSystem, i: usize) -> i64 {
        self.layouts += 1;
        self.mark_resident(i);
        let w = self.width;
        let (done, _) = self.items[i].layout_step(ts, w, usize::MAX);
        debug_assert!(done, "item {i} did not finish its layout in one call");
        self.laid[i] = w;
        self.height_width[i] = w;
        i64::from(self.items[i].height_px())
    }

    fn mark_resident(&mut self, i: usize) {
        if !self.resident.contains(&i) {
            self.resident.push(i);
        }
    }

    fn wanted_in(&self, i: usize, zone: (i64, i64)) -> bool {
        if self.keep_all {
            return true;
        }
        if i < self.lo || i >= self.hi {
            return false;
        }
        let top = self.tops[i];
        let bottom = top + i64::from(self.items[i].height_px());
        (top < zone.1 && bottom > zone.0)
            || (self.lo == 0 && top < self.range_top + self.pin)
            || (self.hi == self.items.len() && bottom > self.range_bottom - self.pin)
    }

    fn release(&mut self, i: usize) {
        self.items[i].release_layout();
        self.laid[i] = 0;
        if let Some(k) = self.resident.iter().rposition(|&r| r == i) {
            self.resident.swap_remove(k);
        }
    }

    fn release_unwanted(&mut self, i: usize) {
        if !self.wanted_in(i, self.keep) {
            self.release(i);
        }
    }

    fn extend_down(&mut self, ts: &mut TextSystem) {
        let i = self.hi;
        let h = self.layout_block(ts, i);
        self.tops[i] = self.range_bottom;
        self.range_bottom += h;
        self.hi += 1;
        self.release_unwanted(i);
    }

    fn extend_up(&mut self, ts: &mut TextSystem) {
        let i = self.lo - 1;
        let h = self.layout_block(ts, i);
        self.range_top -= h;
        self.tops[i] = self.range_top;
        self.lo = i;
        self.release_unwanted(i);
    }

    fn extend_down_held(&mut self, ts: &mut TextSystem) {
        let i = self.hi;
        let h = self.layout_block(ts, i);
        self.tops[i] = self.range_bottom;
        self.range_bottom += h;
        self.hi += 1;
    }

    fn extend_up_held(&mut self, ts: &mut TextSystem) {
        let i = self.lo - 1;
        let h = self.layout_block(ts, i);
        self.range_top -= h;
        self.tops[i] = self.range_top;
        self.lo = i;
    }

    /// Configures the mobile layout window for viewport `[y0, y1)`:
    /// `want = [y0 - vh, y1 + vh]`, `keep = [y0 - 2*vh, y1 + 2*vh]`, `pin = vh`.
    pub fn set_viewport_window(&mut self, y0: i64, y1: i64) {
        let vh = (y1 - y0).max(0);
        let want = (y0.saturating_sub(vh), y1.saturating_add(vh));
        let keep = (
            y0.saturating_sub(vh.saturating_mul(2)),
            y1.saturating_add(vh.saturating_mul(2)),
        );
        self.set_window(want, keep, vh);
    }

    pub fn set_window(&mut self, want: (i64, i64), keep: (i64, i64), pin: i64) {
        self.want = want;
        self.keep = keep;
        self.pin = pin.max(0);
    }

    pub fn set_keep_all(&mut self, on: bool) {
        self.keep_all = on;
    }

    #[must_use]
    pub fn resident_count(&self) -> usize {
        self.resident.len()
    }

    #[must_use]
    pub fn prefetch_pending(&self) -> bool {
        self.prefetch_pending
    }

    /// Releases layouts of items outside `keep` and the pinned edge zones.
    pub fn trim(&mut self) {
        let pending = match self.pending {
            Some((i, side)) if self.pending_valid(i, side) => Some(i),
            _ => None,
        };
        let mut k = 0;
        while k < self.resident.len() {
            let i = self.resident[k];
            if Some(i) == pending || self.wanted_in(i, self.keep) {
                k += 1;
            } else {
                self.items[i].release_layout();
                self.laid[i] = 0;
                self.resident.swap_remove(k);
            }
        }
    }

    fn restore(&mut self, ts: &mut TextSystem, i: usize) -> bool {
        if self.laid[i] == self.width {
            return false;
        }
        let old = self.items[i].height_px();
        let same_width = self.height_width[i] == self.width;
        let h = self.layout_block(ts, i);
        debug_assert!(
            !same_width || h == i64::from(old),
            "re-layout changed the height of item {i}"
        );
        true
    }

    /// Synchronously materializes layouts for `[a, b)` about to be drawn.
    pub fn materialize(&mut self, ts: &mut TextSystem, a: usize, b: usize) {
        if self.width <= 0 {
            return;
        }
        for i in a.max(self.lo)..b.min(self.hi) {
            if self.restore(ts, i) {
                self.sync_layouts += 1;
            }
        }
    }

    /// Shapes up to `budget` layout steps of wanted items without a layout.
    pub fn prefetch(&mut self, ts: &mut TextSystem, budget: usize) -> bool {
        self.prefetch_pending = false;
        if self.keep_all || self.width <= 0 || self.lo >= self.hi {
            return false;
        }
        let mut spent = 0;
        let (a, b) = self.visible(self.want.0, self.want.1);
        let mid = self
            .first_visible(self.want.0 / 2 + self.want.1 / 2)
            .clamp(a, b);
        let mut done = true;
        for i in (mid..b).chain((a..mid).rev()) {
            if !self.fetch(ts, i, &mut spent, budget) {
                done = false;
                break;
            }
        }
        if done && self.lo == 0 {
            let mut i = 0;
            while i < self.hi && self.tops[i] < self.range_top + self.pin {
                if !self.fetch(ts, i, &mut spent, budget) {
                    done = false;
                    break;
                }
                i += 1;
            }
        }
        if done && self.hi == self.items.len() {
            let mut i = self.hi;
            while i > self.lo
                && self.tops[i - 1] + i64::from(self.items[i - 1].height_px())
                    > self.range_bottom - self.pin
            {
                if !self.fetch(ts, i - 1, &mut spent, budget) {
                    done = false;
                    break;
                }
                i -= 1;
            }
        }
        self.prefetch_pending = !done;
        !done
    }

    fn fetch(&mut self, ts: &mut TextSystem, i: usize, spent: &mut usize, budget: usize) -> bool {
        if self.laid[i] == self.width {
            return true;
        }
        if *spent >= budget {
            return false;
        }
        self.mark_resident(i);
        let old = self.items[i].height_px();
        let w = self.width;
        let same_width = self.height_width[i] == w;
        let (done, n) = self.items[i].layout_step(ts, w, budget - *spent);
        *spent += n.max(1);
        if done {
            self.laid[i] = w;
            self.height_width[i] = w;
            self.layouts += 1;
            debug_assert!(
                !same_width || self.items[i].height_px() == old,
                "re-layout changed the height of item {i}"
            );
        }
        done
    }

    pub fn set_width(&mut self, ts: &mut TextSystem, width: i64, anchor: usize) -> bool {
        if width == self.width || width <= 0 {
            return false;
        }
        let n = self.items.len();
        let anchor = anchor.min(n.saturating_sub(1));
        let top = if self.width > 0 && anchor >= self.lo && anchor < self.hi {
            self.tops[anchor]
        } else {
            0
        };
        self.width = width;
        for w in &mut self.laid {
            *w = 0;
        }
        for i in self.resident.drain(..) {
            if let Some(item) = self.items.get_mut(i) {
                item.release_layout();
            }
        }
        self.pending = None;
        self.lo = anchor;
        self.hi = anchor;
        self.range_top = top;
        self.range_bottom = top;
        if n > 0 {
            self.extend_down(ts);
        }
        true
    }

    #[must_use]
    pub fn anchor(&self, y: i64) -> (usize, f32) {
        let n = self.items.len();
        if n == 0 || self.lo >= self.hi {
            return (n.saturating_sub(1), 0.0);
        }
        let (a, _) = self.visible(y, y + 1);
        if a < self.hi {
            let h = self.items[a].height_px().max(1) as f32;
            (a, ((y - self.tops[a]) as f32 / h).clamp(0.0, 1.0))
        } else {
            (n - 1, 0.0)
        }
    }

    #[must_use]
    pub fn scroll_for(&self, anchor: usize, frac: f32) -> f64 {
        let (Some(&top), Some(item)) = (self.tops.get(anchor), self.items.get(anchor)) else {
            return self.range_top as f64;
        };
        top as f64 + f64::from(frac.clamp(0.0, 1.0)) * f64::from(item.height_px())
    }

    pub fn apply_width(&mut self, ts: &mut TextSystem, width: i64, scroll: f64) -> f64 {
        if width == self.width || width <= 0 || self.items.is_empty() {
            return scroll;
        }
        let (anchor, frac) = if self.width <= 0 {
            (self.items.len() - 1, 0.0)
        } else {
            self.anchor(scroll.floor() as i64)
        };
        self.set_width(ts, width, anchor);
        if self.lo <= anchor && anchor < self.hi {
            self.scroll_for(anchor, frac)
        } else {
            self.range_top as f64
        }
    }

    pub fn ensure_cover(&mut self, ts: &mut TextSystem, y0: i64, y1: i64) {
        if self.width <= 0 {
            return;
        }
        while self.lo > 0 && self.range_top > y0 {
            self.extend_up(ts);
        }
        while self.hi < self.items.len() && self.range_bottom < y1 {
            self.extend_down(ts);
        }
    }

    pub fn ensure_start(&mut self, ts: &mut TextSystem) {
        if self.width <= 0 {
            return;
        }
        let mut held = self.lo;
        while self.lo > 0 {
            self.extend_up_held(ts);
            while held > self.lo && self.tops[held - 1] >= self.range_top + self.pin {
                held -= 1;
                self.release_unwanted(held);
            }
        }
        for i in self.lo..held {
            self.release_unwanted(i);
        }
    }

    pub fn ensure_end(&mut self, ts: &mut TextSystem) {
        if self.width <= 0 {
            return;
        }
        let mut held = self.hi;
        while self.hi < self.items.len() {
            self.extend_down_held(ts);
            while held < self.hi
                && self.tops[held] + i64::from(self.items[held].height_px())
                    <= self.range_bottom - self.pin
            {
                self.release_unwanted(held);
                held += 1;
            }
        }
        for i in held..self.hi {
            self.release_unwanted(i);
        }
    }

    pub fn background_step(&mut self, ts: &mut TextSystem, budget: usize) -> bool {
        if self.width <= 0 {
            return false;
        }
        let mut spent = 0;
        while spent < budget {
            let (i, side) = match self.pending.take() {
                Some((i, side)) if self.pending_valid(i, side) => (i, side),
                _ => {
                    if self.hi < self.items.len() {
                        (self.hi, Side::Down)
                    } else if self.lo > 0 {
                        (self.lo - 1, Side::Up)
                    } else {
                        break;
                    }
                }
            };
            self.step_into(ts, i, side, &mut spent, budget);
        }
        !self.complete()
    }

    fn pending_valid(&self, i: usize, side: Side) -> bool {
        match side {
            Side::Down => i == self.hi && i < self.items.len(),
            Side::Up => self.lo > 0 && i + 1 == self.lo,
        }
    }

    fn step_into(
        &mut self,
        ts: &mut TextSystem,
        i: usize,
        side: Side,
        spent: &mut usize,
        budget: usize,
    ) {
        self.mark_resident(i);
        let old = self.items[i].height_px();
        let w = self.width;
        let same_width = self.height_width[i] == w;
        let (done, n) = self.items[i].layout_step(ts, w, budget - *spent);
        *spent += n.max(1);
        if !done {
            self.pending = Some((i, side));
            return;
        }
        self.layouts += 1;
        let h = i64::from(self.items[i].height_px());
        self.height_width[i] = w;
        debug_assert!(
            !same_width || h == i64::from(old),
            "re-layout changed the height of item {i}"
        );
        self.laid[i] = self.width;
        match side {
            Side::Down => {
                self.tops[i] = self.range_bottom;
                self.range_bottom += h;
                self.hi += 1;
            }
            Side::Up => {
                self.range_top -= h;
                self.tops[i] = self.range_top;
                self.lo = i;
            }
        }
        self.release_unwanted(i);
    }

    pub fn push(&mut self, ts: &mut TextSystem, item: I) {
        let was_end = self.at_end();
        self.items.push(item);
        self.tops.push(0);
        self.laid.push(0);
        self.height_width.push(0);
        if self.width > 0 && was_end {
            if self.lo == self.hi {
                self.lo = self.items.len() - 1;
                self.hi = self.lo;
            }
            self.extend_down(ts);
        } else if self.width == 0 {
            self.lo = self.items.len();
            self.hi = self.lo;
        }
    }

    pub fn insert_front(&mut self, items: Vec<I>) {
        let n = items.len();
        if n == 0 {
            return;
        }
        self.tops.splice(0..0, std::iter::repeat_n(0, n));
        self.laid.splice(0..0, std::iter::repeat_n(0, n));
        self.height_width.splice(0..0, std::iter::repeat_n(0, n));
        self.items.splice(0..0, items);
        self.lo += n;
        self.hi += n;
        for i in &mut self.resident {
            *i += n;
        }
        if let Some((i, _)) = &mut self.pending {
            *i += n;
        }
    }

    pub fn replace_tail(&mut self, ts: &mut TextSystem, at: usize, items: Vec<I>) {
        let at = at.min(self.items.len());
        let was_end = self.at_end();
        let top_at = (at >= self.lo && at < self.hi).then(|| self.tops[at]);
        self.items.truncate(at);
        self.tops.truncate(at);
        self.laid.truncate(at);
        self.height_width.truncate(at);
        self.resident.retain(|&i| i < at);
        self.pending = None;
        if self.lo >= at {
            if self.lo > at || self.hi > at {
                self.lo = at;
                self.hi = at;
                self.range_top = top_at.unwrap_or(self.range_top);
                self.range_bottom = self.range_top;
            }
        } else if self.hi > at {
            self.hi = at;
            self.range_bottom = top_at.unwrap_or(self.range_top);
        }
        let n = items.len();
        self.items.extend(items);
        self.tops.extend(std::iter::repeat_n(0, n));
        self.laid.extend(std::iter::repeat_n(0, n));
        self.height_width.extend(std::iter::repeat_n(0, n));
        if self.width > 0 && was_end {
            while self.hi < self.items.len() {
                self.extend_down(ts);
            }
        }
    }

    pub fn relayout(&mut self, ts: &mut TextSystem, i: usize) {
        if self.width <= 0 || i < self.lo || i >= self.hi {
            return;
        }
        let old = i64::from(self.items[i].height_px());
        let new = self.layout_block(ts, i);
        let delta = new - old;
        for top in &mut self.tops[i + 1..self.hi] {
            *top += delta;
        }
        self.range_bottom += delta;
    }

    pub fn replace_item(&mut self, ts: &mut TextSystem, i: usize, item: I) {
        if i >= self.items.len() {
            return;
        }
        let old = i64::from(self.items[i].height_px());
        self.items[i] = item;
        self.laid[i] = 0;
        self.height_width[i] = 0;
        if self.width <= 0 || i < self.lo || i >= self.hi {
            return;
        }
        let new = self.layout_block(ts, i);
        let delta = new - old;
        for top in &mut self.tops[i + 1..self.hi] {
            *top += delta;
        }
        self.range_bottom += delta;
    }

    pub fn relayout_last(&mut self, ts: &mut TextSystem) {
        let n = self.items.len();
        if n == 0 {
            return;
        }
        self.relayout(ts, n - 1);
    }

    #[must_use]
    pub fn first_visible(&self, y: i64) -> usize {
        let (lo, hi) = (self.lo, self.hi);
        lo + self.tops[lo..hi]
            .partition_point(|&t| t <= y)
            .saturating_sub(1)
            .min(hi.saturating_sub(lo + 1))
    }

    #[must_use]
    pub fn visible(&self, y0: i64, y1: i64) -> (usize, usize) {
        if self.lo >= self.hi {
            return (self.lo, self.lo);
        }
        let mut a = self.first_visible(y0);
        while a < self.hi && self.tops[a] + i64::from(self.items[a].height_px()) <= y0 {
            a += 1;
        }
        let mut b = a;
        while b < self.hi && self.tops[b] < y1 {
            b += 1;
        }
        (a, b)
    }

    pub fn draw(&mut self, ts: &mut TextSystem, list: &mut DrawList, a: usize, b: usize, y0: i64) {
        for i in a.max(self.lo)..b.min(self.hi) {
            let y = y0 + self.tops[i];
            let width = self.width;
            let item = &self.items[i];
            item.draw(ts, list, width, y);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestItem {
        fixed_h: u32,
        cached_h: u32,
        has_layout: bool,
        releases: u32,
    }

    impl TestItem {
        fn new(h: u32) -> Self {
            Self {
                fixed_h: h,
                cached_h: 0,
                has_layout: false,
                releases: 0,
            }
        }
    }

    impl WindowItem for TestItem {
        fn layout_step(
            &mut self,
            _ts: &mut TextSystem,
            _width: i64,
            _budget: usize,
        ) -> (bool, usize) {
            self.cached_h = self.fixed_h;
            self.has_layout = true;
            (true, 1)
        }

        fn height_px(&self) -> u32 {
            self.cached_h
        }

        fn draw(&self, _ts: &mut TextSystem, _list: &mut DrawList, _width: i64, _y: i64) {}

        fn release_layout(&mut self) {
            self.has_layout = false;
            self.releases += 1;
        }
    }

    #[test]
    fn test_window_evicts_outside_2vh_and_preserves_heights() {
        let mut ts = TextSystem::without_fallback();
        // 100 items, each 100 px tall => total 10_000 px.
        let items: Vec<TestItem> = (0..100).map(|i| TestItem::new(80 + (i % 5) * 10)).collect();
        let mut win = Window::new(items);
        win.set_width(&mut ts, 824, 0);
        win.ensure_end(&mut ts);
        assert!(win.complete());

        // Viewport [4000, 4500), vh = 500 => keep = [3000, 5500), pin = 500 at edges.
        win.set_viewport_window(4_000, 4_500);
        win.trim();

        let middle_idx = 42;
        assert!(win.item(middle_idx).has_layout);

        // Item around y = 1500..1600 is outside [0..500] pin and outside [3000..5500] keep.
        let evicted_idx = 16;
        assert!(
            !win.item(evicted_idx).has_layout,
            "item outside 2*vh and pin must be evicted"
        );
        assert!(win.item(evicted_idx).releases > 0);
        assert_eq!(
            win.height(evicted_idx),
            80 + (evicted_idx as u32 % 5) * 10,
            "exact height_px must survive release_layout"
        );

        // Edge items within pin = 500 stay resident.
        assert!(win.item(0).has_layout);
        assert!(win.item(99).has_layout);

        // Scrolling back to evicted_idx materializes it with identical top/height.
        let old_top = win.top(evicted_idx);
        let old_h = win.height(evicted_idx);
        win.materialize(&mut ts, evicted_idx, evicted_idx + 1);
        assert!(win.item(evicted_idx).has_layout);
        assert_eq!(win.top(evicted_idx), old_top);
        assert_eq!(win.height(evicted_idx), old_h);
    }

    #[test]
    fn test_set_width_releases_previously_resident_layouts() {
        let mut ts = TextSystem::without_fallback();
        let items: Vec<TestItem> = (0..20).map(|_| TestItem::new(100)).collect();
        let mut win = Window::new(items);
        win.set_width(&mut ts, 800, 0);
        win.ensure_end(&mut ts);
        assert_eq!(win.resident_count(), 20);
        for i in 0..20 {
            assert!(win.item(i).has_layout);
            assert_eq!(win.item(i).releases, 0);
        }

        // Rotating Portrait -> Landscape changes width; previously resident
        // layouts must be released instead of leaked in RAM.
        assert!(win.set_width(&mut ts, 1200, 5));
        assert_eq!(win.resident_count(), 1);
        for i in 0..20 {
            assert_eq!(
                win.item(i).releases,
                1,
                "item {i} must have release_layout called on width change"
            );
            if i == 5 {
                assert!(win.item(i).has_layout);
            } else {
                assert!(!win.item(i).has_layout);
            }
        }
    }
}
