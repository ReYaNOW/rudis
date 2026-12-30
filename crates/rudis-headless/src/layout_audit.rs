//! Pure-CPU layout, text-overflow, button-fit, lightbox-geometry, and animation
//! audit over [`UiApp::render`], [`DrawList`], and [`TextSystem`].
//!
//! Runs without EGL or OpenGL so it executes quickly and deterministically on
//! every platform and CI runner.

use rudis_core::ui_contract::UpdateUiState;
use rudis_draw::{DrawCmd, DrawList, IRect, QuadKind, Rect, TextureIds, palette};
use rudis_text::{
    BitmapEmojiRaster, IconRasterizer, Paragraph, SystemFallbackFonts, TextStyle, TextSystem, Wrap,
};
use rudis_ui::{SettingsTab, UiApp, UpdateModalButtonKind, Viewport, safe_scale, snap_rect};

/// Single layout, overflow, or geometry violation discovered by the auditor.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditViolation {
    pub screen: String,
    pub resolution: String,
    pub category: &'static str,
    pub label: String,
    pub detail: String,
}

impl std::fmt::Display for AuditViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "[{} @ {}] {} ({}): {}",
            self.screen, self.resolution, self.category, self.label, self.detail
        )
    }
}

/// Expected button metadata checked against its rendered hit-box and `DrawList`.
#[derive(Clone, Copy, Debug)]
pub struct ButtonCheck<'a> {
    pub label: &'a str,
    pub rect: Rect,
    pub has_icon: bool,
    pub is_primary: bool,
}

/// Expected lightbox card and controls checked against `DrawList::quads()`.
#[derive(Clone, Copy, Debug)]
pub struct LightboxCheck {
    pub card_rect: Rect,
    pub save_rect: Rect,
    pub close_rect: Rect,
    pub expected_aspect: f32,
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

    fn can_merge(&self, r: Rect, scale: f32) -> bool {
        let r_mid_y = r.y + r.h * 0.5;
        let same_line = (r_mid_y - self.mid_y()).abs() <= 12.0 * scale;
        let near_x = r.x >= self.left - 8.0 * scale && r.x <= self.right + 40.0 * scale;
        same_line && near_x
    }

    fn extend(&mut self, r: Rect) {
        self.left = self.left.min(r.x);
        self.top = self.top.min(r.y);
        self.right = self.right.max(r.right());
        self.bottom = self.bottom.max(r.bottom());
    }
}

fn format_resolution(viewport: Viewport) -> String {
    format!(
        "{}x{}@{:.3}",
        viewport.width_px, viewport.height_px, viewport.scale
    )
}

