//! Cross-OS (Linux/Windows/macOS, pure-CPU without EGL) integration tests for
//! HiDPI scale matrices, long-chat scrolling, multiline composer/reply/edit
//! geometry, modals/overlays, and dynamic window resizing:
//! - DPI & resolution matrix (`1280x720@1.0` through `3840x2160@2.0`) with
//!   long Cyrillic/emoji messages, attachments/GIFs, active call, and panels
//! - Long chat (320 messages) wheel scroll up/down, jump-to-bottom, and chat
//!   switching with scroll reset and integer physical-pixel glyph baselines
//! - Multiline composer (`Shift+Enter`, Cyrillic, ZWJ emoji), Reply banner,
//!   Edit mode, and Edit cancel without feed/composer overlap
//! - Modals & overlays (Settings tabs, Search, CreateGroup, ConfirmModal,
//!   Emoji/GIF picker) inside viewport with clean `DrawList` audit
//! - Dynamic window resize cycle (`2560x1440` -> `800x600` -> `480x360` ->
//!   `2560x1440`) without panics, NaN/Inf, negative sizes, or broken layout

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use chrono::{Duration, TimeZone, Utc};
use rudis_core::traits::MediaDevice;
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, AttachmentLoadState, AuthPhase, CallParticipantView,
    ChatSummaryView, ConnectionQuality, CoreCommand, WsConnectionState,
};
use rudis_draw::{DrawCmd, DrawList, IRect, QuadKind, Rect, TextureIds};
use rudis_media::DecodedRgba;
use rudis_proto::{
    AttachmentDto, AttachmentKind, CallKind, CallParticipantState, CallStatus, ChatKind,
    ChatMemberDto, ChatMemberRole, GifItemDto, MessageDto, ReactionDto, UserDto, UserKind,
    UserSummaryDto,
};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{
    ActiveModal, ElementState, HoverActionKind, KeyCode, MemberRowAction, Modifiers,
    MouseButtonKind, PickerTab, SettingsTab, UiAction, UiApp, UiInputEvent, UiVideoFrame,
    VideoSlot, Viewport, safe_scale,
};
use uuid::Uuid;

fn dpi_matrix_viewports() -> [Viewport; 5] {
    [
        Viewport::new(1280, 720, 1.0),
        Viewport::new(1920, 1080, 1.25),
        Viewport::new(2560, 1440, 1.333),
        Viewport::new(2560, 1440, 1.5),
        Viewport::new(3840, 2160, 2.0),
    ]
}

fn standard_viewports() -> [Viewport; 2] {
    [
        Viewport::new(2560, 1440, 1.333),
        Viewport::new(1280, 720, 1.0),
    ]
}

fn viewport_rect(vp: Viewport) -> Rect {
    Rect::new(0.0, 0.0, vp.width_dp(), vp.height_dp())
}

fn rect_center(r: Rect) -> (f32, f32) {
    (r.x + r.w * 0.5, r.y + r.h * 0.5)
}

fn ts_base() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 10, 0, 0)
        .single()
        .expect("valid test timestamp")
}

fn make_text_system() -> TextSystem {
    TextSystem::new(
        Box::new(SystemFallbackFonts::headless()),
        Box::new(BitmapEmojiRaster::bundled_only()),
        TextureIds::new(),
    )
}

fn click_at(app: &mut UiApp, x_dp: f32, y_dp: f32) -> Vec<UiAction> {
    let mut actions = app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Pressed,
        x_dp,
        y_dp,
        modifiers: Modifiers::default(),
    });
    actions.extend(app.handle_event(UiInputEvent::MouseButton {
        button: MouseButtonKind::Left,
        state: ElementState::Released,
        x_dp,
        y_dp,
        modifiers: Modifiers::default(),
    }));
    actions
}

fn key_down(key: KeyCode) -> UiInputEvent {
    UiInputEvent::KeyDown {
        key,
        modifiers: Modifiers::default(),
        physical_key: None,
    }
}

fn shift_enter() -> UiInputEvent {
    UiInputEvent::KeyDown {
        key: KeyCode::Enter,
        modifiers: Modifiers {
            shift: true,
            ..Modifiers::default()
        },
        physical_key: None,
    }
}

fn assert_rect_inside(inner: Rect, outer: Rect, label: &str) {
    assert!(
        inner.x.is_finite() && inner.y.is_finite() && inner.w.is_finite() && inner.h.is_finite(),
        "{label}: rect has non-finite coords: {inner:?}"
    );
    assert!(
        inner.w > 0.0 && inner.h > 0.0,
        "{label}: expected non-empty rect, got {inner:?}"
    );
    assert!(
        inner.x >= outer.x - 1.5
            && inner.y >= outer.y - 1.5
            && inner.right() <= outer.right() + 1.5
            && inner.bottom() <= outer.bottom() + 1.5,
        "{label}: inner {inner:?} exceeds outer {outer:?}"
    );
}

fn assert_no_overlap(a: Rect, b: Rect, label: &str) {
    let ox = a.right().min(b.right()) - a.x.max(b.x);
    let oy = a.bottom().min(b.bottom()) - a.y.max(b.y);
    assert!(
        !(ox > 0.5 && oy > 0.5),
        "{label}: rects overlap by {ox:.1}x{oy:.1} dp ({a:?} vs {b:?})"
    );
}

// ---------------------------------------------------------------------------
// Pure-CPU DrawList layout, numeric, baseline, overlap & clipping audit
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
struct AuditViolation {
    screen: String,
    resolution: String,
    category: &'static str,
    label: String,
    detail: String,
}

impl fmt::Display for AuditViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{} @ {}] {} ({}): {}",
            self.screen, self.resolution, self.category, self.label, self.detail
        )
    }
}

#[derive(Clone, Copy, Debug)]
struct GlyphRun {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl GlyphRun {
    fn new(r: Rect) -> Self {
        Self {
            left: r.x,
            top: r.y,
            right: r.right(),
            bottom: r.bottom(),
        }
    }

    fn mid_y(&self) -> f32 {
        (self.top + self.bottom) * 0.5
    }

    fn as_rect(&self) -> Rect {
        Rect::new(
            self.left,
            self.top,
            (self.right - self.left).max(0.0),
            (self.bottom - self.top).max(0.0),
        )
    }

    fn can_merge(&self, r: Rect, scale: f32) -> bool {
        let r_mid_y = r.y + r.h * 0.5;
        let same_line = (r_mid_y - self.mid_y()).abs() <= 8.0 * scale;
        let near_x = r.x >= self.right - 4.0 * scale && r.x <= self.right + 40.0 * scale;
        same_line && near_x
    }

