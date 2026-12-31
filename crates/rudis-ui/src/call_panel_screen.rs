//! Draggable 6dp horizontal call-panel splitter and active screen-share HUD helpers.

use std::time::{Duration, Instant};

use rudis_core::ui_contract::{ClientSettingsView, ConnectionQuality, CoreCommand};
use rudis_draw::{DrawList, Rect, palette};

use crate::widgets::{rect_contains, safe_scale, snap_rect};
use crate::{ElementState, MouseButtonKind, UiAction, UiInputEvent};

/// Height of the draggable horizontal splitter bar between the expanded call panel and chat feed.
pub const CALL_SPLITTER_HEIGHT_DP: f32 = 6.0;

const DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);

/// Clamps a desired call panel height (dp) safely for any center column height,
/// including the minimum `480x360` window, without zeroing the chat feed or panicking.
pub fn clamp_call_panel_height_dp(raw_h: f32, center_h: f32) -> f32 {
    let min_call_h = 160.0_f32.min((center_h - 120.0).max(80.0));
    let max_call_h = (center_h - 120.0).max(min_call_h);
    if !raw_h.is_finite() {
        return min_call_h;
    }
    raw_h.clamp(min_call_h, max_call_h)
}

/// Formats compact telemetry for an active screen share (`codec`, `HW`/`SW`, `bitrate_kbps`).
/// Returns `None` when no screen-share metrics are populated.
pub fn format_screen_hud_stats(q: &ConnectionQuality) -> Option<String> {
    let codec = q
        .screen_codec
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let hw_tag = q.screen_hw_encoder.map(|hw| if hw { "HW" } else { "SW" });
    let bitrate = q.screen_bitrate_kbps.filter(|&kbps| kbps > 0);

    if codec.is_none() && hw_tag.is_none() && bitrate.is_none() {
        return None;
    }

    let mut parts = Vec::with_capacity(2);
    match (codec, hw_tag) {
        (Some(c), Some(tag)) => parts.push(format!("{c} ({tag})")),
        (Some(c), None) => parts.push(c.to_string()),
        (None, Some(tag)) => parts.push(tag.to_string()),
        (None, None) => {}
    }
    if let Some(kbps) = bitrate {
        parts.push(format!("{kbps} kbps"));
    }
    Some(format!("Экран: {}", parts.join(" · ")))
}

/// Interactive state for the 6dp horizontal splitter below the expanded call panel.
#[derive(Clone, Debug, Default)]
pub struct CallSplitterState {
    rect: Rect,
    hovered: bool,
    dragging: bool,
    custom_height_dp: Option<f32>,
    drag_start_height_dp: f32,
    drag_start_y_dp: f32,
    drag_moved: bool,
    last_click_at: Option<Instant>,
}

impl CallSplitterState {
    pub fn rect(&self) -> Rect {
        self.rect
    }

    pub fn is_hovered(&self) -> bool {
        self.hovered
    }

    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    pub fn custom_height_dp(&self) -> Option<f32> {
        self.custom_height_dp
    }

    pub fn set_rect(&mut self, rect: Rect) {
        self.rect = rect;
        if rect.h <= 0.0 && !self.dragging {
            self.hovered = false;
        }
    }

    pub fn clear_hover(&mut self) {
        self.hovered = false;
    }

    pub fn reset_interaction(&mut self) {
        self.dragging = false;
        self.hovered = false;
        self.drag_moved = false;
        self.last_click_at = None;
    }

    /// Synchronizes persisted height from [`ClientSettingsView::call_panel_height_dp`]
    /// when no drag is currently in progress.
    pub fn sync_from_snapshot(&mut self, snapshot_height: Option<f32>) {
        if !self.dragging {
            self.custom_height_dp = snapshot_height.filter(|h| h.is_finite() && *h > 0.0);
        }
    }

    pub fn update_hover(&mut self, pointer: Option<(f32, f32)>) {
        if self.rect.h <= 0.0 {
            self.hovered = self.dragging;
            return;
        }
        self.hovered = self.dragging
            || pointer.is_some_and(|(x, y)| {
                x.is_finite() && y.is_finite() && rect_contains(self.rect, x, y)
            });
    }