fn check_glyph_run(
    screen: &str,
    res: &str,
    viewport: Viewport,
    active_clip: Option<IRect>,
    containers: &[Rect],
    run: GlyphRun,
    violations: &mut Vec<AuditViolation>,
) {
    let vw_px = viewport.width_px as f32;
    let vh_px = viewport.height_px as f32;
    let tol = 1.5;

    if active_clip.is_none() {
        if run.left < -tol || run.top < -tol || run.right > vw_px + tol || run.bottom > vh_px + tol
        {
            violations.push(AuditViolation {
                screen: screen.to_string(),
                resolution: res.to_string(),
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
        if let Some(container) = containers.iter().rev().find(|c| {
            start_x >= c.x
                && start_x <= c.right()
                && mid_y >= c.y
                && mid_y <= c.bottom()
                && run.top >= c.y - 4.0
                && run.bottom <= c.bottom() + 4.0
        }) && (run.right > container.right() + tol || run.left < container.x - tol)
        {
            violations.push(AuditViolation {
                screen: screen.to_string(),
                resolution: res.to_string(),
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
}

/// Audits every recorded command and glyph quad in `list` for viewport and
/// enclosing-container overflow.
pub fn audit_draw_list(
    screen: &str,
    viewport: Viewport,
    list: &DrawList,
    violations: &mut Vec<AuditViolation>,
) {
    let res = format_resolution(viewport);
    let s = safe_scale(viewport.scale);
    let vw_px = viewport.width_px as f32;
    let vh_px = viewport.height_px as f32;
    let quads = list.quads();

    let mut active_clip: Option<IRect> = None;
    let mut containers: Vec<Rect> = Vec::new();
    let mut current_run: Option<GlyphRun> = None;

    for cmd in list.cmds() {
        match *cmd {
            DrawCmd::Clip(clip) => {
                if let Some(run) = current_run.take() {
                    check_glyph_run(
                        screen,
                        &res,
                        viewport,
                        active_clip,
                        &containers,
                        run,
                        violations,
                    );
                }
                if let Some(c) = clip
                    && (c.x < 0
                        || c.y < 0
                        || c.x + c.w > viewport.width_px as i32 + 1
                        || c.y + c.h > viewport.height_px as i32 + 1)
                {
                    violations.push(AuditViolation {
                        screen: screen.to_string(),
                        resolution: res.clone(),
                        category: "viewport-overflow",
                        label: "clip-rect".to_string(),
                        detail: format!(
                            "clip [{}, {}, {}, {}] exceeds viewport {}x{}",
                            c.x, c.y, c.w, c.h, viewport.width_px, viewport.height_px
                        ),
                    });
                }
                active_clip = clip;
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
                                    check_glyph_run(
                                        screen,
                                        &res,
                                        viewport,
                                        active_clip,
                                        &containers,
                                        finished,
                                        violations,
                                    );
                                }
                            } else {
                                current_run = Some(GlyphRun::new(r));
                            }
                        }
                        QuadKind::Solid | QuadKind::Rounded | QuadKind::Gradient => {
                            if let Some(run) = current_run.take() {
                                check_glyph_run(
                                    screen,
                                    &res,
                                    viewport,
                                    active_clip,
                                    &containers,
                                    run,
                                    violations,
                                );
                            }
                            let is_filled = quad.params[5] == 0.0;
                            let is_visible = quad.color[3] > 0.0 || quad.color2[3] > 0.0;
                            let is_full_backdrop = r.w >= vw_px - 4.0 && r.h >= vh_px - 4.0;
                            if is_filled
                                && is_visible
                                && !is_full_backdrop
                                && r.w >= 48.0 * s
                                && r.h >= 20.0 * s
                            {
                                containers.push(r);
                            }
                        }
                        QuadKind::Image => {
                            if let Some(run) = current_run.take() {
                                check_glyph_run(
                                    screen,
                                    &res,
                                    viewport,
                                    active_clip,
                                    &containers,
                                    run,
                                    violations,
                                );
                            }
                        }
                    }
                }
            }
            DrawCmd::UploadTexture(_) | DrawCmd::FreeTexture(_) => {}
        }
    }

    if let Some(run) = current_run.take() {
        check_glyph_run(
            screen,
            &res,
            viewport,
            active_clip,
            &containers,
            run,
            violations,
        );
    }
}

/// Verifies that every key button in `buttons` fits its label on a single line
/// without truncation (`…`) and that its rendered glyphs remain inside the
/// button bounds.
pub fn audit_buttons(
    screen: &str,
    viewport: Viewport,
    list: &DrawList,
    ts: &mut TextSystem,
    buttons: &[ButtonCheck<'_>],
    violations: &mut Vec<AuditViolation>,
) {
    let res = format_resolution(viewport);
    let s = safe_scale(viewport.scale);
    let vw_dp = viewport.width_dp();
    let vh_dp = viewport.height_dp();

    for btn in buttons {
        let snapped = snap_rect(btn.rect, s);
        if snapped.w <= 0.0 || snapped.h <= 0.0 {
            violations.push(AuditViolation {
                screen: screen.to_string(),
                resolution: res.clone(),
                category: "button-overflow",
                label: btn.label.to_string(),
                detail: format!("button has empty rect {snapped:?}"),
            });
            continue;
        }
        if snapped.x < -1.5
            || snapped.y < -1.5
            || snapped.right() > vw_dp + 1.5
            || snapped.bottom() > vh_dp + 1.5
        {
            violations.push(AuditViolation {
                screen: screen.to_string(),
                resolution: res.clone(),
                category: "viewport-overflow",
                label: btn.label.to_string(),
                detail: format!(
                    "button rect [{:.1}, {:.1}, {:.1}, {:.1}] dp outside viewport {:.1}x{:.1} dp",
                    snapped.x, snapped.y, snapped.w, snapped.h, vw_dp, vh_dp
                ),
            });
        }

        if btn.label.is_empty() {
            continue;
        }

        let pad_x = 8.0;
        let icon_size = if btn.has_icon { 16.0 } else { 0.0 };
        let icon_gap = if btn.has_icon { 8.0 } else { 0.0 };
        let inner_w = (snapped.w - pad_x * 2.0).max(0.0);
        let avail_text_w = (inner_w - icon_size - icon_gap).max(1.0);

        let base_style = if btn.is_primary {
            TextStyle::sans_bold(14.0, palette::TEXT)
        } else {
            TextStyle::sans(14.0, palette::TEXT)
        };

        let mut natural = Paragraph::new(Wrap::Words);
        natural.push(btn.label, base_style);
        natural.layout(ts, 10_000.0, s);
        let natural_w_dp = natural.max_line_width_px() / s;

        let mut fitted = Paragraph::new(Wrap::Words);
        fitted.push(btn.label, base_style.ellipsis());
        fitted.layout(ts, avail_text_w, s);

        if fitted.lines().len() != 1 {
            violations.push(AuditViolation {
                screen: screen.to_string(),
                resolution: res.clone(),
                category: "button-overflow",
                label: btn.label.to_string(),
                detail: format!(
                    "expected 1 line, got {} lines (avail_text_w={:.1} dp, btn_w={:.1} dp)",
                    fitted.lines().len(),
                    avail_text_w,
                    snapped.w
                ),
            });
        }

        if natural_w_dp > avail_text_w + 1.0 {
            violations.push(AuditViolation {
                screen: screen.to_string(),
                resolution: res.clone(),
                category: "button-overflow",
                label: btn.label.to_string(),
                detail: format!(
                    "label truncated/overflows button: natural={:.1} dp > avail={:.1} dp (btn={:.1}x{:.1} dp)",
                    natural_w_dp, avail_text_w, snapped.w, snapped.h
                ),
            });
        }

        let btn_px = snapped.scaled(s).snapped();
        let clip_belongs_to_button = |clip: IRect| -> bool {
            clip.w > 0
                && clip.h > 0
                && (clip.x as f32) >= btn_px.x - 2.0
                && (clip.y as f32) >= btn_px.y - 2.0
                && ((clip.x + clip.w) as f32) <= btn_px.right() + 2.0
                && ((clip.y + clip.h) as f32) <= btn_px.bottom() + 2.0
        };

        let quads = list.quads();
        let mut in_matching_clip = false;
        let mut epoch_glyphs: Vec<Rect> = Vec::new();
        let mut latest_glyphs: Vec<Rect> = Vec::new();

        for cmd in list.cmds() {
            match *cmd {
                DrawCmd::Clip(clip) => {
                    if in_matching_clip && !epoch_glyphs.is_empty() {
                        std::mem::swap(&mut latest_glyphs, &mut epoch_glyphs);
                        epoch_glyphs.clear();
                    }
                    in_matching_clip = clip.is_some_and(clip_belongs_to_button);
                    if in_matching_clip {
                        epoch_glyphs.clear();
                    }
                }
                DrawCmd::Quads { start, end } if in_matching_clip => {
                    let slice_start = (start as usize).min(quads.len());
                    let slice_end = (end as usize).min(quads.len());
                    for quad in &quads[slice_start..slice_end] {
                        if quad.kind() == QuadKind::Glyph {
                            epoch_glyphs.push(Rect::new(
                                quad.rect[0],
                                quad.rect[1],
                                quad.rect[2],
                                quad.rect[3],
                            ));
                        }
                    }
                }
                DrawCmd::Quads { .. } | DrawCmd::UploadTexture(_) | DrawCmd::FreeTexture(_) => {}
            }
        }
        if in_matching_clip && !epoch_glyphs.is_empty() {
            latest_glyphs = epoch_glyphs;
        }

        if latest_glyphs.is_empty() {
            violations.push(AuditViolation {
                screen: screen.to_string(),
                resolution: res.clone(),
                category: "button-overflow",
                label: btn.label.to_string(),
                detail: format!(
                    "no glyph quads rendered inside button rect [{:.1}, {:.1}, {:.1}, {:.1}] px",
                    btn_px.x, btn_px.y, btn_px.w, btn_px.h
                ),
            });
        } else {
            for g in latest_glyphs {
                if g.x < btn_px.x - 1.5 || g.right() > btn_px.right() + 1.5 {
                    violations.push(AuditViolation {
                        screen: screen.to_string(),
                        resolution: res.clone(),
                        category: "button-overflow",
                        label: btn.label.to_string(),
                        detail: format!(
                            "glyph x=[{:.1}..{:.1}] px overflows button x=[{:.1}..{:.1}] px",
                            g.x,
                            g.right(),
                            btn_px.x,
                            btn_px.right()
                        ),
                    });
                }
            }
        }
    }
}

/// Verifies lightbox controls («Скачать» + `×`) and that the rendered lightbox
/// `QuadKind::Image` fits inside the card while preserving aspect ratio within 3%.
pub fn audit_lightbox(
    screen: &str,
    viewport: Viewport,
    list: &DrawList,
    check: LightboxCheck,
    violations: &mut Vec<AuditViolation>,
) {
    let res = format_resolution(viewport);
    let s = safe_scale(viewport.scale);
    let card = snap_rect(check.card_rect, s);
    let save = snap_rect(check.save_rect, s);
    let close = snap_rect(check.close_rect, s);

    for (name, r) in [("Скачать", save), ("×", close)] {
        if r.x < card.x - 1.5
            || r.y < card.y - 1.5
            || r.right() > card.right() + 1.5
            || r.bottom() > card.bottom() + 1.5
        {
            violations.push(AuditViolation {
                screen: screen.to_string(),
                resolution: res.clone(),
                category: "lightbox-geometry",
                label: name.to_string(),
                detail: format!("control {r:?} lies outside lightbox card {card:?}"),
            });
        }
    }
    if save.right() > close.x + 0.5 {
        violations.push(AuditViolation {
            screen: screen.to_string(),
            resolution: res.clone(),
            category: "lightbox-geometry",
            label: "Скачать/×".to_string(),
            detail: format!(
                "save button right ({:.1}) overlaps close button left ({:.1})",
                save.right(),
                close.x
            ),
        });
    }

    let Some(img_quad) = list
        .quads()
        .iter()
        .rev()
        .find(|q| q.kind() == QuadKind::Image)
    else {
        violations.push(AuditViolation {
            screen: screen.to_string(),
            resolution: res,
            category: "lightbox-geometry",
            label: "lightbox-image".to_string(),
            detail: "no QuadKind::Image found in DrawList".to_string(),
        });
        return;
    };

    let card_px = card.scaled(s).snapped();
    let ix = img_quad.rect[0];
    let iy = img_quad.rect[1];
    let iw = img_quad.rect[2];
    let ih = img_quad.rect[3];

    if ix < card_px.x - 1.5
        || iy < card_px.y - 1.5
        || ix + iw > card_px.right() + 1.5
        || iy + ih > card_px.bottom() + 1.5
    {
        violations.push(AuditViolation {
            screen: screen.to_string(),
            resolution: res.clone(),
            category: "lightbox-geometry",
            label: "lightbox-image".to_string(),
            detail: format!(
                "image [{:.1}, {:.1}, {:.1}, {:.1}] px exceeds lightbox card [{:.1}, {:.1}, {:.1}, {:.1}] px",
                ix, iy, iw, ih, card_px.x, card_px.y, card_px.w, card_px.h
            ),
        });
    }

    if iw <= 0.0 || ih <= 0.0 {
        violations.push(AuditViolation {
            screen: screen.to_string(),
            resolution: res,
            category: "lightbox-geometry",
            label: "lightbox-image".to_string(),
            detail: format!("image quad has non-positive dimensions {iw:.1}x{ih:.1} px"),
        });
        return;
    }

    let actual_aspect = iw / ih;
    let rel_err = (actual_aspect - check.expected_aspect).abs() / check.expected_aspect;
    if rel_err > 0.03 {
        violations.push(AuditViolation {
            screen: screen.to_string(),
            resolution: res,
            category: "lightbox-geometry",
            label: "lightbox-aspect".to_string(),
            detail: format!(
                "image aspect {:.4} ({:.1}x{:.1} px) differs from expected {:.4} by {:.2}% (>3%)",
                actual_aspect,
                iw,
                ih,
                check.expected_aspect,
                rel_err * 100.0
            ),
        });
    }
}

fn push_opt_btn<'a>(
    out: &mut Vec<ButtonCheck<'a>>,
    rect: Option<Rect>,
    label: &'a str,
    has_icon: bool,
    is_primary: bool,
) {
    if let Some(r) = rect {
        out.push(ButtonCheck {
            label,
            rect: r,
            has_icon,
            is_primary,
        });
    }
}

struct AuditCtx<'a> {
    ts: &'a mut TextSystem,
    icons: &'a mut IconRasterizer,
    list: &'a mut DrawList,
    violations: &'a mut Vec<AuditViolation>,
}

fn render_and_audit(
    screen: &str,
    vp: Viewport,
    app: &mut UiApp,
    ctx: &mut AuditCtx<'_>,
    buttons_fn: impl FnOnce(&UiApp) -> Vec<ButtonCheck<'static>>,
) {
    app.render(ctx.list, ctx.ts, ctx.icons, vp);
    audit_draw_list(screen, vp, ctx.list, ctx.violations);
    let buttons = buttons_fn(app);
    audit_buttons(screen, vp, ctx.list, ctx.ts, &buttons, ctx.violations);
}

fn audit_settings_animation(vp: Viewport, ctx: &mut AuditCtx<'_>) {
    let res = format_resolution(vp);
    let mut app = crate::scene_chat_filled();
    let snap = app.snapshot().clone();
    // Establish app.viewport before starting and ticking the animation.
    app.render(ctx.list, ctx.ts, ctx.icons, vp);
    let _ = app
        .settings_modal_mut()
        .open_on_tab_animated(SettingsTab::AudioVideo, &snap, vp);
    if !app.has_active_animations() {
        ctx.violations.push(AuditViolation {
            screen: "settings-animation".to_string(),
            resolution: res,
            category: "animation",
            label: "open_on_tab_animated".to_string(),
            detail: "expected has_active_animations() == true right after open_on_tab_animated"
                .to_string(),
        });
        return;
    }

    let mut converged = false;
    for _ in 0..120 {
        if !app.tick_animations(1.0 / 60.0) {
            converged = true;
            break;
        }
    }
    if !converged || app.has_active_animations() {
        ctx.violations.push(AuditViolation {
            screen: "settings-animation".to_string(),
            resolution: res,
            category: "animation",
            label: "tick_animations".to_string(),
            detail: "settings animation did not converge within 2.0s (120 frames at 60Hz)"
                .to_string(),
        });
    }
}

/// Runs the centralized CPU layout, overflow, button-fit, lightbox-geometry, and
/// animation audit across both QHD (`2560x1440 @ 1.333`) and compact (`1280x720 @ 1.0`)
/// viewports for all Rudis UI screens.
pub fn run_all_screen_audits() -> Vec<AuditViolation> {
    let viewports = [
        Viewport::new(2560, 1440, 1.333),
        Viewport::new(1280, 720, 1.0),
    ];
    let mut violations = Vec::new();

    for vp in viewports {
        let mut ts = TextSystem::new(
            Box::new(SystemFallbackFonts::headless()),
            Box::new(BitmapEmojiRaster::bundled_only()),
            TextureIds::new(),
        );
        let mut icons = IconRasterizer::new(vp.scale);
        let mut list = DrawList::new();
        let mut ctx = AuditCtx {
            ts: &mut ts,
            icons: &mut icons,
            list: &mut list,
            violations: &mut violations,
        };

        // 1. Auth screen: Login, Register, Guest
        let mut auth_login = crate::scene_auth_login();
        render_and_audit("auth-login", vp, &mut auth_login, &mut ctx, |app| {
            vec![ButtonCheck {
                label: "Войти",
                rect: app.auth_screen().layout().submit_button_rect,
                has_icon: false,
                is_primary: true,
            }]
        });

        let mut auth_register = crate::scene_auth_register();
        render_and_audit("auth-register", vp, &mut auth_register, &mut ctx, |app| {
            vec![ButtonCheck {
                label: "Создать аккаунт",
                rect: app.auth_screen().layout().submit_button_rect,
                has_icon: false,
                is_primary: true,
            }]
        });

        let mut auth_guest = crate::scene_auth_guest();
        render_and_audit("auth-guest", vp, &mut auth_guest, &mut ctx, |app| {
            vec![ButtonCheck {
                label: "Войти в сервер",
                rect: app.auth_screen().layout().submit_button_rect,
                has_icon: false,
                is_primary: true,
            }]
        });

        // 2. Main chat: empty and filled (with file, image, reply banner, muted/deafened, members panel)
        let mut chat_empty = crate::scene_chat_empty();
        render_and_audit("chat-empty", vp, &mut chat_empty, &mut ctx, |app| {
            let mut btns = Vec::new();
            let l = app.chat_feed().layout();
            push_opt_btn(&mut btns, l.empty_new_dm_rect, "Новый диалог", true, true);
            push_opt_btn(
                &mut btns,
                l.empty_new_group_rect,
                "Новая группа",
                true,
                false,
            );
            btns
        });

        let mut chat_filled = crate::scene_chat_muted_deafened();
        render_and_audit(
            "chat-filled-reply-muted",
            vp,
            &mut chat_filled,
            &mut ctx,
            |app| {
                vec![ButtonCheck {
                    label: "Отправить",
                    rect: app.chat_feed().layout().send_btn_rect,
                    has_icon: true,
                    is_primary: true,
                }]
            },
        );

        // 3. Open image lightbox (1600x900 16:9 image, Скачать, ×)
        let mut lightbox = crate::scene_chat_lightbox();
        lightbox.render(ctx.list, ctx.ts, ctx.icons, vp);
        audit_draw_list("chat-lightbox-16x9", vp, ctx.list, ctx.violations);
        {
            let l = lightbox.chat_feed().layout();
            if let (Some(card_rect), Some(save_rect), Some(close_rect)) =
                (l.viewer_card_rect, l.viewer_save_rect, l.viewer_close_rect)
            {
                let save_btn = [ButtonCheck {
                    label: "Скачать",
                    rect: save_rect,
                    has_icon: true,
                    is_primary: false,
                }];
                audit_buttons(
                    "chat-lightbox-16x9",
                    vp,
                    ctx.list,
                    ctx.ts,
                    &save_btn,
                    ctx.violations,
                );
                audit_lightbox(
                    "chat-lightbox-16x9",
                    vp,
                    ctx.list,
                    LightboxCheck {
                        card_rect,
                        save_rect,
                        close_rect,
                        expected_aspect: 1600.0 / 900.0,
                    },
                    ctx.violations,
                );
            } else {
                ctx.violations.push(AuditViolation {
                    screen: "chat-lightbox-16x9".to_string(),
                    resolution: format_resolution(vp),
                    category: "lightbox-geometry",
                    label: "viewer-layout".to_string(),
                    detail: "lightbox card/save/close rects were not recorded".to_string(),
                });
            }
        }

        // 4. Settings modal: all tabs (Profile, AudioVideo, AudioVideo active tests, Notifications, Admin with 48-char invite)
        let mut settings_profile = crate::scene_settings_profile();
        render_and_audit(
            "settings-profile",
            vp,
            &mut settings_profile,
            &mut ctx,
            |app| {
                let mut btns = Vec::new();
                let l = app.settings_modal().layout();
                push_opt_btn(&mut btns, l.profile_save_rect, "Сохранить", true, true);
                push_opt_btn(
                    &mut btns,
                    l.profile_logout_rect,
                    "Выйти из аккаунта",
                    false,
                    false,
                );
                btns
            },
        );

        let mut settings_audio = crate::scene_settings_audio_video();
        render_and_audit("settings-audio", vp, &mut settings_audio, &mut ctx, |app| {
            let mut btns = Vec::new();
            let l = app.settings_modal().layout();
            push_opt_btn(
                &mut btns,
                l.mic_test_rect,
                "Проверить микрофон",
                true,
                false,
            );
            push_opt_btn(
                &mut btns,
                l.camera_preview_rect,
                "Проверить камеру",
                true,
                false,
            );
            push_opt_btn(
                &mut btns,
                l.vad_mode_rect,
                "Активация по голосу (VAD)",
                false,
                true,
            );
            push_opt_btn(
                &mut btns,
                l.ptt_mode_rect,
                "Push-to-Talk (в фокусе)",
                false,
                false,
            );
            btns
        });

        let mut settings_audio_active = crate::scene_settings_audio_video();
        {
            let mut snap = settings_audio_active.snapshot().clone();
            snap.mic_test_active = true;
            snap.camera_preview_active = true;
            settings_audio_active.apply_snapshot(snap.clone());
            let _ = settings_audio_active
                .settings_modal_mut()
                .open_on_tab(SettingsTab::AudioVideo, &snap);
        }
        render_and_audit(
            "settings-audio-active-tests",
            vp,
            &mut settings_audio_active,
            &mut ctx,
            |app| {
                let mut btns = Vec::new();
                let l = app.settings_modal().layout();
                push_opt_btn(&mut btns, l.mic_test_rect, "Остановить тест", true, false);
                push_opt_btn(
                    &mut btns,
                    l.camera_preview_rect,
                    "Остановить превью",
                    true,
                    false,
                );
                btns
            },
        );

        let mut settings_notifications = crate::scene_settings_notifications();
        render_and_audit(
            "settings-notifications",
            vp,
            &mut settings_notifications,
            &mut ctx,
            |_| Vec::new(),
        );

        let mut settings_admin = crate::scene_settings_admin_long_invite();
        render_and_audit(
            "settings-admin-long-invite",
            vp,
            &mut settings_admin,
            &mut ctx,
            |app| {
                let mut btns = Vec::new();
                let l = app.settings_modal().layout();
                push_opt_btn(
                    &mut btns,
                    l.admin_copy_static_rect,
                    "Копировать",
                    true,
                    true,
                );
                push_opt_btn(
                    &mut btns,
                    l.admin_rotate_static_rect,
                    "Перевыпустить",
                    false,
                    false,
                );
                push_opt_btn(
                    &mut btns,
                    l.admin_copy_onetime_rect,
                    "Копировать",
                    false,
                    false,
                );
                push_opt_btn(
                    &mut btns,
                    l.admin_create_invite_rect,
                    "+ Одноразовый инвайт",
                    false,
                    false,
                );
                btns
            },
        );

        // 5. Active call (expanded + collapsed), group call banner, and incoming call
        let mut call_active = crate::scene_call_active_grid();
        render_and_audit("call-active", vp, &mut call_active, &mut ctx, |app| {
            let mut btns = Vec::new();
            let l = app.call_panel().call_layout();
            btns.push(ButtonCheck {
                label: "Свернуть",
                rect: l.collapse_btn_rect,
                has_icon: false,
                is_primary: false,
            });
            push_opt_btn(&mut btns, l.mute_btn_rect, "Микрофон", true, false);
            push_opt_btn(&mut btns, l.deafen_btn_rect, "Звук", true, false);
            push_opt_btn(&mut btns, l.camera_btn_rect, "Камера", true, false);
            push_opt_btn(&mut btns, l.leave_btn_rect, "Выйти", true, false);
            btns
        });

        let mut call_collapsed = crate::scene_call_active_grid();
        call_collapsed.call_panel_mut().set_collapsed(true);
        render_and_audit(
            "call-active-collapsed",
            vp,
            &mut call_collapsed,
            &mut ctx,
            |app| {
                vec![ButtonCheck {
                    label: "Развернуть",
                    rect: app.call_panel().call_layout().collapse_btn_rect,
                    has_icon: false,
                    is_primary: false,
                }]
            },
        );

        let mut call_banner = crate::scene_call_group_banner();
        render_and_audit("call-group-banner", vp, &mut call_banner, &mut ctx, |app| {
            let l = app.call_panel().banner_layout();
            vec![
                ButtonCheck {
                    label: "Присоединиться",
                    rect: l.join_audio_rect,
                    has_icon: true,
                    is_primary: false,
                },
                ButtonCheck {
                    label: "С камерой",
                    rect: l.join_video_rect,
                    has_icon: true,
                    is_primary: false,
                },
            ]
        });

        let mut call_incoming = crate::scene_call_incoming_dm();
        render_and_audit("call-incoming", vp, &mut call_incoming, &mut ctx, |app| {
            let l = app.call_panel().incoming_layout();
            vec![
                ButtonCheck {
                    label: "Принять",
                    rect: l.accept_audio_rect,
                    has_icon: true,
                    is_primary: false,
                },
                ButtonCheck {
                    label: "С камерой",
                    rect: l.accept_video_rect,
                    has_icon: true,
                    is_primary: false,
                },
            ]
        });

        // 6. Search modal & Create Group modal (members panel is open by default in chat scenes)
        let mut search_modal = crate::scene_chat_search();
        render_and_audit(
            "chat-search-modal",
            vp,
            &mut search_modal,
            &mut ctx,
            |app| {
                let mut btns = Vec::new();
                push_opt_btn(
                    &mut btns,
                    app.members_search().modal_layout().submit_rect,
                    "Найти",
                    true,
                    true,
                );
                btns
            },
        );

        let mut create_group = crate::scene_create_group_modal();
        render_and_audit(
            "create-group-modal",
            vp,
            &mut create_group,
            &mut ctx,
            |app| {
                let mut btns = Vec::new();
                push_opt_btn(
                    &mut btns,
                    app.members_search().modal_layout().submit_rect,
                    "Создать",
                    true,
                    true,
                );
                btns
            },
        );

        // 7. Settings slide-up animation convergence (< 2.0s)
        audit_settings_animation(vp, &mut ctx);

        // 8. Auto-update modal scenes (optional, mandatory, downloading, error, manual action)
        for &(name, build_scene) in crate::UPDATE_SCENES {
            let mut app = build_scene();
            render_and_audit(name, vp, &mut app, &mut ctx, update_modal_button_checks);
        }
    }

    violations
}

fn update_modal_button_checks(app: &UiApp) -> Vec<ButtonCheck<'static>> {
    let mandatory = match &app.snapshot().update {
        UpdateUiState::Available { info, .. }
        | UpdateUiState::Downloading { info, .. }
        | UpdateUiState::Verifying { info }
        | UpdateUiState::Installing { info }
        | UpdateUiState::ReadyToRestart { info }
        | UpdateUiState::ManualActionRequired { info, .. }
        | UpdateUiState::Failed { info, .. } => info.mandatory,
        UpdateUiState::MandatoryUnsupported { .. } => true,
        UpdateUiState::Idle => false,
    };

    app.update_modal()
        .layout()
        .buttons
        .iter()
        .filter_map(|btn| {
            let (label, is_primary) = match btn.kind {
                UpdateModalButtonKind::Update => (
                    if mandatory {
                        "Обновить сейчас"
                    } else {
                        "Обновить"
                    },
                    true,
                ),
                UpdateModalButtonKind::Later => ("Позже", false),
                UpdateModalButtonKind::SwitchServer => ("Сменить сервер", false),
                UpdateModalButtonKind::Quit => ("Выйти", false),
                UpdateModalButtonKind::CancelDownload => ("Отмена", false),
                UpdateModalButtonKind::Retry => ("Повторить", true),
                UpdateModalButtonKind::RevealPath => ("Открыть папку", true),
                UpdateModalButtonKind::Busy => return None,
            };
            Some(ButtonCheck {
                label,
                rect: btn.rect,
                has_icon: false,
                is_primary,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_audit_all_screens_no_text_overflow() {
        let violations = run_all_screen_audits();
        if !violations.is_empty() {
            let report = violations
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n");
            panic!(
                "layout audit found {} violation(s):\n{}",
                violations.len(),
                report
            );
        }
    }
}