    fn extend(&mut self, r: Rect) {
        self.left = self.left.min(r.x);
        self.top = self.top.min(r.y);
        self.right = self.right.max(r.right());
        self.bottom = self.bottom.max(r.bottom());
    }
}

#[derive(Clone, Copy, Debug)]
struct RecordedRun {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

fn format_resolution(viewport: Viewport) -> String {
    format!(
        "{}x{}@{:.3}",
        viewport.width_px, viewport.height_px, viewport.scale
    )
}

fn clip_rect_px(r: Rect, clip: Option<IRect>) -> Option<Rect> {
    let (left, top, right, bottom) = if let Some(c) = clip {
        (
            r.x.max(c.x as f32),
            r.y.max(c.y as f32),
            r.right().min((c.x + c.w) as f32),
            r.bottom().min((c.y + c.h) as f32),
        )
    } else {
        (r.x, r.y, r.right(), r.bottom())
    };
    if right > left && bottom > top {
        Some(Rect::new(left, top, right - left, bottom - top))
    } else {
        None
    }
}

fn overlap_px(a: Rect, b: RecordedRun) -> (f32, f32) {
    let ox = a.right().min(b.right) - a.x.max(b.left);
    let oy = a.bottom().min(b.bottom) - a.y.max(b.top);
    (ox, oy)
}

fn audit_draw_list_numerics(
    screen: &str,
    viewport: Viewport,
    list: &DrawList,
    violations: &mut Vec<AuditViolation>,
) {
    let res = format_resolution(viewport);
    for (idx, quad) in list.quads().iter().enumerate() {
        let all_finite = quad.rect.iter().all(|v| v.is_finite())
            && quad.uv.iter().all(|v| v.is_finite())
            && quad.color.iter().all(|v| v.is_finite())
            && quad.color2.iter().all(|v| v.is_finite())
            && quad.params.iter().all(|v| v.is_finite());
        if !all_finite {
            violations.push(AuditViolation {
                screen: screen.to_string(),
                resolution: res.clone(),
                category: "non-finite",
                label: format!("quad-{idx}"),
                detail: format!("quad contains NaN or Inf: rect={:?}", quad.rect),
            });
            continue;
        }
        if quad.rect[2] < 0.0 || quad.rect[3] < 0.0 {
            violations.push(AuditViolation {
                screen: screen.to_string(),
                resolution: res.clone(),
                category: "negative-size",
                label: format!("quad-{idx}"),
                detail: format!("quad has negative dimensions: rect={:?}", quad.rect),
            });
        }
        if quad.kind() == QuadKind::Glyph {
            let y_frac = (quad.rect[1] - quad.rect[1].round()).abs();
            if y_frac > 1e-3 {
                violations.push(AuditViolation {
                    screen: screen.to_string(),
                    resolution: res.clone(),
                    category: "fractional-baseline",
                    label: format!("glyph-{idx}"),
                    detail: format!(
                        "glyph quad has fractional physical Y={:.4} (rect={:?})",
                        quad.rect[1], quad.rect
                    ),
                });
            }
        }
    }
    for (idx, cmd) in list.cmds().iter().enumerate() {
        if let DrawCmd::Clip(Some(c)) = *cmd
            && (c.w < 0 || c.h < 0)
        {
            violations.push(AuditViolation {
                screen: screen.to_string(),
                resolution: res.clone(),
                category: "negative-size",
                label: format!("clip-{idx}"),
                detail: format!("clip rect has negative dimensions: {c:?}"),
            });
        }
    }
}

struct DrawListAuditState<'a> {
    screen: &'a str,
    res: String,
    viewport: Viewport,
    active_clip: Option<IRect>,
    containers: Vec<Rect>,
    layer_runs: Vec<RecordedRun>,
    clip_line_mids: Vec<f32>,
    clip_multiline_reported: bool,
}

impl<'a> DrawListAuditState<'a> {
    fn new(screen: &'a str, viewport: Viewport) -> Self {
        Self {
            screen,
            res: format_resolution(viewport),
            viewport,
            active_clip: None,
            containers: Vec::new(),
            layer_runs: Vec::new(),
            clip_line_mids: Vec::new(),
            clip_multiline_reported: false,
        }
    }

    fn reset_layer(&mut self) {
        self.containers.clear();
        self.layer_runs.clear();
        self.clip_line_mids.clear();
        self.clip_multiline_reported = false;
    }