    /// Handles pointer events for dragging and double-click resetting the call panel height.
    pub fn handle_event(
        &mut self,
        event: &UiInputEvent,
        center_rect: Rect,
        splitter_rect: Rect,
        current_call_h: f32,
        settings: &mut ClientSettingsView,
        actions: &mut Vec<UiAction>,
    ) -> bool {
        self.rect = splitter_rect;

        if self.dragging {
            match event {
                UiInputEvent::MouseMove { y_dp, .. } if y_dp.is_finite() => {
                    if (*y_dp - self.drag_start_y_dp).abs() > 1.0 {
                        self.drag_moved = true;
                        self.last_click_at = None;
                    }
                    let raw_h = self.drag_start_height_dp + (*y_dp - self.drag_start_y_dp);
                    let clamped = clamp_call_panel_height_dp(raw_h, center_rect.h).round();
                    self.custom_height_dp = Some(clamped);
                    self.hovered = true;
                    return true;
                }
                UiInputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    state: ElementState::Released,
                    x_dp,
                    y_dp,
                    ..
                } => {
                    self.finish_drag(settings, actions);
                    self.update_hover(
                        (x_dp.is_finite() && y_dp.is_finite()).then_some((*x_dp, *y_dp)),
                    );
                    return true;
                }
                _ => return false,
            }
        }

        if splitter_rect.h <= 0.0 {
            self.hovered = false;
            return false;
        }

        match event {
            UiInputEvent::MouseMove { x_dp, y_dp } if x_dp.is_finite() && y_dp.is_finite() => {
                self.hovered = rect_contains(splitter_rect, *x_dp, *y_dp);
                false
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } if x_dp.is_finite() && y_dp.is_finite() => {
                if !rect_contains(splitter_rect, *x_dp, *y_dp) {
                    return false;
                }
                let is_double_click = self
                    .last_click_at
                    .is_some_and(|t| t.elapsed() <= DOUBLE_CLICK_WINDOW);
                if is_double_click {
                    self.last_click_at = None;
                    self.dragging = false;
                    self.drag_moved = false;
                    self.custom_height_dp = None;
                    if settings.call_panel_height_dp.is_some() {
                        settings.call_panel_height_dp = None;
                        actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
                            settings.clone(),
                        ))));
                    }
                    return true;
                }
                self.last_click_at = Some(Instant::now());
                self.dragging = true;
                self.drag_start_height_dp = current_call_h;
                self.drag_start_y_dp = *y_dp;
                self.drag_moved = false;
                self.hovered = true;
                true
            }
            _ => false,
        }
    }

    /// Ends an active drag and persists `call_panel_height_dp` if the height changed.
    pub fn finish_drag(&mut self, settings: &mut ClientSettingsView, actions: &mut Vec<UiAction>) {
        if !self.dragging {
            return;
        }
        self.dragging = false;
        if self.drag_moved {
            self.drag_moved = false;
            if let Some(new_h) = self.custom_height_dp
                && (new_h - self.drag_start_height_dp).abs() > 0.01
            {
                settings.call_panel_height_dp = Some(new_h);
                actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(Box::new(
                    settings.clone(),
                ))));
            }
        }
    }
}

/// Renders the 6dp horizontal splitter bar with hover/drag highlight and centered grip handle.
pub fn render_call_splitter(
    list: &mut DrawList,
    splitter_rect: Rect,
    hovered: bool,
    dragging: bool,
    scale: f32,
) {
    if splitter_rect.h <= 0.0 || splitter_rect.w <= 0.0 {
        return;
    }
    let s = safe_scale(scale);
    let bar = snap_rect(splitter_rect, s);
    let bg = if dragging {
        palette::ACCENT.with_alpha(0.22)
    } else if hovered {
        palette::ACCENT.with_alpha(0.12)
    } else {
        palette::BG
    };
    list.rect(bar, bg);

    let border_color = if dragging {
        palette::ACCENT.with_alpha(0.85)
    } else if hovered {
        palette::ACCENT.with_alpha(0.55)
    } else {
        palette::BORDER
    };
    list.rect(
        snap_rect(Rect::new(bar.x, bar.bottom() - 1.0, bar.w, 1.0), s),
        border_color,
    );

    let grip_w = 36.0_f32.min((bar.w - 16.0).max(12.0));
    let grip_h = 2.0;
    let grip = snap_rect(
        Rect::new(
            bar.x + (bar.w - grip_w) * 0.5,
            bar.y + (bar.h - grip_h) * 0.5,
            grip_w,
            grip_h,
        ),
        s,
    );
    let grip_color = if dragging {
        palette::ACCENT
    } else if hovered {
        palette::ACCENT.with_alpha(0.75)
    } else {
        palette::BORDER
    };
    list.rounded_rect(grip, [1.0; 4], grip_color);
}
