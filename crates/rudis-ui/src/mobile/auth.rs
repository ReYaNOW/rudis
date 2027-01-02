//! Mobile authentication screen (`ScreenId::Auth`, O1 layout `06-auth-login.png`).
//!
//! Features:
//! - Rudis brand header + "Быстрый мессенджер и звонки" subtitle.
//! - Explicit banners for `SecretStoreError::Corrupted` (`secret_store_warning`)
//!   and `UpdateUiState::MandatoryUnsupported` ("Требуется обновление приложения"),
//!   plus local/server error banner.
//! - Server URL input with live `/server/info` probe status
//!   (`Доступен` / `Проверка...` / `Недоступен` / `Неверный URL`).
//! - Segmented tabs `Гость | Войти | Регистрация`.
//! - Conditional invite code field: hidden on `Войти` and whenever
//!   `server_info.require_invite_code == false`.
//! - Layer-scoped native Android `EditText` specs with `AutofillHint`s.

use std::collections::HashMap;

use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase, CoreCommand, UpdateUiState};
use rudis_draw::{DrawList, Rect, palette};
use rudis_text::{Paragraph, TextStyle, TextSystem, Wrap};

use crate::auth_screen::{AuthTab, normalize_server_url};
use crate::widgets::{rect_contains, round_px, snap_rect};

use super::MobileInsets;
use super::gesture::{GestureDrag, GestureNodeId, GestureTarget, safe_mobile_scale};
use super::ime::{
    AuthImeLayout, AutofillHint, COMPOSER_MIN_HEIGHT_DP, ImeAction, ImeController, ImeFieldId,
    ImeFieldSpec, ImeInputType, ImeLayer,
};
use super::stack::ScreenId;

/// Reserved `GestureNodeId` range for `Auth` screen interactive controls.
pub(crate) const AUTH_NODE_MIN: u64 = 100;
pub(crate) const AUTH_NODE_MAX: u64 = 199;

const NODE_TAB_GUEST: GestureNodeId = GestureNodeId(100);
const NODE_TAB_LOGIN: GestureNodeId = GestureNodeId(101);
const NODE_TAB_REGISTER: GestureNodeId = GestureNodeId(102);
const NODE_FIELD_SERVER: GestureNodeId = GestureNodeId(103);
const NODE_FIELD_DISPLAY_NAME: GestureNodeId = GestureNodeId(104);
const NODE_FIELD_USERNAME: GestureNodeId = GestureNodeId(105);
const NODE_FIELD_PASSWORD: GestureNodeId = GestureNodeId(106);
const NODE_FIELD_INVITE: GestureNodeId = GestureNodeId(107);
const NODE_TOGGLE_PASSWORD: GestureNodeId = GestureNodeId(108);
const NODE_SUBMIT: GestureNodeId = GestureNodeId(109);

/// Live `/server/info` probe badge state displayed under the server URL field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServerProbeStatus {
    Available,
    Checking,
    Unavailable,
    InvalidUrl,
}

impl ServerProbeStatus {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Available => "✓ Доступен",
            Self::Checking => "Проверка...",
            Self::Unavailable => "Недоступен",
            Self::InvalidUrl => "Неверный URL",
        }
    }
}

/// Interactive geometry recorded during the last render of [`MobileAuthScreen`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MobileAuthLayout {
    pub corrupted_secret_banner_rect: Option<Rect>,
    pub mandatory_update_banner_rect: Option<Rect>,
    pub error_banner_rect: Option<Rect>,
    pub server_url_rect: Rect,
    pub tab_rects: [(AuthTab, Rect); 3],
    pub display_name_rect: Option<Rect>,
    pub username_rect: Option<Rect>,
    pub password_rect: Option<Rect>,
    pub password_toggle_rect: Option<Rect>,
    pub invite_code_rect: Option<Rect>,
    pub submit_button_rect: Rect,
    pub probe_status: Option<ServerProbeStatus>,
}

/// Outcome of handling a tap on the `Auth` screen.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuthTapOutcome {
    pub command: Option<CoreCommand>,
    pub focus_field: Option<Option<ImeFieldId>>,
}

/// Per-frame render arguments for [`MobileAuthScreen::render`].
pub struct AuthRenderArgs<'a> {
    pub list: &'a mut DrawList,
    pub text: &'a mut TextSystem,
    pub snapshot: &'a AppStateSnapshot,
    pub ime_texts: &'a HashMap<ImeFieldId, String>,
    pub focused_field: Option<ImeFieldId>,
    pub native_ime_overlay: bool,
    pub insets: MobileInsets,
    pub viewport_px: (u32, u32),
    pub scale: f32,
}

struct AuthBlockCtx<'a> {
    snapshot: &'a AppStateSnapshot,
    ime_texts: &'a HashMap<ImeFieldId, String>,
    focused_field: Option<ImeFieldId>,
    native_ime_overlay: bool,
    clip_top_px: f32,
    clip_bottom_px: f32,
    has_viewport: bool,
    x: f32,
    w: f32,
    s: f32,
}

/// Mobile `Auth` screen state machine and renderer.
#[derive(Clone, Debug)]
pub struct MobileAuthScreen {
    active_tab: AuthTab,
    local_error: Option<String>,
    probe_in_flight: bool,
    last_probed_url: Option<String>,
    user_edited_server_url: bool,
    submit_attempted: bool,
    password_visible: bool,
    scroll_y_px: f32,
    last_render_scroll_y_px: f32,
    content_base_height_px: f32,
    content_height_px: f32,
    viewport_height_px: f32,
    last_clip_top_px: f32,
    last_clip_bottom_px: f32,
    pending_scroll_field: Option<ImeFieldId>,
    needs_scroll_redraw: bool,
    last_require_invite_code: Option<bool>,
    last_mandatory_unsupported: bool,
    last_authenticating: bool,
    layout: MobileAuthLayout,
    hits: Vec<(GestureNodeId, Rect)>,
}

impl Default for MobileAuthScreen {
    fn default() -> Self {
        Self::new()
    }
}

impl MobileAuthScreen {
    #[must_use]
    pub fn new() -> Self {
        Self {
            active_tab: AuthTab::Login,
            local_error: None,
            probe_in_flight: false,
            last_probed_url: None,
            user_edited_server_url: false,
            submit_attempted: false,
            password_visible: false,
            scroll_y_px: 0.0,
            last_render_scroll_y_px: 0.0,
            content_base_height_px: 0.0,
            content_height_px: 0.0,
            viewport_height_px: 0.0,
            last_clip_top_px: 0.0,
            last_clip_bottom_px: 0.0,
            pending_scroll_field: None,
            needs_scroll_redraw: false,
            last_require_invite_code: None,
            last_mandatory_unsupported: false,
            last_authenticating: false,
            layout: MobileAuthLayout::default(),
            hits: Vec::with_capacity(12),
        }
    }

    #[must_use]
    pub const fn active_tab(&self) -> AuthTab {
        self.active_tab
    }

