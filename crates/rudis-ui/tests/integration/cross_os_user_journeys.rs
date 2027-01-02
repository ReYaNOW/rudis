//! Cross-OS (Linux/Windows/macOS, pure-CPU without EGL) integration tests for
//! key Rudis user journeys and `DrawList` layout/overlap/clipping invariants at
//! both QHD (`2560x1440 @ 1.333`) and compact (`1280x720 @ 1.0`) viewports:
//! - Auth journey: Guest -> Login -> Register -> Login, validation & submit
//! - Incoming DM call accept (audio/video), decline & degraded-mode guard
//! - All 5 auto-update modal states (`Available`, `Downloading`,
//!   `Verifying`/`Installing`, `ReadyToRestart`, `Failed`/`ManualActionRequired`)
//! - Multi-chat switching with long Cyrillic/emoji titles, unread badges, and
//!   reply/edit composer flows

use std::collections::HashMap;
use std::fmt;

use chrono::{TimeZone, Utc};
use rudis_core::DEFAULT_SERVER_URL;
use rudis_core::traits::MediaDevice;
use rudis_core::ui_contract::{
    AppStateSnapshot, AuthPhase, ChatSummaryView, CoreCommand, IncomingCallState, UpdateOfferView,
    UpdateUiState, WsConnectionState,
};
use rudis_draw::{DrawCmd, DrawList, IRect, QuadKind, Rect, TextureIds, palette};
use rudis_proto::{ChatKind, ChatMemberDto, ChatMemberRole, MessageDto, UserDto, UserKind};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{
    AuthTab, ElementState, HoverActionKind, KeyCode, Modifiers, MouseButtonKind, UiAction, UiApp,
    UiInputEvent, UpdateModalButtonKind, Viewport, safe_scale,
};
use uuid::Uuid;

fn test_viewports() -> [Viewport; 2] {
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

fn ts_now() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 30, 12, 30, 0)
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

fn assert_rect_inside(inner: Rect, outer: Rect, label: &str) {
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
// Pure-CPU DrawList layout/overlap/clipping audit (ported from rudis-headless)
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
                if !self.clip_multiline_reported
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
    violations: &mut Vec<AuditViolation>,
) {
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
    let mut violations = Vec::new();
    audit_draw_list(screen, vp, &list, &mut violations);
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
        created_at: ts_now(),
        last_seen_at: Some(ts_now()),
        avatar_hash: None,
    }
}

fn sample_update_offer(mandatory: bool, can_switch_server: bool) -> UpdateOfferView {
    UpdateOfferView {
        current_version: "0.1.0".to_string(),
        latest_version: if mandatory {
            "1.0.0".to_string()
        } else {
            "0.2.0".to_string()
        },
        min_supported_version: mandatory.then(|| "1.0.0".to_string()),
        release_notes: Some(
            concat!(
                "Что нового в Rudis:\n",
                "• Автоматическая проверка и установка обновлений клиента с проверкой SHA-256.\n",
                "• Улучшена стабильность голосовых и видеозвонков при потере пакетов и смене сети.\n",
                "• Оптимизирован рендер интерфейса и исправлены редкие баги прокрутки."
            )
            .to_string(),
        ),
        size_bytes: 18_432_000,
        source_host: "rudis.wexy-dev.ru".to_string(),
        download_host: "rudis.wexy-dev.ru".to_string(),
        mandatory,
        can_switch_server,
    }
}

fn base_chat_snapshot() -> AppStateSnapshot {
    let me_id = Uuid::from_u128(0x01);
    let peer_id = Uuid::from_u128(0x02);
    let group_id = Uuid::from_u128(0x10);
    let msg_id = Uuid::from_u128(0x100);

    let mut members = HashMap::new();
    members.insert(
        group_id,
        vec![
            ChatMemberDto {
                user_id: me_id,
                username: Some("sergey".to_string()),
                display_name: "Сергей".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Owner,
                online: true,
                joined_at: ts_now(),
                last_seen_at: Some(ts_now()),
                avatar_hash: None,
            },
            ChatMemberDto {
                user_id: peer_id,
                username: Some("oleg".to_string()),
                display_name: "Олег".to_string(),
                kind: UserKind::Registered,
                role: ChatMemberRole::Member,
                online: true,
                joined_at: ts_now(),
                last_seen_at: Some(ts_now()),
                avatar_hash: None,
            },
        ],
    );

    AppStateSnapshot {
        auth_phase: AuthPhase::Authenticated,
        ws_state: WsConnectionState::Connected,
        me: Some(make_user(me_id, "sergey", "Сергей", true)),
        selected_chat_id: Some(group_id),
        chats: vec![ChatSummaryView {
            id: group_id,
            kind: ChatKind::Group,
            title: "Игровая и код".to_string(),
            raw_title: Some("Игровая и код".to_string()),
            peer_user_id: None,
            peer_online: false,
            member_count: 2,
            my_role: Some(ChatMemberRole::Owner),
            last_msg_seq: 1,
            last_read_seq: 1,
            unread_count: 0,
            muted_until: None,
            last_message_preview: Some("Привет! Тестируем кросс-ОС сборку.".to_string()),
            last_message_at: Some(ts_now()),
            active_call_id: None,
        }],
        chat_members: members,
        messages: vec![MessageDto {
            id: msg_id,
            chat_id: group_id,
            seq: 1,
            sender_id: peer_id,
            client_msg_id: Uuid::from_u128(0x101),
            reply_to_id: None,
            body: "Привет! Тестируем кросс-ОС сборку.".to_string(),
            attachments: vec![],
            reactions: vec![],
            created_at: ts_now(),
            edited_at: None,
            deleted_at: None,
        }],
        ..AppStateSnapshot::default()
    }
}