    fn check_glyph_run(&mut self, run: GlyphRun, violations: &mut Vec<AuditViolation>) {
        let s = safe_scale(self.viewport.scale);
        let vw_px = self.viewport.width_px as f32;
        let vh_px = self.viewport.height_px as f32;
        let tol = 1.5;

        if let Some(c) = self.active_clip {
            if (c.h as f32) <= 54.0 * s {
                let clip_top = c.y as f32;
                let clip_bottom = (c.y + c.h) as f32;
                if run.top < clip_top - tol || run.bottom > clip_bottom + tol {
                    violations.push(AuditViolation {
                        screen: self.screen.to_string(),
                        resolution: self.res.clone(),
                        category: "vertical-clip",
                        label: "clipped-glyph-run".to_string(),
                        detail: format!(
                            "glyph run y=[{:.1}..{:.1}] px exceeds compact clip y=[{:.1}..{:.1}] px (clip_h={:.1} px)",
                            run.top, run.bottom, clip_top, clip_bottom, c.h as f32
                        ),
                    });
                }
                let mid_y = run.mid_y();
                if (c.h as f32) <= 38.0 * s
                    && !self.clip_multiline_reported
                    && self
                        .clip_line_mids
                        .iter()
                        .any(|&prev_mid| (mid_y - prev_mid).abs() > 10.0 * s)
                {
                    self.clip_multiline_reported = true;
                    violations.push(AuditViolation {
                        screen: self.screen.to_string(),
                        resolution: self.res.clone(),
                        category: "vertical-clip",
                        label: "multiline-in-compact-clip".to_string(),
                        detail: format!(
                            "multiple text lines inside compact clip [{}, {}, {}, {}] px (mid_y={:.1}, prev={:.1})",
                            c.x, c.y, c.w, c.h, mid_y, self.clip_line_mids[0]
                        ),
                    });
                }
                self.clip_line_mids.push(mid_y);
            }
        } else {
            if run.left < -tol
                || run.top < -tol
                || run.right > vw_px + tol
                || run.bottom > vh_px + tol
            {
                violations.push(AuditViolation {
                    screen: self.screen.to_string(),
                    resolution: self.res.clone(),
                    category: "viewport-overflow",
                    label: "unclipped-glyph-run".to_string(),
                    detail: format!(
                        "glyph run [{:.1}, {:.1}, {:.1}, {:.1}] exceeds viewport [0..{:.1}, 0..{:.1}]",
                        run.left, run.top, run.right, run.bottom, vw_px, vh_px
                    ),
                });
            }

            let start_x = run.left + 1.0;
            let mid_y = run.mid_y();
            if let Some(container) = self.containers.iter().rev().find(|c| {
                start_x >= c.x
                    && start_x <= c.right()
                    && mid_y >= c.y
                    && mid_y <= c.bottom()
                    && run.top >= c.y - 4.0
                    && run.bottom <= c.bottom() + 4.0
            }) && (run.right > container.right() + tol || run.left < container.x - tol)
            {
                violations.push(AuditViolation {
                    screen: self.screen.to_string(),
                    resolution: self.res.clone(),
                    category: "container-overflow",
                    label: "unclipped-glyph-run".to_string(),
                    detail: format!(
                        "glyph run x=[{:.1}..{:.1}] y=[{:.1}..{:.1}] overflows container [{:.1}..{:.1}, {:.1}..{:.1}]",
                        run.left,
                        run.right,
                        run.top,
                        run.bottom,
                        container.x,
                        container.right(),
                        container.y,
                        container.bottom()
                    ),
                });
            }
        }

        if let Some(vis) = clip_rect_px(run.as_rect(), self.active_clip) {
            let min_overlap = 2.0 * s;
            if let Some(prev) = self.layer_runs.iter().find(|&&prev| {
                let (ox, oy) = overlap_px(vis, prev);
                ox > min_overlap && oy > min_overlap
            }) {
                let (ox, oy) = overlap_px(vis, *prev);
                violations.push(AuditViolation {
                    screen: self.screen.to_string(),
                    resolution: self.res.clone(),
                    category: "glyph-overlap",
                    label: "overlapping-glyph-runs".to_string(),
                    detail: format!(
                        "glyph run [{:.1}..{:.1}, {:.1}..{:.1}] px overlaps earlier run [{:.1}..{:.1}, {:.1}..{:.1}] px by {:.1}x{:.1} px",
                        vis.x,
                        vis.right(),
                        vis.y,
                        vis.bottom(),
                        prev.left,
                        prev.right,
                        prev.top,
                        prev.bottom,
                        ox,
                        oy
                    ),
                });
            }
            self.layer_runs.push(RecordedRun {
                left: vis.x,
                top: vis.y,
                right: vis.right(),
                bottom: vis.bottom(),
            });
        }
    }
}

fn audit_draw_list(
    screen: &str,
    viewport: Viewport,
    list: &DrawList,
    floating_overlays: &[Rect],
    violations: &mut Vec<AuditViolation>,
) {
    audit_draw_list_numerics(screen, viewport, list, violations);

    let s = safe_scale(viewport.scale);
    let vw_px = viewport.width_px as f32;
    let vh_px = viewport.height_px as f32;
    let quads = list.quads();

    let mut state = DrawListAuditState::new(screen, viewport);
    let mut current_run: Option<GlyphRun> = None;

    for cmd in list.cmds() {
        match *cmd {
            DrawCmd::Clip(clip) => {
                if let Some(run) = current_run.take() {
                    state.check_glyph_run(run, violations);
                }
                if let Some(c) = clip
                    && (c.x < 0
                        || c.y < 0
                        || c.x + c.w > viewport.width_px as i32 + 1
                        || c.y + c.h > viewport.height_px as i32 + 1)
                {
                    violations.push(AuditViolation {
                        screen: screen.to_string(),
                        resolution: state.res.clone(),
                        category: "viewport-overflow",
                        label: "clip-rect".to_string(),
                        detail: format!(
                            "clip [{}, {}, {}, {}] exceeds viewport {}x{}",
                            c.x, c.y, c.w, c.h, viewport.width_px, viewport.height_px
                        ),
                    });
                }
                state.active_clip = clip;
                state.clip_line_mids.clear();
                state.clip_multiline_reported = false;
            }
            DrawCmd::Quads { start, end } => {
                let slice_start = (start as usize).min(quads.len());
                let slice_end = (end as usize).min(quads.len());
                for quad in &quads[slice_start..slice_end] {
                    let r = Rect::new(quad.rect[0], quad.rect[1], quad.rect[2], quad.rect[3]);
                    match quad.kind() {
                        QuadKind::Glyph => {
                            if let Some(ref mut run) = current_run {
                                if run.can_merge(r, s) {
                                    run.extend(r);
                                } else {
                                    let finished = *run;
                                    *run = GlyphRun::new(r);
                                    state.check_glyph_run(finished, violations);
                                }
                            } else {
                                current_run = Some(GlyphRun::new(r));
                            }
                        }
                        QuadKind::Solid | QuadKind::Rounded | QuadKind::Gradient => {
                            if let Some(run) = current_run.take() {
                                state.check_glyph_run(run, violations);
                            }
                            let is_filled = quad.params[5] == 0.0;
                            let alpha = quad.color[3].max(quad.color2[3]);
                            let is_visible = alpha > 0.0;
                            let is_full_backdrop =
                                is_filled && is_visible && r.w >= vw_px - 4.0 && r.h >= vh_px - 4.0;
                            if is_full_backdrop {
                                state.reset_layer();
                            } else if state.active_clip.is_none()
                                && is_filled
                                && alpha >= 0.9
                                && r.w >= 140.0 * s
                                && r.h >= 64.0 * s
                            {
                                state.layer_runs.retain(|&prev| {
                                    let (ox, oy) = overlap_px(r, prev);
                                    !(ox > 0.0 && oy > 0.0)
                                });
                                state.containers.push(r);
                            } else {
                                if is_filled
                                    && alpha > 0.5
                                    && r.w > 0.0
                                    && r.h > 0.0
                                    && r.h <= 56.0 * s
                                    && r.w <= 320.0 * s
                                    && let Some(vis_r) = clip_rect_px(r, state.active_clip)
                                {
                                    let is_floating_overlay = floating_overlays.iter().any(|ov| {
                                        (vis_r.x - ov.x * s).abs() <= 2.0
                                            && (vis_r.y - ov.y * s).abs() <= 2.0
                                            && (vis_r.w - ov.w * s).abs() <= 2.0
                                            && (vis_r.h - ov.h * s).abs() <= 2.0
                                    });
                                    if is_floating_overlay {
                                        state.layer_runs.retain(|&prev| {
                                            let (ox, oy) = overlap_px(vis_r, prev);
                                            !(ox > 0.0 && oy > 0.0)
                                        });
                                    } else {
                                        let min_overlap = 2.0 * s;
                                        if let Some(prev) = state.layer_runs.iter().find(|&&prev| {
                                            let (ox, oy) = overlap_px(vis_r, prev);
                                            ox > min_overlap && oy > min_overlap
                                        }) {
                                            let (ox, oy) = overlap_px(vis_r, *prev);
                                            violations.push(AuditViolation {
                                                screen: screen.to_string(),
                                                resolution: state.res.clone(),
                                                category: "element-overlap",
                                                label: "control-over-text".to_string(),
                                                detail: format!(
                                                    "filled quad [{:.1}, {:.1}, {:.1}, {:.1}] px overlaps earlier glyph run [{:.1}..{:.1}, {:.1}..{:.1}] px by {:.1}x{:.1} px",
                                                    vis_r.x,
                                                    vis_r.y,
                                                    vis_r.w,
                                                    vis_r.h,
                                                    prev.left,
                                                    prev.right,
                                                    prev.top,
                                                    prev.bottom,
                                                    ox,
                                                    oy
                                                ),
                                            });
                                        }
                                    }
                                }
                                if is_filled && is_visible && r.w >= 48.0 * s && r.h >= 20.0 * s {
                                    state.containers.push(r);
                                }
                            }
                        }
                        QuadKind::Image | QuadKind::YuvI420 => {
                            if let Some(run) = current_run.take() {
                                state.check_glyph_run(run, violations);
                            }
                        }
                    }
                }
            }
            DrawCmd::UploadTexture(_) | DrawCmd::UploadYuvI420(_) | DrawCmd::FreeTexture(_) => {}
        }
    }

    if let Some(run) = current_run.take() {
        state.check_glyph_run(run, violations);
    }
}

fn render_once(app: &mut UiApp, vp: Viewport) -> DrawList {
    let mut ts = make_text_system();
    let mut icons = IconRasterizer::new(vp.scale);
    let mut list = DrawList::new();
    app.render(&mut list, &mut ts, &mut icons, vp);
    assert!(
        !list.quads().is_empty(),
        "@ {}: DrawList must not be empty",
        format_resolution(vp)
    );
    list
}

fn render_and_audit(screen: &str, app: &mut UiApp, vp: Viewport) -> DrawList {
    let list = render_once(app, vp);
    let floating: Vec<Rect> = app
        .chat_feed()
        .layout()
        .scroll_down_btn_rect
        .into_iter()
        .collect();
    let mut violations = Vec::new();
    audit_draw_list(screen, vp, &list, &floating, &mut violations);
    assert!(
        violations.is_empty(),
        "{screen} layout audit failed:\n{}",
        violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
    list
}

fn assert_numerics_clean(screen: &str, vp: Viewport, list: &DrawList) {
    let mut violations = Vec::new();
    audit_draw_list_numerics(screen, vp, list, &mut violations);
    assert!(
        violations.is_empty(),
        "{screen} numeric/baseline audit failed:\n{}",
        violations
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    );
}

// ---------------------------------------------------------------------------
// Fixture builders
// ---------------------------------------------------------------------------

fn make_user(id: Uuid, username: &str, display_name: &str, is_admin: bool) -> UserDto {
    UserDto {
        id,
        username: Some(username.to_string()),
        display_name: display_name.to_string(),
        kind: UserKind::Registered,
        is_admin,
        disabled_at: None,
        created_at: ts_base(),
        last_seen_at: Some(ts_base()),
        avatar_hash: None,
    }
}

fn make_solid_decoded_rgba(w: u32, h: u32, rgba: [u8; 4]) -> Arc<DecodedRgba> {
    let pixel_count = (w as usize) * (h as usize);
    let mut buf = Vec::with_capacity(pixel_count * 4);
    for _ in 0..pixel_count {
        buf.extend_from_slice(&rgba);
    }
    Arc::new(DecodedRgba {
        w,
        h,
        has_alpha: true,
        rgba: buf,
        frames: Vec::new(),
    })
}

fn rich_chat_snapshot(with_active_call: bool) -> AppStateSnapshot {
    let me_id = Uuid::from_u128(0x01);
    let peer1_id = Uuid::from_u128(0x02);
    let peer2_id = Uuid::from_u128(0x03);
    let group_id = Uuid::from_u128(0x10);
    let dm_id = Uuid::from_u128(0x20);
    let call_id = Uuid::from_u128(0x90);

    let msg1_id = Uuid::from_u128(0x1001);
    let msg2_id = Uuid::from_u128(0x1002);
    let msg3_id = Uuid::from_u128(0x1003);
    let gif_att_id = Uuid::from_u128(0xA001);
    let file_att_id = Uuid::from_u128(0xA002);

    let mut members = HashMap::new();
    let group_members = vec![
        ChatMemberDto {
            user_id: me_id,
            username: Some("sergey".to_string()),
            display_name: "Сергей".to_string(),
            kind: UserKind::Registered,
            role: ChatMemberRole::Owner,
            online: true,
            joined_at: ts_base(),
            last_seen_at: Some(ts_base()),
            avatar_hash: None,
        },
        ChatMemberDto {
            user_id: peer1_id,
            username: Some("alexandra".to_string()),
            display_name: "Александра Константинопольская".to_string(),
            kind: UserKind::Registered,
            role: ChatMemberRole::Member,
            online: true,
            joined_at: ts_base(),
            last_seen_at: Some(ts_base()),
            avatar_hash: None,
        },
        ChatMemberDto {
            user_id: peer2_id,
            username: Some("oleg".to_string()),
            display_name: "Олег".to_string(),
            kind: UserKind::Registered,
            role: ChatMemberRole::Member,
            online: false,
            joined_at: ts_base(),
            last_seen_at: Some(ts_base() - Duration::minutes(40)),
            avatar_hash: None,
        },
    ];
    members.insert(group_id, group_members.clone());
    members.insert(dm_id, group_members[..2].to_vec());

    let gif_attachment = AttachmentDto {
        id: gif_att_id,
        chat_id: group_id,
        uploader_id: peer1_id,
        kind: AttachmentKind::Image,
        original_filename: "celebration.gif".to_string(),
        mime_type: "image/gif".to_string(),
        size_bytes: 245_760,
        width: Some(320),
        height: Some(180),
        thumbhash: None,
        sha256: None,
        source_gif_key: Some("klipy:demo-celebration".to_string()),
        created_at: ts_base() + Duration::minutes(2),
    };
    let file_attachment = AttachmentDto {
        id: file_att_id,
        chat_id: group_id,
        uploader_id: me_id,
        kind: AttachmentKind::File,
        original_filename: "релиз-план-2026.pdf".to_string(),
        mime_type: "application/pdf".to_string(),
        size_bytes: 1_284_000,
        width: None,
        height: None,
        thumbhash: None,
        sha256: None,
        source_gif_key: None,
        created_at: ts_base() + Duration::minutes(5),
    };

    let messages = vec![
        MessageDto {
            id: msg1_id,
            chat_id: group_id,
            seq: 1,
            sender_id: peer1_id,
            client_msg_id: Uuid::from_u128(0x2001),
            reply_to_id: None,
            body: concat!(
                "Длинное кириллическое сообщение с эмодзи 🚀🔥✨ и ZWJ 👨‍👩‍👧‍👦 🧑‍💻 ",
                "для проверки переноса строк, шрифтовых метрик и DPI-масштабирования ",
                "на Linux, Windows и macOS."
            )
            .to_string(),
            attachments: vec![],
            reactions: vec![
                ReactionDto {
                    emoji: "🔥".to_string(),
                    user_ids: vec![me_id, peer1_id],
                },
                ReactionDto {
                    emoji: "👍".to_string(),
                    user_ids: vec![peer2_id],
                },
            ],
            created_at: ts_base(),
            edited_at: None,
            deleted_at: None,
        },
        MessageDto {
            id: msg2_id,
            chat_id: group_id,
            seq: 2,
            sender_id: peer1_id,
            client_msg_id: Uuid::from_u128(0x2002),
            reply_to_id: Some(msg1_id),
            body: "Вот GIF-вложение с предпросмотром 🎬".to_string(),
            attachments: vec![gif_attachment],
            reactions: vec![],
            created_at: ts_base() + Duration::minutes(2),
            edited_at: None,
            deleted_at: None,
        },
        MessageDto {
            id: msg3_id,
            chat_id: group_id,
            seq: 3,
            sender_id: me_id,
            client_msg_id: Uuid::from_u128(0x2003),
            reply_to_id: None,
            body: "Прикрепил PDF-спецификацию по рендеру и звонкам ✅".to_string(),
            attachments: vec![file_attachment],
            reactions: vec![],
            created_at: ts_base() + Duration::minutes(5),
            edited_at: None,
            deleted_at: None,
        },
    ];

    let mut decoded_images = HashMap::new();
    decoded_images.insert(
        gif_att_id,
        make_solid_decoded_rgba(32, 18, [88, 120, 220, 255]),
    );

    let mut attachment_states = HashMap::new();
    attachment_states.insert(gif_att_id, AttachmentLoadState::Ready { local_path: None });
    attachment_states.insert(file_att_id, AttachmentLoadState::Ready { local_path: None });

    let active_call = with_active_call.then(|| ActiveCallState {
        call_id,
        chat_id: group_id,
        kind: CallKind::Group,
        status: CallStatus::Active,
        started_at: ts_base(),
        connected: true,
        reconnecting: false,
        muted: false,
        deafened: false,
        camera_on: false,
        local_screen_share: None,
        participants: vec![
            CallParticipantView {
                user_id: peer1_id,
                display_name: "Александра".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: true,
                speaking: true,
                local_volume: 1.0,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(18),
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: peer2_id,
                display_name: "Олег".to_string(),
                state: CallParticipantState::Joined,
                muted: true,
                deafened: false,
                camera_on: false,
                speaking: false,
                local_volume: 0.9,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(26),
                vad_threshold_db: None,
                mic_gain: None,
            },
            CallParticipantView {
                user_id: me_id,
                display_name: "Сергей".to_string(),
                state: CallParticipantState::Joined,
                muted: false,
                deafened: false,
                camera_on: false,
                speaking: false,
                local_volume: 1.0,
                screen_sharing: false,
                screen_width: 0,
                screen_height: 0,
                screen_fps: 0,
                screen_audio_active: false,
                screen_local_volume: 1.0,
                rtt_ms: Some(12),
                vad_threshold_db: None,
                mic_gain: None,
            },
        ],
    });

    let mut snap = AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(make_user(me_id, "sergey", "Сергей", true)),
        directory_users: vec![
            UserSummaryDto {
                id: peer1_id,
                username: Some("alexandra".to_string()),
                display_name: "Александра Константинопольская".to_string(),
                kind: UserKind::Registered,
                online: true,
                last_seen_at: Some(ts_base()),
                avatar_hash: None,
            },
            UserSummaryDto {
                id: peer2_id,
                username: Some("oleg".to_string()),
                display_name: "Олег".to_string(),
                kind: UserKind::Registered,
                online: false,
                last_seen_at: Some(ts_base() - Duration::minutes(40)),
                avatar_hash: None,
            },
        ],
        selected_chat_id: Some(group_id),
        chats: vec![
            ChatSummaryView {
                id: group_id,
                kind: ChatKind::Group,
                title: "Команда Rudis 🚀 — звук, рендер и релизы".to_string(),
                raw_title: Some("Команда Rudis 🚀 — звук, рендер и релизы".to_string()),
                peer_user_id: None,
                peer_online: false,
                member_count: 3,
                my_role: Some(ChatMemberRole::Owner),
                last_msg_seq: 3,
                last_read_seq: 3,
                unread_count: 0,
                muted_until: None,
                last_message_preview: Some("Прикрепил PDF-спецификацию ✅".to_string()),
                last_message_at: Some(ts_base() + Duration::minutes(5)),
                active_call_id: with_active_call.then_some(call_id),
            },
            ChatSummaryView {
                id: dm_id,
                kind: ChatKind::Dm,
                title: "Александра Константинопольская ✨".to_string(),
                raw_title: None,
                peer_user_id: Some(peer1_id),
                peer_online: true,
                member_count: 2,
                my_role: Some(ChatMemberRole::Member),
                last_msg_seq: 12,
                last_read_seq: 7,
                unread_count: 5,
                muted_until: None,
                last_message_preview: Some("Созвонимся после прогона CI?".to_string()),
                last_message_at: Some(ts_base() + Duration::minutes(1)),
                active_call_id: None,
            },
        ],
        chat_members: members,
        messages,
        decoded_images,
        attachment_states,
        active_call,
        connection_quality: ConnectionQuality {
            rtt_ms: Some(15),
            jitter_ms: Some(2),
            loss_pct: 0.0,
            transport: "UDP mux".to_string(),
            ..ConnectionQuality::default()
        },
        audio_inputs: vec![MediaDevice {
            id: "mic-1".to_string(),
            name: "USB Studio Mic".to_string(),
            is_default: true,
        }],
        audio_outputs: vec![MediaDevice {
            id: "out-1".to_string(),
            name: "Headphones Pro".to_string(),
            is_default: true,
        }],
        cameras: vec![MediaDevice {
            id: "cam-1".to_string(),
            name: "HD Webcam".to_string(),
            is_default: true,
        }],
        gif_configured: true,
        gif_items: vec![
            GifItemDto {
                id: "gif-1".to_string(),
                title: "Ракета".to_string(),
                gif_url: "https://example.invalid/rocket.gif".to_string(),
                preview_url: "https://example.invalid/rocket_preview.gif".to_string(),
                width: 240,
                height: 160,
            },
            GifItemDto {
                id: "gif-2".to_string(),
                title: "Аплодисменты".to_string(),
                gif_url: "https://example.invalid/clap.gif".to_string(),
                preview_url: "https://example.invalid/clap_preview.gif".to_string(),
                width: 240,
                height: 180,
            },
        ],
        ..AppStateSnapshot::default()
    };
    snap.online_user_ids.insert(me_id);
    snap.online_user_ids.insert(peer1_id);
    snap
}

fn generate_messages(chat_id: Uuid, count: usize, me_id: Uuid, peer_id: Uuid) -> Vec<MessageDto> {
    let base = ts_base();
    (0..count)
        .map(|i| {
            let seq = (i + 1) as i64;
            let sender_id = if i % 3 == 0 { me_id } else { peer_id };
            let body = match i % 4 {
                0 => format!(
                    "Сообщение #{seq}: длинный текст с кириллицей, проверкой переносов и эмодзи 🚀🔥"
                ),
                1 => format!(
                    "Сообщение #{seq}:\nВторая строка для проверки многострочного рендера\nТретья строка с ZWJ 👨‍👩‍👧‍👦"
                ),
                2 => format!("Короткий ответ #{seq} 👍"),
                _ => format!(
                    "Техническая заметка #{seq}: проверяем стабильность скролла и целочисленный baseline на разных DPI."
                ),
            };
            MessageDto {
                id: Uuid::from_u128(0x10_0000 + (chat_id.as_u128() & 0xFFFF) * 0x1000 + i as u128),
                chat_id,
                seq,
                sender_id,
                client_msg_id: Uuid::from_u128(0x20_0000 + i as u128),
                reply_to_id: None,
                body,
                attachments: vec![],
                reactions: vec![],
                created_at: base + Duration::minutes((i as i64) * 3),
                edited_at: None,
                deleted_at: None,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 1. DPI & resolution matrix: full chat + active call + attachments + panels
// ---------------------------------------------------------------------------

#[test]
fn dpi_and_resolution_matrix_full_chat_with_call_and_attachments() {
    let peer1_id = Uuid::from_u128(0x02);

    for vp in dpi_matrix_viewports() {
        let vp_rect = viewport_rect(vp);
        let snap = rich_chat_snapshot(true);

        let mut app = UiApp::new();
        app.apply_snapshot(snap);
        app.update_video_frame(UiVideoFrame {
            slot: VideoSlot::Remote(peer1_id),
            version: 1,
            width: 16,
            height: 9,
            premul_rgba: Arc::from(vec![110u8; 16 * 9 * 4]),
            yuv_i420: None,
            rotation_deg: 0,
            mirror: false,
        });

        let label = format!("dpi-matrix-{}", format_resolution(vp));
        let _list = render_and_audit(&label, &mut app, vp);

        let sidebar_rect = app.sidebar().layout().panel_rect;
        let feed_area = app.chat_feed().layout().area_rect;
        let feed_vp = app.chat_feed().layout().feed_viewport_rect;
        let composer_rect = app.chat_feed().layout().composer_rect;
        let members_rect = app.members_search().panel_layout().panel_rect;

        assert_rect_inside(sidebar_rect, vp_rect, "sidebar panel");
        assert_rect_inside(feed_area, vp_rect, "chat feed area");
        assert_rect_inside(feed_vp, feed_area, "chat feed viewport");
        assert_rect_inside(composer_rect, feed_area, "chat composer");
        assert_rect_inside(members_rect, vp_rect, "members panel");

        assert_no_overlap(sidebar_rect, feed_area, "sidebar vs chat feed");
        assert_no_overlap(feed_area, members_rect, "chat feed vs members panel");
        assert_no_overlap(feed_vp, composer_rect, "feed viewport vs composer");

        let call_tiles = &app.call_panel().call_layout().tile_rects;
        assert_eq!(call_tiles.len(), 3, "all 3 call participants must render");
        for (i, (_, a)) in call_tiles.iter().enumerate() {
            assert_rect_inside(*a, vp_rect, "call tile inside viewport");
            for (_, b) in &call_tiles[i + 1..] {
                assert_no_overlap(*a, *b, "call tiles overlap");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 2. Long chat (320 messages): scroll up/down, jump-to-bottom & chat switch
// ---------------------------------------------------------------------------

#[test]
fn long_chat_320_messages_scroll_wheel_and_chat_switch() {
    let me_id = Uuid::from_u128(0x01);
    let peer_id = Uuid::from_u128(0x02);
    let chat1_id = Uuid::from_u128(0x10);
    let chat2_id = Uuid::from_u128(0x20);

    let chat1_msgs = generate_messages(chat1_id, 320, me_id, peer_id);
    let chat2_msgs = generate_messages(chat2_id, 120, me_id, peer_id);

    for vp in standard_viewports() {
        let mut snap = rich_chat_snapshot(false);
        snap.selected_chat_id = Some(chat1_id);
        snap.messages = chat1_msgs.clone();

        let mut app = UiApp::new();
        app.apply_snapshot(snap.clone());

        // Initial render pins to bottom and virtualizes the 320-message list.
        render_and_audit("long-chat-initial-bottom", &mut app, vp);
        let max_scroll = app.chat_feed().scroll.max_scroll_dp();
        assert!(
            max_scroll > 1000.0,
            "320 messages must produce tall scrollable content, got max_scroll={max_scroll}"
        );
        let rendered_initial = app.chat_feed().last_rendered_messages();
        assert!(
            rendered_initial > 0 && rendered_initial < 320,
            "feed must virtualize 320 messages, rendered={rendered_initial}"
        );
        assert!(app.chat_feed().stick_to_bottom);
        assert!(app.chat_feed().scroll.is_near_bottom(32.0, vp.scale));

        // Wheel scroll UP in multiple steps and audit intermediate + settled frames.
        let (fx, fy) = rect_center(app.chat_feed().layout().feed_viewport_rect);
        for step in 0..4 {
            let _ = app.handle_event(UiInputEvent::Scroll {
                delta_x_dp: 0.0,
                delta_y_dp: -600.0,
                x_dp: fx,
                y_dp: fy,
            });
            for _ in 0..6 {
                let _ = app.tick_animations(0.016);
            }
            let _ = render_and_audit(&format!("long-chat-scroll-up-{step}"), &mut app, vp);
        }
        app.settle_animations();
        render_and_audit("long-chat-scroll-up-settled", &mut app, vp);

        let mid_offset = app.chat_feed().scroll.offset_dp(vp.scale);
        assert!(
            !app.chat_feed().stick_to_bottom,
            "scrolling up must release stick_to_bottom"
        );
        assert!(
            mid_offset < max_scroll - 200.0,
            "expected scroll offset well above bottom, got {mid_offset} / {max_scroll}"
        );
        assert!(
            app.chat_feed().layout().scroll_down_btn_rect.is_some(),
            "scroll-to-bottom button must appear when scrolled away from bottom"
        );

        // Jump all the way to the top and verify clean audit at offset 0.
        app.chat_feed_mut().scroll.jump_to(0.0);
        render_and_audit("long-chat-scroll-top", &mut app, vp);
        assert!(
            app.chat_feed().scroll.offset_dp(vp.scale) <= 1.0,
            "expected offset near 0 at top"
        );

        // Wheel scroll back down + click scroll-to-bottom button to return to bottom.
        let _ = app.handle_event(UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: 900.0,
            x_dp: fx,
            y_dp: fy,
        });
        app.settle_animations();
        render_and_audit("long-chat-scroll-down-partial", &mut app, vp);

        let scroll_down_btn = app
            .chat_feed()
            .layout()
            .scroll_down_btn_rect
            .expect("scroll_down_btn_rect must be visible while away from bottom");
        let (sdx, sdy) = rect_center(scroll_down_btn);
        let _ = click_at(&mut app, sdx, sdy);
        app.settle_animations();
        render_and_audit("long-chat-returned-bottom", &mut app, vp);
        assert!(
            app.chat_feed().scroll.is_near_bottom(32.0, vp.scale),
            "clicking scroll-down button must return near bottom"
        );
        assert!(app.chat_feed().stick_to_bottom);

        // Switch to chat 2 via sidebar click -> scroll resets cleanly to chat 2 bottom.
        let row2 = app
            .sidebar()
            .layout()
            .chat_rows
            .iter()
            .find(|(id, _)| *id == chat2_id)
            .map(|(_, r)| *r)
            .expect("chat2 row in sidebar");
        let (r2x, r2y) = rect_center(row2);
        let select_actions = click_at(&mut app, r2x, r2y);
        assert!(
            select_actions.contains(&UiAction::Core(CoreCommand::SelectChat {
                chat_id: Some(chat2_id),
            }))
        );

        snap.selected_chat_id = Some(chat2_id);
        snap.messages = chat2_msgs.clone();
        app.apply_snapshot(snap.clone());
        render_and_audit("long-chat-switched-chat2", &mut app, vp);
        assert!(app.chat_feed().stick_to_bottom);
        assert!(app.chat_feed().scroll.is_near_bottom(32.0, vp.scale));

        // Scroll chat 2 up, then switch back to chat 1 -> resets to bottom on chat 1.
        let (fx2, fy2) = rect_center(app.chat_feed().layout().feed_viewport_rect);
        let _ = app.handle_event(UiInputEvent::Scroll {
            delta_x_dp: 0.0,
            delta_y_dp: -800.0,
            x_dp: fx2,
            y_dp: fy2,
        });
        app.settle_animations();
        assert!(!app.chat_feed().stick_to_bottom);

        snap.selected_chat_id = Some(chat1_id);
        snap.messages = chat1_msgs.clone();
        app.apply_snapshot(snap.clone());
        render_and_audit("long-chat-switched-back-chat1", &mut app, vp);
        assert!(app.chat_feed().stick_to_bottom);
        assert!(app.chat_feed().scroll.is_near_bottom(32.0, vp.scale));
    }
}

// ---------------------------------------------------------------------------
// 3. Multiline composer, Reply banner, Edit mode & Edit cancel geometry
// ---------------------------------------------------------------------------

#[test]
fn multiline_composer_reply_and_edit_cancel_geometry() {
    let peer_msg_id = Uuid::from_u128(0x1001);
    let own_msg_id = Uuid::from_u128(0x1003);

    for vp in standard_viewports() {
        let vp_rect = viewport_rect(vp);
        let snap = rich_chat_snapshot(false);

        let mut app = UiApp::new();
        app.apply_snapshot(snap);
        render_and_audit("composer-initial", &mut app, vp);

        let initial_composer = app.chat_feed().layout().composer_rect;
        let initial_feed = app.chat_feed().layout().feed_viewport_rect;
        assert_no_overlap(initial_feed, initial_composer, "initial feed vs composer");

        // Focus composer and enter 5 lines of Cyrillic + ZWJ emoji text via Shift+Enter.
        let (cix, ciy) = rect_center(app.chat_feed().layout().composer_input_rect);
        let _ = click_at(&mut app, cix, ciy);
        assert!(app.chat_feed().composer.is_focused());

        let lines = [
            "Первая строка: длинный кириллический ввод с эмодзи 🚀🔥",
            "Вторая строка с ZWJ-эмодзи: 👨‍👩‍👧‍👦 👩‍🚀 🏳️‍🌈 🧑‍💻",
            "Третья строка для проверки авто-роста высоты поля ввода",
            "Четвёртая строка — проверяем отсутствие наложения на список сообщений",
            "Пятая строка завершает многострочный черновик ✅",
        ];
        for (idx, line) in lines.iter().enumerate() {
            if idx > 0 {
                let _ = app.handle_event(shift_enter());
            }
            let _ = app.handle_event(UiInputEvent::Text((*line).to_string()));
        }
        assert_eq!(app.chat_feed().composer.value().matches('\n').count(), 4);

        render_and_audit("composer-multiline-5-lines", &mut app, vp);
        let multiline_composer = app.chat_feed().layout().composer_rect;
        let multiline_feed = app.chat_feed().layout().feed_viewport_rect;
        assert!(
            multiline_composer.h > initial_composer.h + 20.0,
            "multiline input must grow composer height ({} -> {})",
            initial_composer.h,
            multiline_composer.h
        );
        assert_rect_inside(multiline_composer, vp_rect, "multiline composer");
        assert_no_overlap(
            multiline_feed,
            multiline_composer,
            "multiline feed vs composer",
        );

        // Enable Reply banner on peer message while multiline draft is present.
        let peer_row = app
            .chat_feed()
            .layout()
            .message_rows
            .iter()
            .find(|(id, _)| *id == peer_msg_id)
            .map(|(_, r)| *r)
            .expect("peer message row");
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: peer_row.x + 40.0,
            y_dp: peer_row.y + peer_row.h * 0.5,
        });
        let _ = render_once(&mut app, vp);

        let reply_btn = app
            .chat_feed()
            .layout()
            .hover_actions
            .iter()
            .find(|h| h.message_id == peer_msg_id && h.kind == HoverActionKind::Reply)
            .map(|h| h.rect)
            .expect("Reply hover action");
        let (rbx, rby) = rect_center(reply_btn);
        let _ = click_at(&mut app, rbx, rby);
        assert_eq!(app.chat_feed().reply_to, Some(peer_msg_id));

        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: cix,
            y_dp: ciy,
        });
        render_and_audit("composer-multiline-with-reply-banner", &mut app, vp);
        let reply_composer = app.chat_feed().layout().composer_rect;
        let reply_feed = app.chat_feed().layout().feed_viewport_rect;
        assert!(
            reply_composer.h > multiline_composer.h,
            "reply banner must add height to composer area"
        );
        assert_rect_inside(reply_composer, vp_rect, "reply composer");
        assert_no_overlap(reply_feed, reply_composer, "reply feed vs composer");
        assert!(app.chat_feed().layout().banner_close_rect.is_some());

        // Switch to Edit mode on own message.
        let own_row = app
            .chat_feed()
            .layout()
            .message_rows
            .iter()
            .find(|(id, _)| *id == own_msg_id)
            .map(|(_, r)| *r)
            .expect("own message row");
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: own_row.x + 40.0,
            y_dp: own_row.y + own_row.h * 0.5,
        });
        let _ = render_once(&mut app, vp);

        let edit_btn = app
            .chat_feed()
            .layout()
            .hover_actions
            .iter()
            .find(|h| h.message_id == own_msg_id && h.kind == HoverActionKind::Edit)
            .map(|h| h.rect)
            .expect("Edit hover action");
        let (ebx, eby) = rect_center(edit_btn);
        let _ = click_at(&mut app, ebx, eby);
        assert_eq!(app.chat_feed().editing_message_id, Some(own_msg_id));
        assert!(app.chat_feed().reply_to.is_none());

        let _ = app.handle_event(shift_enter());
        let _ = app.handle_event(UiInputEvent::Text("Дополнение к правке ✏️".to_string()));
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: cix,
            y_dp: ciy,
        });
        render_and_audit("composer-edit-mode", &mut app, vp);
        let edit_composer = app.chat_feed().layout().composer_rect;
        let edit_feed = app.chat_feed().layout().feed_viewport_rect;
        assert_rect_inside(edit_composer, vp_rect, "edit composer");
        assert_no_overlap(edit_feed, edit_composer, "edit feed vs composer");

        // Cancel Edit mode via banner close button and verify clean restoration.
        let close_rect = app
            .chat_feed()
            .layout()
            .banner_close_rect
            .expect("edit banner close rect");
        let (clx, cly) = rect_center(close_rect);
        let _ = click_at(&mut app, clx, cly);
        assert!(app.chat_feed().editing_message_id.is_none());

        render_and_audit("composer-after-edit-cancel", &mut app, vp);
        assert!(app.chat_feed().layout().banner_close_rect.is_none());
        assert_no_overlap(
            app.chat_feed().layout().feed_viewport_rect,
            app.chat_feed().layout().composer_rect,
            "post-cancel feed vs composer",
        );
    }
}