    pub fn set_tab(&mut self, tab: AuthTab) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.local_error = None;
            self.submit_attempted = false;
            self.scroll_y_px = 0.0;
        }
    }

    #[must_use]
    pub fn local_error(&self) -> Option<&str> {
        self.local_error.as_deref()
    }

    #[must_use]
    pub fn layout(&self) -> &MobileAuthLayout {
        &self.layout
    }

    /// Returns whether the invite code field is visible for the active tab and snapshot.
    ///
    /// - Always hidden on `AuthTab::Login`.
    /// - On `Guest` and `Register`: hidden when `server_info` reports
    ///   `require_invite_code == false`; shown otherwise.
    #[must_use]
    pub fn invite_field_visible(&self, snapshot: &AppStateSnapshot) -> bool {
        if self.active_tab == AuthTab::Login {
            return false;
        }
        match &snapshot.server_info {
            Some(info) => info.require_invite_code,
            None => true,
        }
    }

    /// Computes live `/server/info` probe status from the current server URL and snapshot.
    ///
    /// Returns `None` when the URL field is empty and the user has not attempted to submit
    /// yet, so an empty start screen does not show a red `Неверный URL` error.
    #[must_use]
    pub fn probe_status(
        &self,
        server_url: &str,
        snapshot: &AppStateSnapshot,
    ) -> Option<ServerProbeStatus> {
        if server_url.trim().is_empty() && !self.submit_attempted {
            return None;
        }
        if normalize_server_url(server_url).is_none() {
            return Some(ServerProbeStatus::InvalidUrl);
        }
        if self.probe_in_flight {
            return Some(ServerProbeStatus::Checking);
        }
        if snapshot.server_info.is_some() {
            return Some(ServerProbeStatus::Available);
        }
        if snapshot.auth_error.is_some() {
            return Some(ServerProbeStatus::Unavailable);
        }
        Some(ServerProbeStatus::Checking)
    }

    /// Synchronizes cached server/update metadata from the latest snapshot and
    /// prefills `AuthServerUrl` if not edited by the user yet.
    pub fn sync_from_snapshot(
        &mut self,
        snapshot: &AppStateSnapshot,
        ime_texts: &mut HashMap<ImeFieldId, String>,
    ) -> Option<CoreCommand> {
        self.last_require_invite_code =
            snapshot.server_info.as_ref().map(|i| i.require_invite_code);
        self.last_mandatory_unsupported =
            matches!(snapshot.update, UpdateUiState::MandatoryUnsupported { .. });
        self.last_authenticating = snapshot.auth_phase == AuthPhase::Authenticating;

        if snapshot.server_info.is_some() || snapshot.auth_error.is_some() {
            self.probe_in_flight = false;
        }

        if !self.user_edited_server_url {
            let current = ime_texts
                .get(&ImeFieldId::AuthServerUrl)
                .map(String::as_str)
                .unwrap_or("");
            if current.trim().is_empty() {
                let default_url = if snapshot.server_url.trim().is_empty() {
                    rudis_core::DEFAULT_SERVER_URL
                } else {
                    snapshot.server_url.trim()
                };
                ime_texts.insert(ImeFieldId::AuthServerUrl, default_url.to_owned());
            }
        }

        let current_url = ime_texts
            .get(&ImeFieldId::AuthServerUrl)
            .map(String::as_str)
            .unwrap_or("");
        if let Some(norm) = normalize_server_url(current_url)
            && self.last_probed_url.as_deref() != Some(norm.as_str())
            && snapshot.server_info.is_none()
        {
            self.last_probed_url = Some(norm.clone());
            self.probe_in_flight = true;
            return Some(CoreCommand::ProbeServerInfo { server_url: norm });
        }
        None
    }

    /// Handles text edits to `AuthServerUrl`, emitting a live `/server/info` probe
    /// when the normalized URL changes.
    pub fn on_server_url_edited(&mut self, raw_url: &str) -> Option<CoreCommand> {
        self.user_edited_server_url = true;
        self.submit_attempted = false;
        self.local_error = None;
        if let Some(norm) = normalize_server_url(raw_url) {
            if self.last_probed_url.as_deref() != Some(norm.as_str()) {
                self.last_probed_url = Some(norm.clone());
                self.probe_in_flight = true;
                return Some(CoreCommand::ProbeServerInfo { server_url: norm });
            }
        } else {
            self.probe_in_flight = false;
            self.last_probed_url = None;
        }
        None
    }

    pub fn clear_sensitive_fields(&mut self) {
        self.local_error = None;
        self.submit_attempted = false;
        self.password_visible = false;
        self.probe_in_flight = false;
    }

    /// Returns whether the invite code field is visible based on the last synced snapshot.
    #[must_use]
    pub fn is_invite_visible_cached(&self) -> bool {
        self.active_tab != AuthTab::Login && self.last_require_invite_code.unwrap_or(true)
    }

    /// Returns whether the invite code field is strictly required based on the last synced snapshot.
    #[must_use]
    pub fn is_invite_required_cached(&self) -> bool {
        self.active_tab != AuthTab::Login && self.last_require_invite_code.unwrap_or(false)
    }

    pub fn take_scroll_redraw_needed(&mut self) -> bool {
        std::mem::take(&mut self.needs_scroll_redraw)
    }

    fn field_rect_dp(&self, field: ImeFieldId) -> Option<Rect> {
        let r = match field {
            ImeFieldId::AuthServerUrl => Some(self.layout.server_url_rect),
            ImeFieldId::AuthDisplayName => self.layout.display_name_rect,
            ImeFieldId::AuthUsername => self.layout.username_rect,
            ImeFieldId::AuthPassword => self.layout.password_rect,
            ImeFieldId::AuthInviteCode => self.layout.invite_code_rect,
            _ => None,
        }?;
        (r.w > 0.0 && r.h > 0.0).then_some(r)
    }

    /// Adjusts vertical scroll so `field` stays visible below the status bar
    /// and above the software keyboard with a 16 dp margin.
    pub fn scroll_into_view(
        &mut self,
        field: ImeFieldId,
        insets: MobileInsets,
        scale: f32,
    ) -> bool {
        let s = safe_mobile_scale(scale);
        let Some(rect_dp) = self.field_rect_dp(field) else {
            self.pending_scroll_field = Some(field);
            return false;
        };
        if self.viewport_height_px <= 0.0 {
            self.pending_scroll_field = Some(field);
            return false;
        }
        self.pending_scroll_field = None;
        let effective_bottom_px = insets.ime_px.max(insets.bottom_px).max(0) as f32;
        if self.content_base_height_px > 0.0 {
            self.content_height_px = (self.content_base_height_px + effective_bottom_px).round();
        }
        let max_scroll = (self.content_height_px - self.viewport_height_px).max(0.0);
        let visible_top = (insets.top_px.max(0) as f32).round();
        let visible_bottom = (self.viewport_height_px - effective_bottom_px)
            .max(visible_top)
            .round();
        let margin_px = (16.0 * s).round();

        let delta_scroll = self.scroll_y_px - self.last_render_scroll_y_px;
        let top_px = (rect_dp.y * s).round() - delta_scroll;
        let bot_px = (rect_dp.bottom() * s).round() - delta_scroll;

        let prev = self.scroll_y_px;
        let mut next = prev;
        if bot_px + margin_px > visible_bottom {
            let need = (bot_px + margin_px) - visible_bottom;
            next = (prev + need).clamp(0.0, max_scroll).round();
            if top_px - (next - prev) < visible_top {
                let top_need = visible_top - top_px;
                next = (prev - top_need).clamp(0.0, max_scroll).round();
            }
        } else if top_px - margin_px < visible_top {
            let need = visible_top - (top_px - margin_px);
            next = (prev - need).clamp(0.0, max_scroll).round();
        }
        self.scroll_y_px = next;
        (next - prev).abs() > 0.5
    }

    pub fn on_logout(&mut self) {
        self.clear_sensitive_fields();
        self.user_edited_server_url = false;
        self.scroll_y_px = 0.0;
        self.last_render_scroll_y_px = 0.0;
        self.pending_scroll_field = None;
        self.needs_scroll_redraw = false;
    }

    pub fn scroll_by_px(&mut self, dy_px: f32) {
        if !dy_px.is_finite() {
            return;
        }
        let max_scroll = (self.content_height_px - self.viewport_height_px).max(0.0);
        self.scroll_y_px = (self.scroll_y_px + dy_px).clamp(0.0, max_scroll).round();
    }

    pub fn set_scroll_y_px(&mut self, pos_px: f32) {
        if !pos_px.is_finite() {
            return;
        }
        let max_scroll = (self.content_height_px - self.viewport_height_px).max(0.0);
        self.scroll_y_px = pos_px.clamp(0.0, max_scroll).round();
    }

    #[must_use]
    pub fn max_scroll_px(&self) -> i32 {
        (self.content_height_px - self.viewport_height_px)
            .max(0.0)
            .round() as i32
    }

    #[must_use]
    pub fn scroll_y_px(&self) -> f32 {
        self.scroll_y_px
    }

    #[must_use]
    pub fn hit_test(&self, x_px: f32, y_px: f32, scale: f32) -> GestureTarget {
        let s = safe_mobile_scale(scale);
        let x_dp = x_px / s;
        let y_dp = y_px / s;
        let in_clip = self.viewport_height_px <= 0.0
            || (y_px >= self.last_clip_top_px - 0.5 && y_px <= self.last_clip_bottom_px + 0.5);
        let tap = if in_clip {
            self.hits
                .iter()
                .rev()
                .find(|(_, r)| rect_contains(*r, x_dp, y_dp))
                .map(|(id, _)| *id)
        } else {
            None
        };
        GestureTarget {
            tap,
            drag: GestureDrag::Scroll(GestureNodeId(AUTH_NODE_MIN)),
            ..GestureTarget::default()
        }
    }

    pub fn handle_tap(
        &mut self,
        node_id: GestureNodeId,
        ime_texts: &HashMap<ImeFieldId, String>,
    ) -> AuthTapOutcome {
        match node_id {
            NODE_TAB_GUEST => {
                self.set_tab(AuthTab::Guest);
                AuthTapOutcome {
                    focus_field: Some(Some(ImeFieldId::AuthDisplayName)),
                    ..AuthTapOutcome::default()
                }
            }
            NODE_TAB_LOGIN => {
                self.set_tab(AuthTab::Login);
                AuthTapOutcome {
                    focus_field: Some(Some(ImeFieldId::AuthUsername)),
                    ..AuthTapOutcome::default()
                }
            }
            NODE_TAB_REGISTER => {
                self.set_tab(AuthTab::Register);
                AuthTapOutcome {
                    focus_field: Some(Some(ImeFieldId::AuthDisplayName)),
                    ..AuthTapOutcome::default()
                }
            }
            NODE_FIELD_SERVER => AuthTapOutcome {
                focus_field: Some(Some(ImeFieldId::AuthServerUrl)),
                ..AuthTapOutcome::default()
            },
            NODE_FIELD_DISPLAY_NAME => AuthTapOutcome {
                focus_field: Some(Some(ImeFieldId::AuthDisplayName)),
                ..AuthTapOutcome::default()
            },
            NODE_FIELD_USERNAME => AuthTapOutcome {
                focus_field: Some(Some(ImeFieldId::AuthUsername)),
                ..AuthTapOutcome::default()
            },
            NODE_FIELD_PASSWORD => AuthTapOutcome {
                focus_field: Some(Some(ImeFieldId::AuthPassword)),
                ..AuthTapOutcome::default()
            },
            NODE_FIELD_INVITE => AuthTapOutcome {
                focus_field: Some(Some(ImeFieldId::AuthInviteCode)),
                ..AuthTapOutcome::default()
            },
            NODE_TOGGLE_PASSWORD => {
                self.password_visible = !self.password_visible;
                AuthTapOutcome::default()
            }
            NODE_SUBMIT => {
                let cmd = self.validate_and_build_submit(ime_texts);
                AuthTapOutcome {
                    command: cmd,
                    focus_field: None,
                }
            }
            _ => AuthTapOutcome::default(),
        }
    }

    fn set_validation_error(&mut self, msg: &str) -> Option<CoreCommand> {
        self.local_error = Some(msg.to_owned());
        self.scroll_y_px = 0.0;
        self.pending_scroll_field = None;
        self.needs_scroll_redraw = true;
        None
    }

    fn shift_layout_y(&mut self, dy_dp: f32) {
        let shift = |r: &mut Rect| r.y += dy_dp;
        if let Some(r) = &mut self.layout.corrupted_secret_banner_rect {
            shift(r);
        }
        if let Some(r) = &mut self.layout.mandatory_update_banner_rect {
            shift(r);
        }
        if let Some(r) = &mut self.layout.error_banner_rect {
            shift(r);
        }
        shift(&mut self.layout.server_url_rect);
        for (_, r) in &mut self.layout.tab_rects {
            shift(r);
        }
        if let Some(r) = &mut self.layout.display_name_rect {
            shift(r);
        }
        if let Some(r) = &mut self.layout.username_rect {
            shift(r);
        }
        if let Some(r) = &mut self.layout.password_rect {
            shift(r);
        }
        if let Some(r) = &mut self.layout.password_toggle_rect {
            shift(r);
        }
        if let Some(r) = &mut self.layout.invite_code_rect {
            shift(r);
        }
        shift(&mut self.layout.submit_button_rect);
        for (_, r) in &mut self.hits {
            shift(r);
        }
    }

    /// Validates current form fields and returns a [`CoreCommand`] when valid.
    pub fn validate_and_build_submit(
        &mut self,
        ime_texts: &HashMap<ImeFieldId, String>,
    ) -> Option<CoreCommand> {
        if self.last_authenticating {
            return None;
        }
        if self.last_mandatory_unsupported {
            return self.set_validation_error("Требуется обновление приложения");
        }
        self.submit_attempted = true;
        let get = |id: ImeFieldId| -> &str { ime_texts.get(&id).map(String::as_str).unwrap_or("") };
        let Some(server_url) = normalize_server_url(get(ImeFieldId::AuthServerUrl)) else {
            return self
                .set_validation_error("Введите корректный адрес сервера (http:// или https://)");
        };

        let invite_required = self.last_require_invite_code.unwrap_or(false);
        let invite_visible =
            self.active_tab != AuthTab::Login && self.last_require_invite_code.unwrap_or(true);
        let invite_trimmed = get(ImeFieldId::AuthInviteCode).trim();

        match self.active_tab {
            AuthTab::Guest => {
                let nick = get(ImeFieldId::AuthDisplayName).trim();
                if invite_visible && invite_required && invite_trimmed.is_empty() {
                    return self.set_validation_error("Введите код-приглашение сервера");
                }
                if nick.is_empty() {
                    return self.set_validation_error("Введите ваше имя");
                }
                self.local_error = None;
                Some(CoreCommand::GuestLogin {
                    server_url,
                    display_name: nick.to_owned(),
                    invite_code: optional_non_empty(invite_visible, invite_trimmed),
                })
            }
            AuthTab::Login => {
                let user = get(ImeFieldId::AuthUsername).trim();
                let pass = get(ImeFieldId::AuthPassword);
                if user.is_empty() {
                    return self.set_validation_error("Введите логин");
                }
                if pass.trim().is_empty() {
                    return self.set_validation_error("Введите пароль");
                }
                self.local_error = None;
                Some(CoreCommand::Login {
                    server_url,
                    username: user.to_owned(),
                    password: pass.to_owned(),
                })
            }
            AuthTab::Register => {
                let nick = get(ImeFieldId::AuthDisplayName).trim();
                let user = get(ImeFieldId::AuthUsername).trim();
                let pass = get(ImeFieldId::AuthPassword);
                if invite_visible && invite_required && invite_trimmed.is_empty() {
                    return self.set_validation_error("Введите код-приглашение сервера");
                }
                if nick.is_empty() {
                    return self.set_validation_error("Введите отображаемое имя");
                }
                if user.is_empty() {
                    return self.set_validation_error("Введите логин");
                }
                if pass.trim().is_empty() {
                    return self.set_validation_error("Введите пароль");
                }
                self.local_error = None;
                Some(CoreCommand::Register {
                    server_url,
                    username: user.to_owned(),
                    display_name: nick.to_owned(),
                    password: pass.to_owned(),
                    invite_code: optional_non_empty(invite_visible, invite_trimmed),
                })
            }
        }
    }

    /// Renders the mobile `Auth` screen into `list` and records hit-test & IME layout rects.
    pub fn render(&mut self, args: AuthRenderArgs<'_>) {
        let s = safe_mobile_scale(args.scale);
        let vw_dp = args.viewport_px.0 as f32 / s;
        let vh_dp = args.viewport_px.1 as f32 / s;
        self.viewport_height_px = args.viewport_px.1 as f32;
        self.last_require_invite_code = args
            .snapshot
            .server_info
            .as_ref()
            .map(|i| i.require_invite_code);
        self.hits.clear();
        self.layout = MobileAuthLayout::default();

        args.list
            .rounded_rect(Rect::new(0.0, 0.0, vw_dp, vh_dp), [0.0; 4], palette::BG);

        let pad = 20.0_f32;
        let content_w = (vw_dp - pad * 2.0).max(160.0);
        let top_inset_dp = (args.insets.top_px.max(0) as f32 / s).round();
        let bottom_inset_dp =
            (args.insets.bottom_px.max(args.insets.ime_px).max(0) as f32 / s).round();
        let scroll_dp = self.scroll_y_px.round() / s;
        self.last_render_scroll_y_px = self.scroll_y_px.round();
        self.last_clip_top_px = (args.insets.top_px.max(0) as f32).round();
        self.last_clip_bottom_px = (self.viewport_height_px
            - args.insets.ime_px.max(args.insets.bottom_px).max(0) as f32)
            .max(self.last_clip_top_px)
            .round();
        let clip_top_dp = self.last_clip_top_px / s;
        let clip_h_dp = ((self.last_clip_bottom_px - self.last_clip_top_px).max(0.0)) / s;
        let bctx = AuthBlockCtx {
            snapshot: args.snapshot,
            ime_texts: args.ime_texts,
            focused_field: args.focused_field,
            native_ime_overlay: args.native_ime_overlay,
            clip_top_px: self.last_clip_top_px,
            clip_bottom_px: self.last_clip_bottom_px,
            has_viewport: self.viewport_height_px > 0.0,
            x: pad,
            w: content_w,
            s,
        };

        args.list
            .push_clip(Rect::new(0.0, clip_top_dp, vw_dp, clip_h_dp));
        let mut cy = (top_inset_dp + 32.0 - scroll_dp).round();
        cy = self.draw_brand_header(args.list, args.text, pad, content_w, cy, s);
        cy = self.draw_banners(args.list, args.text, &bctx, cy);
        cy = self.draw_server_url_block(args.list, args.text, &bctx, cy);
        cy = self.draw_tabs(args.list, args.text, pad, content_w, cy, s);
        cy = self.draw_tab_fields(args.list, args.text, &bctx, cy);
        cy = self.draw_submit_and_footer(args.list, args.text, &bctx, cy);
        args.list.pop_clip();

        self.content_base_height_px = (((cy + scroll_dp) + 16.0) * s).round();
        let total_dp = (cy + scroll_dp) + bottom_inset_dp + 16.0;
        self.content_height_px = (total_dp * s).round();
        let max_scroll = (self.content_height_px - self.viewport_height_px).max(0.0);
        let old_scroll = self.last_render_scroll_y_px;
        if self.scroll_y_px > max_scroll {
            self.scroll_y_px = max_scroll.round();
        }
        if let Some(field) = self.pending_scroll_field.take() {
            let _ = self.scroll_into_view(field, args.insets, s);
        }
        let delta_scroll_px = self.scroll_y_px - old_scroll;
        if delta_scroll_px.abs() > 0.5 {
            self.shift_layout_y(-delta_scroll_px / s);
            self.last_render_scroll_y_px = self.scroll_y_px.round();
            self.needs_scroll_redraw = true;
        }
    }

    fn draw_brand_header(
        &self,
        list: &mut DrawList,
        text: &mut TextSystem,
        x: f32,
        w: f32,
        cy: f32,
        s: f32,
    ) -> f32 {
        let badge_size = 56.0;
        let badge_x = x + ((w - badge_size) * 0.5).max(0.0);
        let badge_rect = snap_rect(Rect::new(badge_x, cy, badge_size, badge_size), s);
        list.rounded_rect(badge_rect, [14.0; 4], palette::ACCENT);

        let mut glyph = Paragraph::new(Wrap::Words);
        glyph.push("R", TextStyle::sans_bold(26.0, palette::TEXT));
        glyph.layout(text, badge_size, s);
        let gx = round_px(
            badge_rect.x + ((badge_rect.w - glyph.max_line_width_px() / s) * 0.5).max(0.0),
            s,
        ) / s;
        let gy = round_px(
            badge_rect.y + ((badge_rect.h - glyph.height_dp()) * 0.5).max(0.0),
            s,
        ) / s;
        text.draw_paragraph(list, &glyph, gx, gy);

        let title_y = cy + badge_size + 14.0;
        let mut title = Paragraph::new(Wrap::Words);
        title.push("Rudis", TextStyle::sans_bold(24.0, palette::TEXT));
        title.layout(text, w, s);
        let tx = round_px(x + ((w - title.max_line_width_px() / s) * 0.5).max(0.0), s) / s;
        text.draw_paragraph(list, &title, tx, round_px(title_y, s) / s);

        let sub_y = title_y + title.height_dp().ceil() + 4.0;
        let mut sub = Paragraph::new(Wrap::Words);
        sub.push(
            "Быстрый мессенджер и звонки",
            TextStyle::sans(13.0, palette::TEXT_MUTED),
        );
        sub.layout(text, w, s);
        let sx = round_px(x + ((w - sub.max_line_width_px() / s) * 0.5).max(0.0), s) / s;
        text.draw_paragraph(list, &sub, sx, round_px(sub_y, s) / s);

        (sub_y + sub.height_dp().ceil() + 22.0).round()
    }

    fn draw_banners(
        &mut self,
        list: &mut DrawList,
        text: &mut TextSystem,
        bctx: &AuthBlockCtx<'_>,
        mut cy: f32,
    ) -> f32 {
        let (snapshot, x, w, s) = (bctx.snapshot, bctx.x, bctx.w, bctx.s);
        if let UpdateUiState::MandatoryUnsupported {
            current_version,
            latest_version,
            ..
        } = &snapshot.update
        {
            let body = format!(
                "Текущая версия {current_version} не поддерживается сервером. Обновите Rudis до {latest_version}."
            );
            let rect = draw_banner_box(
                list,
                text,
                Rect::new(x, cy, w, 0.0),
                "Требуется обновление приложения",
                &body,
                palette::ERROR,
                s,
            );
            self.layout.mandatory_update_banner_rect = Some(rect);
            cy = (rect.bottom() + 12.0).round();
        }

        if let Some(warning) = snapshot
            .secret_store_warning
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            let rect = draw_banner_box(
                list,
                text,
                Rect::new(x, cy, w, 0.0),
                "Хранилище сессии повреждено",
                warning,
                palette::WARNING,
                s,
            );
            self.layout.corrupted_secret_banner_rect = Some(rect);
            cy = (rect.bottom() + 12.0).round();
        }

        let err = self
            .local_error
            .as_deref()
            .filter(|e| !e.trim().is_empty())
            .or_else(|| {
                snapshot
                    .auth_error
                    .as_deref()
                    .filter(|e| !e.trim().is_empty())
            });
        if let Some(err_msg) = err {
            let rect = draw_banner_box(
                list,
                text,
                Rect::new(x, cy, w, 0.0),
                "Не удалось войти",
                err_msg,
                palette::ERROR,
                s,
            );
            self.layout.error_banner_rect = Some(rect);
            cy = (rect.bottom() + 12.0).round();
        }

        cy
    }

    fn draw_server_url_block(
        &mut self,
        list: &mut DrawList,
        text: &mut TextSystem,
        bctx: &AuthBlockCtx<'_>,
        cy: f32,
    ) -> f32 {
        let server_url = bctx
            .ime_texts
            .get(&ImeFieldId::AuthServerUrl)
            .map(String::as_str)
            .unwrap_or("");
        let rect = draw_labeled_field(
            list,
            text,
            FieldDrawArgs {
                x: bctx.x,
                y: cy,
                w: bctx.w,
                label: "Адрес сервера",
                value: server_url,
                placeholder: "https://rudis.example.com",
                masked: false,
                focused: bctx.focused_field == Some(ImeFieldId::AuthServerUrl),
                native_ime_overlay: bctx.native_ime_overlay,
                clip_top_px: bctx.clip_top_px,
                clip_bottom_px: bctx.clip_bottom_px,
                has_viewport: bctx.has_viewport,
                right_inset: 0.0,
                scale: bctx.s,
            },
        );
        self.layout.server_url_rect = rect;
        self.hits.push((NODE_FIELD_SERVER, rect));

        let status = self.probe_status(server_url, bctx.snapshot);
        self.layout.probe_status = status;
        if let Some(status) = status {
            let status_color = match status {
                ServerProbeStatus::Available => palette::SUCCESS,
                ServerProbeStatus::Checking => palette::TEXT_MUTED,
                ServerProbeStatus::Unavailable | ServerProbeStatus::InvalidUrl => palette::ERROR,
            };
            let status_y = rect.bottom() + 8.0;
            let mut st = Paragraph::new(Wrap::Words);
            st.push(status.label(), TextStyle::sans(12.5, status_color));
            st.layout(text, bctx.w, bctx.s);
            text.draw_paragraph(
                list,
                &st,
                round_px(bctx.x, bctx.s) / bctx.s,
                round_px(status_y, bctx.s) / bctx.s,
            );

            (status_y + st.height_dp().ceil() + 16.0).round()
        } else {
            (rect.bottom() + 16.0).round()
        }
    }

    fn draw_tabs(
        &mut self,
        list: &mut DrawList,
        text: &mut TextSystem,
        x: f32,
        w: f32,
        cy: f32,
        s: f32,
    ) -> f32 {
        let track_h = 40.0;
        let track = snap_rect(Rect::new(x, cy, w, track_h), s);
        list.rounded_rect(track, [10.0; 4], palette::BG_PANEL);
        list.rounded_rect_border(track, [10.0; 4], 1.0, palette::BORDER);

        let inset = 3.0;
        let inner_w = (w - inset * 2.0).max(0.0);
        let tab_w = inner_w / 3.0;
        let tab_h = track_h - inset * 2.0;
        let tabs = [
            (AuthTab::Guest, NODE_TAB_GUEST),
            (AuthTab::Login, NODE_TAB_LOGIN),
            (AuthTab::Register, NODE_TAB_REGISTER),
        ];

        for (idx, (tab, node_id)) in tabs.into_iter().enumerate() {
            let tx = x + inset + tab_w * idx as f32;
            let tab_rect = snap_rect(Rect::new(tx, cy + inset, tab_w, tab_h), s);
            self.layout.tab_rects[idx] = (tab, tab_rect);
            self.hits.push((node_id, tab_rect));

            let is_active = self.active_tab == tab;
            if is_active {
                list.rounded_rect(tab_rect, [8.0; 4], palette::ACCENT);
            }
            let color = if is_active {
                palette::TEXT
            } else {
                palette::TEXT_SECONDARY
            };
            let mut label = Paragraph::new(Wrap::Words);
            label.push(tab.label(), TextStyle::sans_bold(13.0, color));
            label.layout(text, tab_rect.w, s);
            let lx = round_px(
                tab_rect.x + ((tab_rect.w - label.max_line_width_px() / s) * 0.5).max(0.0),
                s,
            ) / s;
            let ly = round_px(
                tab_rect.y + ((tab_rect.h - label.height_dp()) * 0.5).max(0.0),
                s,
            ) / s;
            text.draw_paragraph(list, &label, lx, ly);
        }

        (track.bottom() + 18.0).round()
    }

    fn draw_tab_fields(
        &mut self,
        list: &mut DrawList,
        text: &mut TextSystem,
        bctx: &AuthBlockCtx<'_>,
        mut cy: f32,
    ) -> f32 {
        let (x, w, s) = (bctx.x, bctx.w, bctx.s);
        let snapshot = bctx.snapshot;
        let focused_field = bctx.focused_field;
        let get =
            |id: ImeFieldId| -> &str { bctx.ime_texts.get(&id).map(String::as_str).unwrap_or("") };

        if matches!(self.active_tab, AuthTab::Guest | AuthTab::Register) {
            let rect = draw_labeled_field(
                list,
                text,
                FieldDrawArgs {
                    x,
                    y: cy,
                    w,
                    label: "Имя",
                    value: get(ImeFieldId::AuthDisplayName),
                    placeholder: "Как к вам обращаться",
                    masked: false,
                    focused: focused_field == Some(ImeFieldId::AuthDisplayName),
                    native_ime_overlay: bctx.native_ime_overlay,
                    clip_top_px: bctx.clip_top_px,
                    clip_bottom_px: bctx.clip_bottom_px,
                    has_viewport: bctx.has_viewport,
                    right_inset: 0.0,
                    scale: s,
                },
            );
            self.layout.display_name_rect = Some(rect);
            self.hits.push((NODE_FIELD_DISPLAY_NAME, rect));
            cy = (rect.bottom() + 14.0).round();
        }

        if matches!(self.active_tab, AuthTab::Login | AuthTab::Register) {
            let user_rect = draw_labeled_field(
                list,
                text,
                FieldDrawArgs {
                    x,
                    y: cy,
                    w,
                    label: "Логин",
                    value: get(ImeFieldId::AuthUsername),
                    placeholder: "Ваш логин",
                    masked: false,
                    focused: focused_field == Some(ImeFieldId::AuthUsername),
                    native_ime_overlay: bctx.native_ime_overlay,
                    clip_top_px: bctx.clip_top_px,
                    clip_bottom_px: bctx.clip_bottom_px,
                    has_viewport: bctx.has_viewport,
                    right_inset: 0.0,
                    scale: s,
                },
            );
            self.layout.username_rect = Some(user_rect);
            self.hits.push((NODE_FIELD_USERNAME, user_rect));
            cy = (user_rect.bottom() + 14.0).round();

            let pass_rect = draw_labeled_field(
                list,
                text,
                FieldDrawArgs {
                    x,
                    y: cy,
                    w,
                    label: "Пароль",
                    value: get(ImeFieldId::AuthPassword),
                    placeholder: "Пароль",
                    masked: !self.password_visible,
                    focused: focused_field == Some(ImeFieldId::AuthPassword),
                    native_ime_overlay: bctx.native_ime_overlay,
                    clip_top_px: bctx.clip_top_px,
                    clip_bottom_px: bctx.clip_bottom_px,
                    has_viewport: bctx.has_viewport,
                    right_inset: 78.0,
                    scale: s,
                },
            );
            self.layout.password_rect = Some(pass_rect);
            self.hits.push((NODE_FIELD_PASSWORD, pass_rect));

            let eye_w = 76.0;
            let eye_rect = snap_rect(
                Rect::new(
                    (pass_rect.right() - eye_w - 4.0).max(pass_rect.x),
                    pass_rect.y,
                    eye_w,
                    pass_rect.h,
                ),
                s,
            );
            self.layout.password_toggle_rect = Some(eye_rect);
            self.hits.push((NODE_TOGGLE_PASSWORD, eye_rect));
            let mut eye = Paragraph::new(Wrap::Words);
            eye.push(
                if self.password_visible {
                    "Скрыть"
                } else {
                    "Показать"
                },
                TextStyle::sans(11.5, palette::TEXT_MUTED).ellipsis(),
            );
            eye.layout(text, eye_rect.w, s);
            let ex = round_px(
                eye_rect.x + ((eye_rect.w - eye.max_line_width_px() / s) * 0.5).max(0.0),
                s,
            ) / s;
            let ey = round_px(
                eye_rect.y + ((eye_rect.h - eye.height_dp()) * 0.5).max(0.0),
                s,
            ) / s;
            text.draw_paragraph(list, &eye, ex, ey);
            cy = (pass_rect.bottom() + 14.0).round();
        }

        if self.invite_field_visible(snapshot) {
            let invite_rect = draw_labeled_field(
                list,
                text,
                FieldDrawArgs {
                    x,
                    y: cy,
                    w,
                    label: "Код-приглашение",
                    value: get(ImeFieldId::AuthInviteCode),
                    placeholder: "Например, HOME-2026",
                    masked: false,
                    focused: focused_field == Some(ImeFieldId::AuthInviteCode),
                    native_ime_overlay: bctx.native_ime_overlay,
                    clip_top_px: bctx.clip_top_px,
                    clip_bottom_px: bctx.clip_bottom_px,
                    has_viewport: bctx.has_viewport,
                    right_inset: 0.0,
                    scale: s,
                },
            );
            self.layout.invite_code_rect = Some(invite_rect);
            self.hits.push((NODE_FIELD_INVITE, invite_rect));
            cy = (invite_rect.bottom() + 14.0).round();
        }

        cy
    }

    fn draw_submit_and_footer(
        &mut self,
        list: &mut DrawList,
        text: &mut TextSystem,
        bctx: &AuthBlockCtx<'_>,
        cy: f32,
    ) -> f32 {
        let (snapshot, x, w, s) = (bctx.snapshot, bctx.x, bctx.w, bctx.s);
        let btn_y = (cy + 8.0).round();
        let btn_rect = snap_rect(Rect::new(x, btn_y, w, 48.0), s);
        self.layout.submit_button_rect = btn_rect;
        self.hits.push((NODE_SUBMIT, btn_rect));

        let disabled = self.last_authenticating || self.last_mandatory_unsupported;
        let fill = if disabled {
            palette::BTN_NEUTRAL
        } else {
            palette::ACCENT
        };
        list.rounded_rect(btn_rect, [12.0; 4], fill);

        let label_str = if snapshot.auth_phase == AuthPhase::Authenticating {
            "Подключение..."
        } else {
            match self.active_tab {
                AuthTab::Guest => "Войти как гость",
                AuthTab::Login => "Войти",
                AuthTab::Register => "Создать аккаунт",
            }
        };
        let mut lbl = Paragraph::new(Wrap::Words);
        lbl.push(label_str, TextStyle::sans_bold(15.0, palette::TEXT));
        lbl.layout(text, btn_rect.w, s);
        let lx = round_px(
            btn_rect.x + ((btn_rect.w - lbl.max_line_width_px() / s) * 0.5).max(0.0),
            s,
        ) / s;
        let ly = round_px(
            btn_rect.y + ((btn_rect.h - lbl.height_dp()) * 0.5).max(0.0),
            s,
        ) / s;
        text.draw_paragraph(list, &lbl, lx, ly);

        let footer_y = (btn_rect.bottom() + 28.0).round();
        let version = format!("Rudis · v{}", env!("CARGO_PKG_VERSION"));
        let mut ver = Paragraph::new(Wrap::Words);
        ver.push(&version, TextStyle::sans(12.0, palette::TEXT_MUTED));
        ver.layout(text, w, s);
        let vx = round_px(x + ((w - ver.max_line_width_px() / s) * 0.5).max(0.0), s) / s;
        text.draw_paragraph(list, &ver, vx, round_px(footer_y, s) / s);

        (footer_y + ver.height_dp().ceil()).round()
    }

    /// Collects native Android `EditText` overlay descriptors for the visible `Auth` fields.
    #[must_use]
    pub fn collect_ime_fields(
        &self,
        snapshot: &AppStateSnapshot,
        ime_texts: &HashMap<ImeFieldId, String>,
        focused: Option<ImeFieldId>,
        scale: f32,
    ) -> Vec<ImeFieldSpec> {
        let s = safe_mobile_scale(scale);
        let get = |id: ImeFieldId| -> &str { ime_texts.get(&id).map(String::as_str).unwrap_or("") };
        let h_px = (COMPOSER_MIN_HEIGHT_DP * s).round() as i32;
        let to_px = |r: Rect| r.scaled(s).snapped();

        let password_rect_px = match (self.layout.password_rect, self.layout.password_toggle_rect) {
            (Some(pass_r), Some(eye_r)) => {
                let w = (eye_r.x - pass_r.x).clamp(0.0, pass_r.w);
                let mut rect_px = to_px(Rect::new(pass_r.x, pass_r.y, w, pass_r.h));
                let eye_left_px = (eye_r.x * s).round();
                if rect_px.x + rect_px.w > eye_left_px {
                    rect_px.w = (eye_left_px - rect_px.x).max(0.0);
                }
                rect_px
            }
            (Some(pass_r), None) => to_px(pass_r),
            _ => Rect::new(0.0, 0.0, 0.0, 0.0),
        };

        let mut fields = if matches!(self.active_tab, AuthTab::Login | AuthTab::Register) {
            let mut auth_fields = ImeController::build_auth_autofill_fields(&AuthImeLayout {
                server_url_rect: to_px(self.layout.server_url_rect),
                username_rect: to_px(
                    self.layout
                        .username_rect
                        .unwrap_or(Rect::new(0.0, 0.0, 0.0, 0.0)),
                ),
                password_rect: password_rect_px,
                server_url: get(ImeFieldId::AuthServerUrl),
                username: get(ImeFieldId::AuthUsername),
                password: get(ImeFieldId::AuthPassword),
                is_register: self.active_tab == AuthTab::Register,
                focused,
                scale: s,
            });
            let password_next = self.active_tab == AuthTab::Register
                && self.invite_field_visible(snapshot)
                && get(ImeFieldId::AuthInviteCode).trim().is_empty();
            for field in &mut auth_fields {
                if field.id == ImeFieldId::AuthPassword {
                    if self.password_visible {
                        field.input_type = ImeInputType::VisiblePassword;
                    }
                    field.ime_action = if password_next {
                        ImeAction::Next
                    } else {
                        ImeAction::Done
                    };
                }
            }
            auth_fields
        } else {
            let server_rect = to_px(self.layout.server_url_rect);
            if server_rect.w > 0.0 && server_rect.h > 0.0 {
                vec![ImeFieldSpec {
                    id: ImeFieldId::AuthServerUrl,
                    layer: ImeLayer::Screen(ScreenId::Auth),
                    rect_px: server_rect,
                    text: get(ImeFieldId::AuthServerUrl).to_owned(),
                    placeholder: "https://rudis.example.com".to_owned(),
                    input_type: ImeInputType::Url,
                    ime_action: ImeAction::Next,
                    autofill_hint: AutofillHint::None,
                    focused: focused == Some(ImeFieldId::AuthServerUrl),
                    multiline: false,
                    min_height_px: h_px,
                    max_height_px: h_px,
                }]
            } else {
                Vec::new()
            }
        };

        if let Some(name_rect) = self.layout.display_name_rect {
            let rect_px = to_px(name_rect);
            if rect_px.w > 0.0 && rect_px.h > 0.0 {
                let name_action = if self.active_tab == AuthTab::Register {
                    ImeAction::Next
                } else {
                    ImeAction::Done
                };
                fields.push(ImeFieldSpec {
                    id: ImeFieldId::AuthDisplayName,
                    layer: ImeLayer::Screen(ScreenId::Auth),
                    rect_px,
                    text: get(ImeFieldId::AuthDisplayName).to_owned(),
                    placeholder: "Как к вам обращаться".to_owned(),
                    input_type: ImeInputType::Text,
                    ime_action: name_action,
                    autofill_hint: AutofillHint::None,
                    focused: focused == Some(ImeFieldId::AuthDisplayName),
                    multiline: false,
                    min_height_px: h_px,
                    max_height_px: h_px,
                });
            }
        }

        if self.invite_field_visible(snapshot)
            && let Some(invite_rect) = self.layout.invite_code_rect
        {
            let rect_px = to_px(invite_rect);
            if rect_px.w > 0.0 && rect_px.h > 0.0 {
                fields.push(ImeFieldSpec {
                    id: ImeFieldId::AuthInviteCode,
                    layer: ImeLayer::Screen(ScreenId::Auth),
                    rect_px,
                    text: get(ImeFieldId::AuthInviteCode).to_owned(),
                    placeholder: "Например, HOME-2026".to_owned(),
                    input_type: ImeInputType::Text,
                    ime_action: ImeAction::Done,
                    autofill_hint: AutofillHint::None,
                    focused: focused == Some(ImeFieldId::AuthInviteCode),
                    multiline: false,
                    min_height_px: h_px,
                    max_height_px: h_px,
                });
            }
        }

        let clip_top = self.last_clip_top_px;
        let clip_bottom = self.last_clip_bottom_px;
        let has_viewport = self.viewport_height_px > 0.0;
        fields.retain(|f| {
            let r = f.rect_px;
            if !r.x.is_finite()
                || !r.y.is_finite()
                || !r.w.is_finite()
                || !r.h.is_finite()
                || r.w <= 0.0
                || r.h <= 0.0
            {
                return false;
            }
            if has_viewport && (r.y < clip_top - 0.5 || r.y + r.h > clip_bottom + 0.5) {
                return false;
            }
            true
        });

        fields
    }
}