fn has_unread_badge(draw_list: &DrawList, row_dp: Rect, scale: f32) -> bool {
    let s = safe_scale(scale);
    let accent = [
        palette::ACCENT.r,
        palette::ACCENT.g,
        palette::ACCENT.b,
        palette::ACCENT.a,
    ];
    let row_x0 = row_dp.x * s - 2.0;
    let row_x1 = row_dp.right() * s + 2.0;
    let row_y0 = row_dp.y * s - 2.0;
    let row_y1 = row_dp.bottom() * s + 2.0;
    let expected_h = 18.0 * s;
    draw_list.quads().iter().any(|q| {
        q.kind() == QuadKind::Rounded
            && q.color == accent
            && q.rect[0] >= row_x0
            && q.rect[0] + q.rect[2] <= row_x1
            && q.rect[1] >= row_y0
            && q.rect[1] + q.rect[3] <= row_y1
            && (q.rect[3] - expected_h).abs() <= 2.0
    })
}

// ---------------------------------------------------------------------------
// 1. Auth journey: Login <-> Register, validation, submit & layout audit
// ---------------------------------------------------------------------------

#[test]
fn auth_journey_login_register_validation_and_submit() {
    for vp in test_viewports() {
        let vp_rect = viewport_rect(vp);
        let mut app = UiApp::new();

        // Initial Guest tab renders cleanly.
        render_and_audit("auth-guest-initial", &mut app, vp);
        assert_eq!(app.auth_screen().active_tab, AuthTab::Guest);

        // Switch to Login tab via pointer click.
        let login_tab = app
            .auth_screen()
            .layout()
            .tab_rects
            .iter()
            .find(|(tab, _)| *tab == AuthTab::Login)
            .map(|(_, rect)| *rect)
            .expect("Login tab rect");
        let (lx, ly) = rect_center(login_tab);
        let _ = click_at(&mut app, lx, ly);
        assert_eq!(app.auth_screen().active_tab, AuthTab::Login);
        render_and_audit("auth-login", &mut app, vp);

        let login_layout = app.auth_screen().layout().clone();
        assert_rect_inside(login_layout.card_rect, vp_rect, "auth-login card");
        let user_rect = login_layout
            .username_rect
            .expect("Login tab must lay out username_rect");
        let pass_rect = login_layout
            .password_rect
            .expect("Login tab must lay out password_rect");
        assert!(login_layout.display_name_rect.is_none());
        assert!(login_layout.invite_code_rect.is_none());
        assert_no_overlap(user_rect, pass_rect, "login username vs password");
        for (i, (_, a)) in login_layout.tab_rects.iter().enumerate() {
            assert_rect_inside(*a, login_layout.card_rect, "auth tab inside card");
            for (_, b) in &login_layout.tab_rects[i + 1..] {
                assert_no_overlap(*a, *b, "auth tabs overlap");
            }
        }

        // Validation: submitting empty Login form sets local_error and emits no Login command.
        let (sx, sy) = rect_center(login_layout.submit_button_rect);
        let invalid_actions = click_at(&mut app, sx, sy);
        assert!(
            !invalid_actions
                .iter()
                .any(|a| matches!(a, UiAction::Core(CoreCommand::Login { .. }))),
            "empty login submit must not emit CoreCommand::Login"
        );
        assert!(
            app.auth_screen()
                .visible_error_text(app.snapshot())
                .is_some(),
            "empty login submit must show validation error"
        );
        render_and_audit("auth-login-validation-error", &mut app, vp);
        let err_layout = app.auth_screen().layout().clone();
        let err_rect = err_layout
            .error_banner_rect
            .expect("validation error banner must be laid out");
        assert_rect_inside(err_rect, err_layout.card_rect, "login error banner");
        assert_no_overlap(
            err_rect,
            err_layout.submit_button_rect,
            "login error banner vs submit",
        );

        // Fill username + password and click submit -> CoreCommand::Login.
        let (ux, uy) = rect_center(err_layout.username_rect.expect("username_rect"));
        let _ = click_at(&mut app, ux, uy);
        let _ = app.handle_event(UiInputEvent::Text("sergey".to_string()));
        let (px, py) = rect_center(err_layout.password_rect.expect("password_rect"));
        let _ = click_at(&mut app, px, py);
        let _ = app.handle_event(UiInputEvent::Text("SecretPass123!".to_string()));
        render_and_audit("auth-login-filled", &mut app, vp);

        let (sx, sy) = rect_center(app.auth_screen().layout().submit_button_rect);
        let login_actions = click_at(&mut app, sx, sy);
        assert!(
            login_actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::Login {
                    server_url,
                    username,
                    password,
                }) if server_url == DEFAULT_SERVER_URL
                    && username == "sergey"
                    && password == "SecretPass123!"
            )),
            "clicking Login submit must emit CoreCommand::Login, got {login_actions:?}"
        );
        assert!(app.auth_screen().local_error.is_none());

        // Switch to Register tab via pointer click.
        let register_tab = app
            .auth_screen()
            .layout()
            .tab_rects
            .iter()
            .find(|(tab, _)| *tab == AuthTab::Register)
            .map(|(_, rect)| *rect)
            .expect("Register tab rect");
        let (rx, ry) = rect_center(register_tab);
        let _ = click_at(&mut app, rx, ry);
        assert_eq!(app.auth_screen().active_tab, AuthTab::Register);
        render_and_audit("auth-register", &mut app, vp);

        let reg_layout = app.auth_screen().layout().clone();
        let inv_rect = reg_layout
            .invite_code_rect
            .expect("Register tab must lay out invite_code_rect");
        let reg_user_rect = reg_layout
            .username_rect
            .expect("Register tab must lay out username_rect");
        let reg_nick_rect = reg_layout
            .display_name_rect
            .expect("Register tab must lay out display_name_rect");
        let reg_pass_rect = reg_layout
            .password_rect
            .expect("Register tab must lay out password_rect");
        assert_no_overlap(inv_rect, reg_user_rect, "register invite vs username");
        assert_no_overlap(reg_user_rect, reg_nick_rect, "register username vs nick");
        assert_no_overlap(reg_nick_rect, reg_pass_rect, "register nick vs password");

        // Validation on Register: missing display_name/invite_code blocks Register command.
        let (rsx, rsy) = rect_center(reg_layout.submit_button_rect);
        let reg_invalid = click_at(&mut app, rsx, rsy);
        assert!(
            !reg_invalid
                .iter()
                .any(|a| matches!(a, UiAction::Core(CoreCommand::Register { .. }))),
            "incomplete register form must not emit CoreCommand::Register"
        );
        assert!(
            app.auth_screen()
                .visible_error_text(app.snapshot())
                .is_some()
        );

        // Fill invite code, display name, username, password and submit -> CoreCommand::Register.
        app.auth_screen_mut().invite_code.set_value("RUDIS-2026");
        app.auth_screen_mut().username.set_value("new_tester");
        app.auth_screen_mut().display_name.set_value("Сергей 🚀");
        app.auth_screen_mut().password.set_value("StrongPass!42");
        app.auth_screen_mut().local_error = None;
        render_and_audit("auth-register-filled", &mut app, vp);

        let reg_submit = app.auth_screen().layout().submit_button_rect;
        assert_rect_inside(reg_submit, vp_rect, "register submit button");
        let (rsx, rsy) = rect_center(reg_submit);
        let reg_actions = click_at(&mut app, rsx, rsy);
        assert!(
            reg_actions.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::Register {
                    server_url,
                    username,
                    display_name,
                    password,
                    invite_code,
                }) if server_url == DEFAULT_SERVER_URL
                    && username == "new_tester"
                    && display_name == "Сергей 🚀"
                    && password == "StrongPass!42"
                    && invite_code.as_deref() == Some("RUDIS-2026")
            )),
            "clicking Register submit must emit CoreCommand::Register, got {reg_actions:?}"
        );

        // Switch back to Login tab and verify clean layout.
        let login_tab_back = app
            .auth_screen()
            .layout()
            .tab_rects
            .iter()
            .find(|(tab, _)| *tab == AuthTab::Login)
            .map(|(_, rect)| *rect)
            .expect("Login tab rect");
        let (bx, by) = rect_center(login_tab_back);
        let _ = click_at(&mut app, bx, by);
        assert_eq!(app.auth_screen().active_tab, AuthTab::Login);
        render_and_audit("auth-back-to-login", &mut app, vp);
    }
}