// ---------------------------------------------------------------------------
// 4. Modals & overlays: Settings tabs, Search/CreateGroup, Confirm, Picker
// ---------------------------------------------------------------------------

#[test]
fn modals_and_overlays_viewport_and_draw_list_audit() {
    let peer1_id = Uuid::from_u128(0x02);

    for vp in standard_viewports() {
        let vp_rect = viewport_rect(vp);
        let snap = rich_chat_snapshot(false);

        let mut app = UiApp::new();
        app.apply_snapshot(snap.clone());
        render_and_audit("modals-base-chat", &mut app, vp);

        // 4a. Settings modal across all tabs (Profile, AudioVideo, Hotkeys,
        // NotificationsTray, Admin, Metrics).
        let _ = app
            .settings_modal_mut()
            .open_on_tab(SettingsTab::Profile, &snap);
        app.settle_animations();
        render_and_audit("modal-settings-profile", &mut app, vp);
        assert_rect_inside(
            app.settings_modal().layout().card_rect,
            vp_rect,
            "settings card (Profile)",
        );

        let tabs = [
            (SettingsTab::AudioVideo, "modal-settings-audio-video"),
            (SettingsTab::Hotkeys, "modal-settings-hotkeys"),
            (
                SettingsTab::NotificationsTray,
                "modal-settings-notifications-tray",
            ),
            (SettingsTab::Admin, "modal-settings-admin"),
            (SettingsTab::Metrics, "modal-settings-metrics"),
        ];
        for (tab, screen_name) in tabs {
            let tab_rect = app
                .settings_modal()
                .layout()
                .nav_tabs
                .iter()
                .find(|(t, _)| *t == tab)
                .map(|(_, r)| *r)
                .expect("settings nav tab rect");
            let (tx, ty) = rect_center(tab_rect);
            let _ = click_at(&mut app, tx, ty);
            assert_eq!(app.settings_modal().active_tab(), tab);
            render_and_audit(screen_name, &mut app, vp);
            let layout = app.settings_modal().layout().clone();
            assert_rect_inside(layout.card_rect, vp_rect, screen_name);
            assert_rect_inside(layout.close_rect, layout.card_rect, "settings close rect");
        }

        let (scx, scy) = rect_center(app.settings_modal().layout().close_rect);
        let _ = click_at(&mut app, scx, scy);
        app.settle_animations();
        assert!(!app.settings_modal().is_visible());

        // 4b. Search modal & CreateGroup modal.
        app.members_search_mut().open_search();
        assert_eq!(app.members_search().modal, ActiveModal::Search);
        render_and_audit("modal-search-empty", &mut app, vp);
        assert_rect_inside(
            app.members_search().modal_layout().card_rect,
            vp_rect,
            "search modal card",
        );
        let _ = app.handle_event(UiInputEvent::Text("кириллиц".to_string()));
        render_and_audit("modal-search-filtered", &mut app, vp);
        let _ = app.handle_event(key_down(KeyCode::Escape));
        assert_eq!(app.members_search().modal, ActiveModal::None);

        app.members_search_mut().open_create_group();
        assert_eq!(app.members_search().modal, ActiveModal::CreateGroup);
        render_and_audit("modal-create-group", &mut app, vp);
        assert_rect_inside(
            app.members_search().modal_layout().card_rect,
            vp_rect,
            "create-group modal card",
        );
        let _ = app.handle_event(key_down(KeyCode::Escape));
        assert_eq!(app.members_search().modal, ActiveModal::None);

        // 4c. Confirmation modal (kick member from right members panel).
        render_and_audit("modals-before-confirm", &mut app, vp);
        let kick_rect = app
            .members_search()
            .panel_layout()
            .member_actions
            .iter()
            .find(|(act, _)| *act == MemberRowAction::Kick(peer1_id))
            .map(|(_, r)| *r)
            .expect("Kick action button for peer1 in members panel");
        let (kx, ky) = rect_center(kick_rect);
        let _ = click_at(&mut app, kx, ky);
        assert!(app.members_search().pending_member_removal().is_some());

        render_and_audit("modal-confirm-kick", &mut app, vp);
        let confirm_layout = app.members_search().confirm_modal_layout().clone();
        assert_rect_inside(confirm_layout.card_rect, vp_rect, "confirm modal card");
        assert_rect_inside(
            confirm_layout.cancel_rect,
            confirm_layout.card_rect,
            "confirm cancel button",
        );
        assert_rect_inside(
            confirm_layout.confirm_rect,
            confirm_layout.card_rect,
            "confirm submit button",
        );
        assert_no_overlap(
            confirm_layout.cancel_rect,
            confirm_layout.confirm_rect,
            "confirm cancel vs submit",
        );

        let (cx, cy) = rect_center(confirm_layout.cancel_rect);
        let _ = click_at(&mut app, cx, cy);
        assert!(app.members_search().pending_member_removal().is_none());

        // 4d. Emoji & GIF picker overlay.
        let emoji_btn = app.chat_feed().layout().emoji_btn_rect;
        let (ex, ey) = rect_center(emoji_btn);
        let _ = click_at(&mut app, ex, ey);
        assert!(app.chat_feed().emoji_picker.is_some());
        render_and_audit("overlay-emoji-picker", &mut app, vp);
        let emoji_card = app
            .chat_feed()
            .picker
            .layout
            .card_rect
            .expect("emoji picker card_rect");
        assert_rect_inside(emoji_card, vp_rect, "emoji picker card");

        let gifs_tab = app
            .chat_feed()
            .picker
            .layout
            .tab_gifs_rect
            .expect("picker GIF tab rect");
        let (gx, gy) = rect_center(gifs_tab);
        let _ = click_at(&mut app, gx, gy);
        assert_eq!(app.chat_feed().picker.active_tab, PickerTab::Gifs);
        render_and_audit("overlay-gif-picker", &mut app, vp);
        let gif_card = app
            .chat_feed()
            .picker
            .layout
            .card_rect
            .expect("gif picker card_rect");
        assert_rect_inside(gif_card, vp_rect, "gif picker card");

        let _ = app.handle_event(key_down(KeyCode::Escape));
        assert!(app.chat_feed().emoji_picker.is_none());
    }
}