struct FieldDrawArgs<'a> {
    x: f32,
    y: f32,
    w: f32,
    label: &'a str,
    value: &'a str,
    placeholder: &'a str,
    masked: bool,
    focused: bool,
    native_ime_overlay: bool,
    clip_top_px: f32,
    clip_bottom_px: f32,
    has_viewport: bool,
    right_inset: f32,
    scale: f32,
}

fn draw_labeled_field(list: &mut DrawList, text: &mut TextSystem, args: FieldDrawArgs<'_>) -> Rect {
    let s = args.scale;
    let mut lbl = Paragraph::new(Wrap::Words);
    lbl.push(
        args.label,
        TextStyle::sans_bold(12.5, palette::TEXT_SECONDARY),
    );
    lbl.layout(text, args.w, s);
    text.draw_paragraph(list, &lbl, round_px(args.x, s) / s, round_px(args.y, s) / s);

    let box_y = (args.y + lbl.height_dp().ceil() + 6.0).round();
    let box_rect = snap_rect(Rect::new(args.x, box_y, args.w, COMPOSER_MIN_HEIGHT_DP), s);
    list.rounded_rect(box_rect, [10.0; 4], palette::BG_PANEL);
    let border = if args.focused {
        palette::ACCENT_FOCUS
    } else {
        palette::BORDER
    };
    list.rounded_rect_border(box_rect, [10.0; 4], 1.0, border);

    let r_px = box_rect.scaled(s).snapped();
    let in_ime_clip = !args.has_viewport
        || (r_px.y >= args.clip_top_px - 0.5 && r_px.y + r_px.h <= args.clip_bottom_px + 0.5);
    if args.native_ime_overlay && in_ime_clip {
        return box_rect;
    }

    let display_text = if args.value.is_empty() {
        args.placeholder.to_owned()
    } else if args.masked {
        "•".repeat(args.value.chars().count().min(32))
    } else {
        truncate_chars(args.value, 48)
    };
    let text_color = if args.value.is_empty() {
        palette::TEXT_MUTED
    } else {
        palette::TEXT
    };
    let mut val = Paragraph::new(Wrap::Words);
    val.push(&display_text, TextStyle::sans(14.5, text_color).ellipsis());
    val.layout(text, (box_rect.w - 24.0 - args.right_inset).max(40.0), s);
    let vx = round_px(box_rect.x + 12.0, s) / s;
    let vy = round_px(
        box_rect.y + ((box_rect.h - val.height_dp()) * 0.5).max(0.0),
        s,
    ) / s;
    text.draw_paragraph(list, &val, vx, vy);
    box_rect
}