// ---------------------------------------------------------------------------
// 2. Incoming call accept / decline journey
// ---------------------------------------------------------------------------

#[test]
fn incoming_call_accept_decline_journey() {
    let call_id = Uuid::from_u128(0xC001);
    let dm_chat_id = Uuid::from_u128(0x22);
    let caller_id = Uuid::from_u128(0x04);

    for vp in test_viewports() {
        let vp_rect = viewport_rect(vp);
        let mut snap = base_chat_snapshot();
        snap.cameras = vec![MediaDevice {
            id: "cam-0".to_string(),
            name: "HD Webcam".to_string(),
            is_default: true,
        }];
        snap.incoming_call = Some(IncomingCallState {
            call_id,
            chat_id: dm_chat_id,
            caller_id,
            caller_name: "Максим Соколов".to_string(),
            with_video: true,
            received_at: ts_now(),
        });

        let mut app = UiApp::new();
        app.apply_snapshot(snap.clone());
        render_and_audit("incoming-call-overlay", &mut app, vp);

        let inc = app.call_panel().incoming_layout().clone();
        assert_rect_inside(inc.card_rect, vp_rect, "incoming call card");
        assert_rect_inside(
            inc.accept_audio_rect,
            inc.card_rect,
            "incoming accept_audio_rect",
        );
        assert_rect_inside(
            inc.accept_video_rect,
            inc.card_rect,
            "incoming accept_video_rect",
        );
        assert_rect_inside(inc.decline_rect, inc.card_rect, "incoming decline_rect");
        assert_no_overlap(
            inc.accept_audio_rect,
            inc.accept_video_rect,
            "incoming accept audio vs video",
        );
        assert_no_overlap(
            inc.accept_video_rect,
            inc.decline_rect,
            "incoming accept video vs decline",
        );
        assert_no_overlap(
            inc.accept_audio_rect,
            inc.decline_rect,
            "incoming accept audio vs decline",
        );

        let (ax, ay) = rect_center(inc.accept_audio_rect);
        let accept_audio = click_at(&mut app, ax, ay);
        assert!(
            accept_audio.contains(&UiAction::Core(CoreCommand::AcceptCall {
                call_id,
                with_video: false,
            })),
            "Accept Audio must emit AcceptCall(with_video: false), got {accept_audio:?}"
        );

        let (vx, vy) = rect_center(inc.accept_video_rect);
        let accept_video = click_at(&mut app, vx, vy);
        assert!(
            accept_video.contains(&UiAction::Core(CoreCommand::AcceptCall {
                call_id,
                with_video: true,
            })),
            "Accept Video must emit AcceptCall(with_video: true), got {accept_video:?}"
        );

        let (dx, dy) = rect_center(inc.decline_rect);
        let decline = click_at(&mut app, dx, dy);
        assert!(
            decline.contains(&UiAction::Core(CoreCommand::DeclineCall { call_id })),
            "Decline must emit DeclineCall, got {decline:?}"
        );

        // Degraded LiveKit blocks Accept while keeping Decline actionable.
        snap.livekit_degraded = true;
        app.apply_snapshot(snap);
        render_and_audit("incoming-call-degraded", &mut app, vp);
        assert!(
            click_at(&mut app, ax, ay).is_empty(),
            "Accept Audio must be blocked when livekit_degraded"
        );
        assert!(
            click_at(&mut app, vx, vy).is_empty(),
            "Accept Video must be blocked when livekit_degraded"
        );
        assert!(
            click_at(&mut app, dx, dy)
                .contains(&UiAction::Core(CoreCommand::DeclineCall { call_id })),
            "Decline must remain enabled when livekit_degraded"
        );
    }
}