// ---------------------------------------------------------------------------
// 5. Dynamic window resize: 2560x1440 -> 800x600 -> 480x360 -> 2560x1440
// ---------------------------------------------------------------------------

#[test]
fn dynamic_window_resize_sequence_extreme_narrow_and_recovery() {
    let peer1_id = Uuid::from_u128(0x02);
    let snap = rich_chat_snapshot(true);

    let mut app = UiApp::new();
    app.apply_snapshot(snap);
    app.update_video_frame(UiVideoFrame {
        slot: VideoSlot::Remote(peer1_id),
        version: 1,
        width: 16,
        height: 9,
        premul_rgba: Arc::from(vec![130u8; 16 * 9 * 4]),
        yuv_i420: None,
        rotation_deg: 0,
        mirror: false,
    });

    // Shared TextSystem & IconRasterizer across resize sequence (real desktop lifecycle).
    let mut ts = make_text_system();
    let mut icons = IconRasterizer::new(1.333);

    let resize_steps = [
        ("resize-start-qhd", Viewport::new(2560, 1440, 1.333), true),
        ("resize-hd", Viewport::new(1280, 720, 1.0), true),
        (
            "resize-compact-800x600",
            Viewport::new(800, 600, 1.0),
            false,
        ),
        ("resize-narrow-480x360", Viewport::new(480, 360, 1.0), false),
        ("resize-back-800x600", Viewport::new(800, 600, 1.0), false),
        ("resize-recover-qhd", Viewport::new(2560, 1440, 1.333), true),
    ];

    for (label, vp, full_audit) in resize_steps {
        let mut list = DrawList::new();
        app.render(&mut list, &mut ts, &mut icons, vp);
        assert!(
            !list.quads().is_empty(),
            "{label}: DrawList must not be empty"
        );

        if full_audit {
            let floating: Vec<Rect> = app
                .chat_feed()
                .layout()
                .scroll_down_btn_rect
                .into_iter()
                .collect();
            let mut violations = Vec::new();
            audit_draw_list(label, vp, &list, &floating, &mut violations);
            assert!(
                violations.is_empty(),
                "{label} full layout audit failed:\n{}",
                violations
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        } else {
            assert_numerics_clean(label, vp, &list);
        }

        let sidebar_rect = app.sidebar().layout().panel_rect;
        let feed_area = app.chat_feed().layout().area_rect;
        let composer_rect = app.chat_feed().layout().composer_rect;
        assert!(
            sidebar_rect.w > 0.0 && sidebar_rect.h > 0.0,
            "{label}: sidebar must stay positive-sized, got {sidebar_rect:?}"
        );
        assert!(
            feed_area.w > 0.0 && feed_area.h > 0.0,
            "{label}: chat feed area must stay positive-sized, got {feed_area:?}"
        );
        assert!(
            composer_rect.w > 0.0 && composer_rect.h > 0.0,
            "{label}: composer must stay positive-sized, got {composer_rect:?}"
        );
        assert_no_overlap(sidebar_rect, feed_area, label);

        if vp.width_dp() < 900.0 {
            assert!(
                app.members_search().panel_layout().panel_rect.w <= 0.0,
                "{label}: members panel must auto-hide below 900 dp"
            );
        } else {
            let members_rect = app.members_search().panel_layout().panel_rect;
            assert_rect_inside(members_rect, viewport_rect(vp), label);
            assert_no_overlap(feed_area, members_rect, label);
        }
    }
}