fn draw_banner_box(
    list: &mut DrawList,
    text: &mut TextSystem,
    bounds: Rect,
    title: &str,
    body: &str,
    accent: rudis_draw::Color,
    s: f32,
) -> Rect {
    let pad = 12.0;
    let inner_w = (bounds.w - pad * 2.0).max(60.0);

    let mut title_p = Paragraph::new(Wrap::Words);
    title_p.push(title, TextStyle::sans_bold(13.5, accent));
    title_p.layout(text, inner_w, s);

    let mut body_p = Paragraph::new(Wrap::Words);
    body_p.push(body, TextStyle::sans(12.5, palette::TEXT));
    body_p.layout(text, inner_w, s);

    let h = (pad * 2.0 + title_p.height_dp().ceil() + 4.0 + body_p.height_dp().ceil()).round();
    let rect = snap_rect(Rect::new(bounds.x, bounds.y, bounds.w, h), s);
    list.rounded_rect(rect, [10.0; 4], accent.with_alpha(0.14));
    list.rounded_rect_border(rect, [10.0; 4], 1.0, accent.with_alpha(0.5));

    let tx = round_px(rect.x + pad, s) / s;
    let ty = round_px(rect.y + pad, s) / s;
    text.draw_paragraph(list, &title_p, tx, ty);
    let by = round_px(rect.y + pad + title_p.height_dp().ceil() + 4.0, s) / s;
    text.draw_paragraph(list, &body_p, tx, by);
    rect
}