// ---------------------------------------------------------------------------
// 3. All 5 Update modal states journey
// ---------------------------------------------------------------------------

#[test]
fn update_modal_all_five_states_journey() {
    let manual_archive_path = "/home/developer/rudis/updates/Rudis-0.2.0-portable.zip".to_string();

    for vp in test_viewports() {
        let vp_rect = viewport_rect(vp);
        let mut app = UiApp::new();
        let mut snap = base_chat_snapshot();

        let assert_modal_geometry = |app: &UiApp, label: &str| {
            let layout = app.update_modal().layout();
            assert_rect_inside(layout.card_rect, vp_rect, &format!("{label} card"));
            assert!(
                !layout.buttons.is_empty(),
                "{label}: expected at least one modal button"
            );
            for (idx, btn) in layout.buttons.iter().enumerate() {
                assert_rect_inside(btn.rect, layout.card_rect, &format!("{label} btn[{idx}]"));
                for other in &layout.buttons[idx + 1..] {
                    assert_no_overlap(btn.rect, other.rect, &format!("{label} buttons"));
                }
            }
        };

        // 1a. Available (optional): Update -> StartUpdateDownload, Later -> DismissUpdate.
        snap.update = UpdateUiState::Available {
            info: sample_update_offer(false, false),
            dismissed: false,
        };
        app.apply_snapshot(snap.clone());
        render_and_audit("update-available-optional", &mut app, vp);
        assert_modal_geometry(&app, "update-available-optional");
        let notes_rect = app
            .update_modal()
            .layout()
            .notes_viewport_rect
            .expect("optional Available must lay out notes_viewport_rect");
        assert_rect_inside(
            notes_rect,
            app.update_modal().layout().card_rect,
            "update-available notes",
        );

        let update_btn = app
            .update_modal()
            .layout()
            .button_rect(UpdateModalButtonKind::Update)
            .expect("Update button");
        let (ux, uy) = rect_center(update_btn);
        assert_eq!(
            click_at(&mut app, ux, uy),
            vec![UiAction::Core(CoreCommand::StartUpdateDownload)]
        );

        let later_btn = app
            .update_modal()
            .layout()
            .button_rect(UpdateModalButtonKind::Later)
            .expect("Later button");
        let (lx, ly) = rect_center(later_btn);
        assert_eq!(
            click_at(&mut app, lx, ly),
            vec![UiAction::Core(CoreCommand::DismissUpdate)]
        );

        // 1b. Available (mandatory): Esc/backdrop ignored, SwitchServer & Quit work.
        snap.update = UpdateUiState::Available {
            info: sample_update_offer(true, true),
            dismissed: false,
        };
        app.apply_snapshot(snap.clone());
        render_and_audit("update-available-mandatory", &mut app, vp);
        assert_modal_geometry(&app, "update-available-mandatory");
        assert!(app.handle_event(key_down(KeyCode::Escape)).is_empty());
        assert!(click_at(&mut app, 8.0, 8.0).is_empty());
        let switch_btn = app
            .update_modal()
            .layout()
            .button_rect(UpdateModalButtonKind::SwitchServer)
            .expect("SwitchServer button");
        let (swx, swy) = rect_center(switch_btn);
        assert_eq!(
            click_at(&mut app, swx, swy),
            vec![UiAction::Core(CoreCommand::DismissUpdate)]
        );
        let quit_btn = app
            .update_modal()
            .layout()
            .button_rect(UpdateModalButtonKind::Quit)
            .expect("Quit button");
        let (qx, qy) = rect_center(quit_btn);
        assert_eq!(click_at(&mut app, qx, qy), vec![UiAction::Quit]);

        // 2. Downloading: progress bar inside card, CancelDownload -> CancelUpdateDownload.
        snap.update = UpdateUiState::Downloading {
            info: sample_update_offer(false, false),
            downloaded_bytes: 8_294_400,
            total_bytes: 18_432_000,
        };
        app.apply_snapshot(snap.clone());
        render_and_audit("update-downloading", &mut app, vp);
        assert_modal_geometry(&app, "update-downloading");
        let progress_rect = app
            .update_modal()
            .layout()
            .progress_bar_rect
            .expect("Downloading must lay out progress_bar_rect");
        assert_rect_inside(
            progress_rect,
            app.update_modal().layout().card_rect,
            "update-downloading progress bar",
        );
        let cancel_btn = app
            .update_modal()
            .layout()
            .button_rect(UpdateModalButtonKind::CancelDownload)
            .expect("CancelDownload button");
        let (cx, cy) = rect_center(cancel_btn);
        assert_eq!(
            click_at(&mut app, cx, cy),
            vec![UiAction::Core(CoreCommand::CancelUpdateDownload)]
        );

        // 3. Verifying & Installing: non-dismissible busy states.
        for (label, state) in [
            (
                "update-verifying",
                UpdateUiState::Verifying {
                    info: sample_update_offer(false, false),
                },
            ),
            (
                "update-installing",
                UpdateUiState::Installing {
                    info: sample_update_offer(false, false),
                },
            ),
        ] {
            snap.update = state;
            app.apply_snapshot(snap.clone());
            render_and_audit(label, &mut app, vp);
            assert_modal_geometry(&app, label);
            assert!(app.handle_event(key_down(KeyCode::Escape)).is_empty());
            assert!(click_at(&mut app, 8.0, 8.0).is_empty());
            let busy_btn = app
                .update_modal()
                .layout()
                .button_rect(UpdateModalButtonKind::Busy)
                .expect("busy state must expose Busy button");
            let (bx, by) = rect_center(busy_btn);
            assert!(click_at(&mut app, bx, by).is_empty());
        }

        // 4. ReadyToRestart: renders auto-restart busy state cleanly and blocks dismissal.
        snap.update = UpdateUiState::ReadyToRestart {
            info: sample_update_offer(false, false),
        };
        app.apply_snapshot(snap.clone());
        render_and_audit("update-ready-to-restart", &mut app, vp);
        assert_modal_geometry(&app, "update-ready-to-restart");
        assert!(app.handle_event(key_down(KeyCode::Escape)).is_empty());
        let restart_busy = app
            .update_modal()
            .layout()
            .button_rect(UpdateModalButtonKind::Busy)
            .expect("ReadyToRestart exposes disabled Busy status button");
        let (rx, ry) = rect_center(restart_busy);
        assert!(click_at(&mut app, rx, ry).is_empty());

        // 5a. Failed: error banner inside card, Retry -> RetryUpdate, Later -> DismissUpdate.
        snap.update = UpdateUiState::Failed {
            info: sample_update_offer(false, false),
            message: "Контрольная сумма SHA-256 не совпала. Повторите загрузку.".to_string(),
        };
        app.apply_snapshot(snap.clone());
        render_and_audit("update-failed", &mut app, vp);
        assert_modal_geometry(&app, "update-failed");
        let err_banner = app
            .update_modal()
            .layout()
            .error_banner_rect
            .expect("Failed must lay out error_banner_rect");
        assert_rect_inside(
            err_banner,
            app.update_modal().layout().card_rect,
            "update-failed error banner",
        );
        let retry_btn = app
            .update_modal()
            .layout()
            .button_rect(UpdateModalButtonKind::Retry)
            .expect("Retry button");
        let (rtx, rty) = rect_center(retry_btn);
        assert_eq!(
            click_at(&mut app, rtx, rty),
            vec![UiAction::Core(CoreCommand::RetryUpdate)]
        );
        let dismiss_btn = app
            .update_modal()
            .layout()
            .button_rect(UpdateModalButtonKind::Later)
            .expect("Later button on optional Failed");
        let (dx, dy) = rect_center(dismiss_btn);
        assert_eq!(
            click_at(&mut app, dx, dy),
            vec![UiAction::Core(CoreCommand::DismissUpdate)]
        );

        // 5b. ManualActionRequired: path box inside card, RevealPath -> UiAction::RevealPath.
        snap.update = UpdateUiState::ManualActionRequired {
            info: sample_update_offer(false, false),
            message: "Нет прав на запись в каталог установки. Установите архив вручную."
                .to_string(),
            archive_path: Some(manual_archive_path.clone()),
        };
        app.apply_snapshot(snap.clone());
        render_and_audit("update-manual-action", &mut app, vp);
        assert_modal_geometry(&app, "update-manual-action");
        let path_box = app
            .update_modal()
            .layout()
            .path_box_rect
            .expect("ManualActionRequired must lay out path_box_rect");
        assert_rect_inside(
            path_box,
            app.update_modal().layout().card_rect,
            "update-manual-action path box",
        );
        let reveal_btn = app
            .update_modal()
            .layout()
            .button_rect(UpdateModalButtonKind::RevealPath)
            .expect("RevealPath button");
        let (rvx, rvy) = rect_center(reveal_btn);
        assert_eq!(
            click_at(&mut app, rvx, rvy),
            vec![UiAction::RevealPath(manual_archive_path.clone())]
        );
    }
}