fn optional_non_empty(visible: bool, trimmed: &str) -> Option<String> {
    if visible && !trimmed.is_empty() {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use rudis_proto::ServerInfoDto;

    use super::*;
    use crate::avatar_cache::AvatarTextureCache;
    use crate::call_panel::VideoTexturePool;
    use crate::mobile::gesture::{TouchAction, TouchInput};
    use crate::mobile::{MobileFrameCtx, MobileUi};

    fn server_info(require_invite_code: bool) -> ServerInfoDto {
        ServerInfoDto {
            server_name: "Home Rudis".to_owned(),
            require_invite_code,
            allow_guest_join: true,
            max_attachment_bytes: 25 * 1024 * 1024,
            proto_version: 1,
        }
    }

    fn run_frame(ui: &mut MobileUi, snapshot: &AppStateSnapshot) -> crate::mobile::MobileOutput {
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();
        ui.frame(MobileFrameCtx {
            snapshot,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (824, 1830),
            scale: 2.0,
            frame_time_nanos: 10_000_000,
        })
    }

    fn tap_dp_center(ui: &mut MobileUi, rect_dp: Rect, scale: f32, t0: u64) {
        let cx = (rect_dp.x + rect_dp.w * 0.5) * scale;
        let cy = (rect_dp.y + rect_dp.h * 0.5) * scale;
        ui.on_touch(TouchInput {
            action: TouchAction::Down,
            pointer_id: 0,
            x: cx,
            y: cy,
            time_nanos: t0,
        });
        ui.on_touch(TouchInput {
            action: TouchAction::Up,
            pointer_id: 0,
            x: cx,
            y: cy,
            time_nanos: t0 + 20_000_000,
        });
    }

    #[test]
    fn test_auth_invite_field_hidden_on_login_and_when_not_required() {
        let mut ui = MobileUi::new();
        let snap_req = AppStateSnapshot {
            auth_phase: AuthPhase::LoggedOut,
            server_info: Some(server_info(true)),
            ..AppStateSnapshot::default()
        };

        // Login tab: invite field must be hidden even when server requires invite.
        ui.auth_mut().set_tab(AuthTab::Login);
        let out = run_frame(&mut ui, &snap_req);
        assert!(!ui.auth().invite_field_visible(&snap_req));
        assert!(ui.auth().layout().invite_code_rect.is_none());
        assert!(
            !out.ime_fields
                .iter()
                .any(|f| f.id == ImeFieldId::AuthInviteCode)
        );

        // Register tab with require_invite_code == true: invite field is visible.
        ui.auth_mut().set_tab(AuthTab::Register);
        let out = run_frame(&mut ui, &snap_req);
        assert!(ui.auth().invite_field_visible(&snap_req));
        assert!(ui.auth().layout().invite_code_rect.is_some());
        assert!(
            out.ime_fields
                .iter()
                .any(|f| f.id == ImeFieldId::AuthInviteCode)
        );

        // Register & Guest tabs with require_invite_code == false: invite field is hidden.
        let snap_no_req = AppStateSnapshot {
            auth_phase: AuthPhase::LoggedOut,
            server_info: Some(server_info(false)),
            ..AppStateSnapshot::default()
        };
        let out = run_frame(&mut ui, &snap_no_req);
        assert!(!ui.auth().invite_field_visible(&snap_no_req));
        assert!(ui.auth().layout().invite_code_rect.is_none());
        assert!(
            !out.ime_fields
                .iter()
                .any(|f| f.id == ImeFieldId::AuthInviteCode)
        );

        ui.auth_mut().set_tab(AuthTab::Guest);
        let out = run_frame(&mut ui, &snap_no_req);
        assert!(!ui.auth().invite_field_visible(&snap_no_req));
        assert!(
            !out.ime_fields
                .iter()
                .any(|f| f.id == ImeFieldId::AuthInviteCode)
        );
    }

    #[test]
    fn test_auth_renders_corrupted_secret_and_mandatory_update_banners() {
        let mut ui = MobileUi::new();
        let snapshot = AppStateSnapshot {
            auth_phase: AuthPhase::LoggedOut,
            secret_store_warning: Some(
                "Ключ Android Keystore сброшен. Войдите в аккаунт заново.".to_owned(),
            ),
            update: UpdateUiState::MandatoryUnsupported {
                current_version: "0.2.0".to_owned(),
                latest_version: "0.3.0".to_owned(),
                min_supported_version: Some("0.3.0".to_owned()),
                release_notes: None,
                source_host: "rudis.example.com".to_owned(),
                can_switch_server: true,
            },
            ..AppStateSnapshot::default()
        };

        let _ = run_frame(&mut ui, &snapshot);
        assert!(
            ui.auth().layout().corrupted_secret_banner_rect.is_some(),
            "corrupted secret store banner must be rendered on Auth"
        );
        assert!(
            ui.auth().layout().mandatory_update_banner_rect.is_some(),
            "mandatory update banner must be rendered on Auth"
        );

        // Submit must be blocked while MandatoryUnsupported is active.
        ui.on_ime_text(ImeFieldId::AuthUsername, "sergey".to_owned());
        ui.on_ime_text(ImeFieldId::AuthPassword, "secret123".to_owned());
        let submit_rect = ui.auth().layout().submit_button_rect;
        tap_dp_center(&mut ui, submit_rect, 2.0, 50_000_000);
        let out = run_frame(&mut ui, &snapshot);
        assert!(out.commands.is_empty());
        assert_eq!(
            ui.auth().local_error(),
            Some("Требуется обновление приложения")
        );
    }

    #[test]
    fn test_auth_rejects_empty_and_whitespace_inputs() {
        let mut ui = MobileUi::new();
        let snapshot = AppStateSnapshot {
            auth_phase: AuthPhase::LoggedOut,
            server_info: Some(server_info(false)),
            ..AppStateSnapshot::default()
        };

        // Empty / whitespace server URL -> no red error before submit, then InvalidUrl & no command on submit.
        ui.on_ime_text(ImeFieldId::AuthServerUrl, "   ".to_owned());
        let _ = run_frame(&mut ui, &snapshot);
        assert_eq!(ui.auth().layout().probe_status, None);
        let submit_rect = ui.auth().layout().submit_button_rect;
        tap_dp_center(&mut ui, submit_rect, 2.0, 20_000_000);
        let out = run_frame(&mut ui, &snapshot);
        assert!(out.commands.is_empty());
        assert!(ui.auth().local_error().is_some());
        assert_eq!(
            ui.auth().layout().probe_status,
            Some(ServerProbeStatus::InvalidUrl)
        );

        // Valid URL, whitespace username -> rejected.
        ui.on_ime_text(
            ImeFieldId::AuthServerUrl,
            "https://rudis.example.com".to_owned(),
        );
        ui.on_ime_text(ImeFieldId::AuthUsername, "   ".to_owned());
        ui.on_ime_text(ImeFieldId::AuthPassword, "pass123".to_owned());
        let _ = run_frame(&mut ui, &snapshot);
        let submit_rect = ui.auth().layout().submit_button_rect;
        tap_dp_center(&mut ui, submit_rect, 2.0, 40_000_000);
        let out = run_frame(&mut ui, &snapshot);
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, CoreCommand::Login { .. }))
        );
        assert_eq!(ui.auth().local_error(), Some("Введите логин"));

        // Valid username, whitespace password -> rejected.
        ui.on_ime_text(ImeFieldId::AuthUsername, "alice".to_owned());
        ui.on_ime_text(ImeFieldId::AuthPassword, "   \t ".to_owned());
        let submit_rect = ui.auth().layout().submit_button_rect;
        tap_dp_center(&mut ui, submit_rect, 2.0, 60_000_000);
        let out = run_frame(&mut ui, &snapshot);
        assert!(
            !out.commands
                .iter()
                .any(|c| matches!(c, CoreCommand::Login { .. }))
        );
        assert_eq!(ui.auth().local_error(), Some("Введите пароль"));

        // Valid credentials -> emits CoreCommand::Login.
        ui.on_ime_text(ImeFieldId::AuthPassword, "s3cr3t".to_owned());
        let submit_rect = ui.auth().layout().submit_button_rect;
        tap_dp_center(&mut ui, submit_rect, 2.0, 80_000_000);
        let out = run_frame(&mut ui, &snapshot);
        assert!(out.commands.iter().any(|c| matches!(
            c,
            CoreCommand::Login {
                username,
                password,
                ..
            } if username == "alice" && password == "s3cr3t"
        )));
    }

    #[test]
    fn test_auth_password_ime_excludes_eye_button_and_reflects_visibility() {
        let mut ui = MobileUi::new();
        let snapshot = AppStateSnapshot {
            auth_phase: AuthPhase::LoggedOut,
            server_info: Some(server_info(false)),
            ..AppStateSnapshot::default()
        };

        ui.auth_mut().set_tab(AuthTab::Login);
        let out = run_frame(&mut ui, &snapshot);
        let eye_rect = ui
            .auth()
            .layout()
            .password_toggle_rect
            .expect("password toggle button must be laid out on Login");
        let pass_field = out
            .ime_fields
            .iter()
            .find(|f| f.id == ImeFieldId::AuthPassword)
            .expect("AuthPassword IME field must be exported");
        assert!(pass_field.rect_px.w > 0.0);
        assert!(
            pass_field.rect_px.x + pass_field.rect_px.w <= (eye_rect.x * 2.0).round(),
            "AuthPassword EditText rect {:?} must not overlap eye toggle {:?}",
            pass_field.rect_px,
            eye_rect
        );
        assert_eq!(pass_field.input_type, ImeInputType::Password);

        // Toggling eye button reveals password and switches IME input_type to VisiblePassword.
        tap_dp_center(&mut ui, eye_rect, 2.0, 20_000_000);
        let revealed = run_frame(&mut ui, &snapshot);
        let pass_revealed = revealed
            .ime_fields
            .iter()
            .find(|f| f.id == ImeFieldId::AuthPassword)
            .expect("AuthPassword IME field must remain exported");
        assert_eq!(pass_revealed.input_type, ImeInputType::VisiblePassword);
        assert!(pass_revealed.rect_px.x + pass_revealed.rect_px.w <= (eye_rect.x * 2.0).round());

        // Toggling again restores Password input_type.
        tap_dp_center(&mut ui, eye_rect, 2.0, 50_000_000);
        let masked = run_frame(&mut ui, &snapshot);
        let pass_masked = masked
            .ime_fields
            .iter()
            .find(|f| f.id == ImeFieldId::AuthPassword)
            .expect("AuthPassword IME field must remain exported");
        assert_eq!(pass_masked.input_type, ImeInputType::Password);
    }

    fn count_glyph_quads_inside(list: &DrawList, rect_px: Rect) -> usize {
        let glyph_kind = rudis_draw::QuadKind::Glyph as u32 as f32;
        list.quads()
            .iter()
            .filter(|q| {
                (q.params[0] - glyph_kind).abs() < 0.5 && {
                    let cx = q.rect[0] + q.rect[2] * 0.5;
                    let cy = q.rect[1] + q.rect[3] * 0.5;
                    cx >= rect_px.x
                        && cx <= rect_px.x + rect_px.w
                        && cy >= rect_px.y
                        && cy <= rect_px.y + rect_px.h
                }
            })
            .count()
    }

    fn run_frame_with_list(
        ui: &mut MobileUi,
        snapshot: &AppStateSnapshot,
    ) -> (crate::mobile::MobileOutput, DrawList) {
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut avatars = AvatarTextureCache::new();
        let mut videos = VideoTexturePool::new();
        let out = ui.frame(MobileFrameCtx {
            snapshot,
            video_frames: &[],
            list: &mut list,
            text: &mut text,
            avatars: &mut avatars,
            videos: &mut videos,
            viewport_px: (824, 1830),
            scale: 2.0,
            frame_time_nanos: 10_000_000,
        });
        (out, list)
    }

    #[test]
    fn test_auth_no_invalid_url_error_on_empty_start() {
        let mut screen = MobileAuthScreen::new();
        let snapshot = AppStateSnapshot {
            auth_phase: AuthPhase::LoggedOut,
            ..AppStateSnapshot::default()
        };
        let mut ime_texts = HashMap::new();
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();

        // Clean empty start: no red "Неверный URL" probe status.
        list.begin(824, 1830, 2.0, None);
        screen.render(AuthRenderArgs {
            list: &mut list,
            text: &mut text,
            snapshot: &snapshot,
            ime_texts: &ime_texts,
            focused_field: None,
            native_ime_overlay: false,
            insets: MobileInsets::default(),
            viewport_px: (824, 1830),
            scale: 2.0,
        });
        assert_eq!(screen.layout().probe_status, None);

        // Non-empty invalid URL -> InvalidUrl immediately.
        ime_texts.insert(ImeFieldId::AuthServerUrl, "not-a-url".to_owned());
        let _ = screen.on_server_url_edited("not-a-url");
        list.begin(824, 1830, 2.0, None);
        screen.render(AuthRenderArgs {
            list: &mut list,
            text: &mut text,
            snapshot: &snapshot,
            ime_texts: &ime_texts,
            focused_field: None,
            native_ime_overlay: false,
            insets: MobileInsets::default(),
            viewport_px: (824, 1830),
            scale: 2.0,
        });
        assert_eq!(
            screen.layout().probe_status,
            Some(ServerProbeStatus::InvalidUrl)
        );

        // Cleared back to empty -> no red error until submit.
        ime_texts.insert(ImeFieldId::AuthServerUrl, String::new());
        let _ = screen.on_server_url_edited("");
        list.begin(824, 1830, 2.0, None);
        screen.render(AuthRenderArgs {
            list: &mut list,
            text: &mut text,
            snapshot: &snapshot,
            ime_texts: &ime_texts,
            focused_field: None,
            native_ime_overlay: false,
            insets: MobileInsets::default(),
            viewport_px: (824, 1830),
            scale: 2.0,
        });
        assert_eq!(screen.layout().probe_status, None);

        // Tapping submit with empty URL -> InvalidUrl + local_error.
        assert!(screen.validate_and_build_submit(&ime_texts).is_none());
        assert!(screen.local_error().is_some());
        list.begin(824, 1830, 2.0, None);
        screen.render(AuthRenderArgs {
            list: &mut list,
            text: &mut text,
            snapshot: &snapshot,
            ime_texts: &ime_texts,
            focused_field: None,
            native_ime_overlay: false,
            insets: MobileInsets::default(),
            viewport_px: (824, 1830),
            scale: 2.0,
        });
        assert_eq!(
            screen.layout().probe_status,
            Some(ServerProbeStatus::InvalidUrl)
        );
    }

    #[test]
    fn test_native_ime_overlay_skips_field_text_draw() {
        let mut ui = MobileUi::new();
        assert!(!ui.native_ime_overlay(), "default must be false");

        let snapshot = AppStateSnapshot {
            auth_phase: AuthPhase::LoggedOut,
            server_info: Some(server_info(false)),
            ..AppStateSnapshot::default()
        };
        ui.auth_mut().set_tab(AuthTab::Login);
        ui.on_ime_text(ImeFieldId::AuthUsername, "alice".to_owned());

        // Default (native_ime_overlay = false): Rust draws field text & placeholders.
        let (out_gl, list_gl) = run_frame_with_list(&mut ui, &snapshot);
        assert_eq!(out_gl.ime_fields.len(), 3);
        for field in &out_gl.ime_fields {
            assert!(
                count_glyph_quads_inside(&list_gl, field.rect_px) > 0,
                "field {:?} must draw glyphs when native_ime_overlay=false",
                field.id
            );
        }
        assert_eq!(
            out_gl
                .ime_fields
                .iter()
                .find(|f| f.id == ImeFieldId::AuthServerUrl)
                .map(|f| f.placeholder.as_str()),
            Some("https://rudis.example.com")
        );
        assert_eq!(
            out_gl
                .ime_fields
                .iter()
                .find(|f| f.id == ImeFieldId::AuthUsername)
                .map(|f| f.placeholder.as_str()),
            Some("Ваш логин")
        );

        // With native_ime_overlay = true: Rust skips field value/placeholder glyphs,
        // but still draws the "Показать" toggle button.
        ui.set_native_ime_overlay(true);
        let (out_native, list_native) = run_frame_with_list(&mut ui, &snapshot);
        for field in &out_native.ime_fields {
            assert_eq!(
                count_glyph_quads_inside(&list_native, field.rect_px),
                0,
                "field {:?} must not draw glyphs when native_ime_overlay=true",
                field.id
            );
        }
        let eye_rect = ui
            .auth()
            .layout()
            .password_toggle_rect
            .expect("password toggle button rect must exist");
        let eye_rect_px = Rect::new(
            (eye_rect.x * 2.0).round(),
            (eye_rect.y * 2.0).round(),
            (eye_rect.w * 2.0).round(),
            (eye_rect.h * 2.0).round(),
        );
        assert!(
            count_glyph_quads_inside(&list_native, eye_rect_px) > 0,
            "\"Показать\" toggle must still be drawn in Rust when native_ime_overlay=true"
        );
    }
}