// ---------------------------------------------------------------------------
// 4. Multi-chat switching + long unicode/emoji + unread badges + reply/edit
// ---------------------------------------------------------------------------

#[test]
fn multi_chat_unicode_badges_and_reply_edit_composer_journey() {
    let me_id = Uuid::from_u128(0x01);
    let peer_id = Uuid::from_u128(0x02);
    let chat1_id = Uuid::from_u128(0x10);
    let chat2_id = Uuid::from_u128(0x20);
    let chat3_id = Uuid::from_u128(0x30);
    let peer_msg_id = Uuid::from_u128(0x1001);
    let own_msg_id = Uuid::from_u128(0x1002);
    let chat2_msg_id = Uuid::from_u128(0x2001);

    let mut members = HashMap::new();
    let group_members = vec![
        ChatMemberDto {
            user_id: me_id,
            username: Some("sergey".to_string()),
            display_name: "Сергей".to_string(),
            kind: UserKind::Registered,
            role: ChatMemberRole::Owner,
            online: true,
            joined_at: ts_now(),
            last_seen_at: Some(ts_now()),
            avatar_hash: None,
        },
        ChatMemberDto {
            user_id: peer_id,
            username: Some("alexandra".to_string()),
            display_name: "Александра Константинопольская".to_string(),
            kind: UserKind::Registered,
            role: ChatMemberRole::Member,
            online: true,
            joined_at: ts_now(),
            last_seen_at: Some(ts_now()),
            avatar_hash: None,
        },
    ];
    members.insert(chat1_id, group_members.clone());
    members.insert(chat2_id, group_members.clone());
    members.insert(chat3_id, group_members);

    let chat1_messages = vec![
        MessageDto {
            id: peer_msg_id,
            chat_id: chat1_id,
            seq: 1,
            sender_id: peer_id,
            client_msg_id: Uuid::from_u128(0x1011),
            reply_to_id: None,
            body: concat!(
                "Проверяем длинное кириллическое сообщение с эмодзи 🚀🔥✨ ",
                "и ссылкой https://rudis.wexy-dev.ru для кросс-платформенной проверки верстки."
            )
            .to_string(),
            attachments: vec![],
            reactions: vec![],
            created_at: ts_now(),
            edited_at: None,
            deleted_at: None,
        },
        MessageDto {
            id: own_msg_id,
            chat_id: chat1_id,
            seq: 2,
            sender_id: me_id,
            client_msg_id: Uuid::from_u128(0x1012),
            reply_to_id: None,
            body: "Принято! Сейчас проверю композер и редактирование 👍".to_string(),
            attachments: vec![],
            reactions: vec![],
            created_at: ts_now(),
            edited_at: None,
            deleted_at: None,
        },
    ];

    let chat2_messages = vec![MessageDto {
        id: chat2_msg_id,
        chat_id: chat2_id,
        seq: 1,
        sender_id: peer_id,
        client_msg_id: Uuid::from_u128(0x2011),
        reply_to_id: None,
        body: "Личный чат с длинным текстом и эмодзи 🎧💬 — проверяем переключение чатов."
            .to_string(),
        attachments: vec![],
        reactions: vec![],
        created_at: ts_now(),
        edited_at: None,
        deleted_at: None,
    }];

    for vp in test_viewports() {
        let vp_rect = viewport_rect(vp);
        let mut snap = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticated,
            ws_state: WsConnectionState::Connected,
            me: Some(make_user(me_id, "sergey", "Сергей", true)),
            selected_chat_id: Some(chat1_id),
            chats: vec![
                ChatSummaryView {
                    id: chat1_id,
                    kind: ChatKind::Group,
                    title: "Команда разработки Rudis 🚀 — релизы, звук и UI 2026".to_string(),
                    raw_title: Some(
                        "Команда разработки Rudis 🚀 — релизы, звук и UI 2026".to_string(),
                    ),
                    peer_user_id: None,
                    peer_online: false,
                    member_count: 2,
                    my_role: Some(ChatMemberRole::Owner),
                    last_msg_seq: 14,
                    last_read_seq: 2,
                    unread_count: 12,
                    muted_until: None,
                    last_message_preview: Some(
                        "Длинное превью последнего сообщения с эмодзи 🔥 и кириллицей".to_string(),
                    ),
                    last_message_at: Some(ts_now()),
                    active_call_id: None,
                },
                ChatSummaryView {
                    id: chat2_id,
                    kind: ChatKind::Dm,
                    title: "Александра Константинопольская ✨🎧".to_string(),
                    raw_title: None,
                    peer_user_id: Some(peer_id),
                    peer_online: true,
                    member_count: 2,
                    my_role: Some(ChatMemberRole::Member),
                    last_msg_seq: 5,
                    last_read_seq: 2,
                    unread_count: 3,
                    muted_until: None,
                    last_message_preview: Some("Го проверять сборку на Windows/macOS?".to_string()),
                    last_message_at: Some(ts_now()),
                    active_call_id: None,
                },
                ChatSummaryView {
                    id: chat3_id,
                    kind: ChatKind::Group,
                    title: "Дизайн-система и шрифты 🎨 — проверка длинной обрезки".to_string(),
                    raw_title: Some(
                        "Дизайн-система и шрифты 🎨 — проверка длинной обрезки".to_string(),
                    ),
                    peer_user_id: None,
                    peer_online: false,
                    member_count: 2,
                    my_role: Some(ChatMemberRole::Owner),
                    last_msg_seq: 1,
                    last_read_seq: 1,
                    unread_count: 0,
                    muted_until: None,
                    last_message_preview: Some("Все прочитано ✅".to_string()),
                    last_message_at: Some(ts_now()),
                    active_call_id: None,
                },
            ],
            chat_members: members.clone(),
            messages: chat1_messages.clone(),
            ..AppStateSnapshot::default()
        };
        snap.online_user_ids.insert(peer_id);

        let mut app = UiApp::new();
        app.apply_snapshot(snap.clone());
        let list = render_and_audit("multi-chat-initial", &mut app, vp);

        let rows = app.sidebar().layout().chat_rows.clone();
        assert_eq!(rows.len(), 3, "all 3 sidebar chat rows must be laid out");
        for (i, (_, a)) in rows.iter().enumerate() {
            assert_rect_inside(*a, vp_rect, "sidebar chat row");
            for (_, b) in &rows[i + 1..] {
                assert_no_overlap(*a, *b, "sidebar chat rows");
            }
        }

        let row1 = rows
            .iter()
            .find(|(id, _)| *id == chat1_id)
            .map(|(_, r)| *r)
            .expect("chat1 row");
        let row2 = rows
            .iter()
            .find(|(id, _)| *id == chat2_id)
            .map(|(_, r)| *r)
            .expect("chat2 row");
        let row3 = rows
            .iter()
            .find(|(id, _)| *id == chat3_id)
            .map(|(_, r)| *r)
            .expect("chat3 row");

        assert!(
            has_unread_badge(&list, row1, vp.scale),
            "chat1 (unread_count=12) must render unread badge pill"
        );
        assert!(
            has_unread_badge(&list, row2, vp.scale),
            "chat2 (unread_count=3) must render unread badge pill"
        );
        assert!(
            !has_unread_badge(&list, row3, vp.scale),
            "chat3 (unread_count=0) must not render unread badge pill"
        );

        // Switch from chat1 -> chat2 by clicking sidebar row.
        let (r2x, r2y) = rect_center(row2);
        let select_chat2 = click_at(&mut app, r2x, r2y);
        assert!(
            select_chat2.contains(&UiAction::Core(CoreCommand::SelectChat {
                chat_id: Some(chat2_id),
            })),
            "clicking chat2 row must emit SelectChat(chat2_id), got {select_chat2:?}"
        );

        snap.selected_chat_id = Some(chat2_id);
        snap.chats[1].unread_count = 0;
        snap.messages = chat2_messages.clone();
        app.apply_snapshot(snap.clone());
        let list_chat2 = render_and_audit("multi-chat-switched-dm", &mut app, vp);
        assert!(
            !has_unread_badge(&list_chat2, row2, vp.scale),
            "chat2 unread badge must disappear once unread_count=0"
        );
        assert_rect_inside(
            app.chat_feed().layout().composer_rect,
            vp_rect,
            "chat2 composer_rect",
        );

        // Switch back chat2 -> chat1.
        let (r1x, r1y) = rect_center(row1);
        let select_chat1 = click_at(&mut app, r1x, r1y);
        assert!(
            select_chat1.contains(&UiAction::Core(CoreCommand::SelectChat {
                chat_id: Some(chat1_id),
            })),
            "clicking chat1 row must emit SelectChat(chat1_id), got {select_chat1:?}"
        );
        snap.selected_chat_id = Some(chat1_id);
        snap.messages = chat1_messages.clone();
        app.apply_snapshot(snap.clone());
        render_and_audit("multi-chat-back-group", &mut app, vp);

        // Verify composer click focuses input and fits inside viewport.
        let composer_input = app.chat_feed().layout().composer_input_rect;
        assert_rect_inside(
            app.chat_feed().layout().composer_rect,
            vp_rect,
            "chat1 composer_rect",
        );
        assert_rect_inside(
            composer_input,
            app.chat_feed().layout().composer_rect,
            "chat1 composer_input_rect",
        );
        let (cix, ciy) = rect_center(composer_input);
        let _ = click_at(&mut app, cix, ciy);
        assert!(app.chat_feed().composer.is_focused());

        // --- Reply flow: hover peer message -> click Reply -> render banner -> send ---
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
            .expect("Reply hover action for peer message");
        assert_rect_inside(reply_btn, vp_rect, "peer reply hover button");
        let (rbx, rby) = rect_center(reply_btn);
        let _ = click_at(&mut app, rbx, rby);
        assert_eq!(app.chat_feed().reply_to, Some(peer_msg_id));
        assert!(app.chat_feed().composer.is_focused());
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: cix,
            y_dp: ciy,
        });
        render_and_audit("multi-chat-reply-composer", &mut app, vp);

        let reply_close = app
            .chat_feed()
            .layout()
            .banner_close_rect
            .expect("reply banner close button");
        assert_rect_inside(
            reply_close,
            app.chat_feed().layout().composer_rect,
            "reply banner close button",
        );

        let _ = app.handle_event(UiInputEvent::Text(
            "Ответ с кириллицей и эмодзи 🎉".to_string(),
        ));
        let send_reply = app.handle_event(key_down(KeyCode::Enter));
        assert!(
            send_reply.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::SendMessage {
                    chat_id,
                    body,
                    reply_to_id,
                    attachment_ids,
                }) if *chat_id == chat1_id
                    && body == "Ответ с кириллицей и эмодзи 🎉"
                    && *reply_to_id == Some(peer_msg_id)
                    && attachment_ids.is_empty()
            )),
            "Enter in reply mode must emit SendMessage with reply_to_id, got {send_reply:?}"
        );
        assert!(app.chat_feed().reply_to.is_none());
        assert!(app.chat_feed().composer.value().is_empty());

        // --- Edit flow: hover own message -> click Edit -> render banner -> submit ---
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
            .expect("Edit hover action for own message");
        assert_rect_inside(edit_btn, vp_rect, "own edit hover button");
        let (ebx, eby) = rect_center(edit_btn);
        let _ = click_at(&mut app, ebx, eby);
        assert_eq!(app.chat_feed().editing_message_id, Some(own_msg_id));
        assert!(app.chat_feed().composer.is_focused());
        assert!(
            app.chat_feed()
                .composer
                .value()
                .contains("Принято! Сейчас проверю композер")
        );
        let _ = app.handle_event(UiInputEvent::MouseMove {
            x_dp: cix,
            y_dp: ciy,
        });
        render_and_audit("multi-chat-edit-composer", &mut app, vp);

        let edit_close = app
            .chat_feed()
            .layout()
            .banner_close_rect
            .expect("edit banner close button");
        assert_rect_inside(
            edit_close,
            app.chat_feed().layout().composer_rect,
            "edit banner close button",
        );

        let _ = app.handle_event(UiInputEvent::Text(" (исправлено ✅)".to_string()));
        let submit_edit = app.handle_event(key_down(KeyCode::Enter));
        assert!(
            submit_edit.iter().any(|a| matches!(
                a,
                UiAction::Core(CoreCommand::EditMessage {
                    chat_id,
                    message_id,
                    body,
                }) if *chat_id == chat1_id
                    && *message_id == own_msg_id
                    && body.ends_with("(исправлено ✅)")
            )),
            "Enter in edit mode must emit EditMessage, got {submit_edit:?}"
        );
        assert!(app.chat_feed().editing_message_id.is_none());
        assert!(app.chat_feed().composer.value().is_empty());
    }
}
