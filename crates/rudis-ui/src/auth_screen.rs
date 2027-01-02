//! Authentication screen (`02-auth-login`): server URL with live `/server/info`
//! probe, 3 tabs (`Гость` / `Войти` / `Регистрация`), conditional invite code,
//! input validation, error banner, and keyring unavailability warning banner.

use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use url::Url;

use crate::widgets::{
    Button, ButtonState, ButtonStyle, ScrollArea, TextInput, TextInputOutcome,
    apply_pointer_cursor, apply_text_cursor, draw_button, draw_card, rect_contains, round_px,
    safe_scale, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiCursor, UiInputEvent, Viewport};

/// Active authentication tab on the login screen.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthTab {
    #[default]
    Guest,
    Login,
    Register,
}

impl AuthTab {
    pub const ALL: [AuthTab; 3] = [AuthTab::Guest, AuthTab::Login, AuthTab::Register];

    pub fn label(self) -> &'static str {
        match self {
            AuthTab::Guest => "Гость",
            AuthTab::Login => "Войти",
            AuthTab::Register => "Регистрация",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            AuthTab::Guest => "Домашний сервер · сессия сохраняется",
            AuthTab::Login => "Постоянный аккаунт · мультиустройство",
            AuthTab::Register => "Создание аккаунта · мультиустройство",
        }
    }

    pub fn submit_label(self) -> &'static str {
        match self {
            AuthTab::Guest => "Войти в сервер",
            AuthTab::Login => "Войти",
            AuthTab::Register => "Создать аккаунт",
        }
    }

    pub fn hint_text(self) -> &'static str {
        match self {
            AuthTab::Guest => {
                "Сессия сохранится в системном хранилище и переживёт перезапуск. Позже в настройках можно задать логин и пароль."
            }
            AuthTab::Login => {
                "Токен устройства шифруется средствами ОС (Secret Service / DPAPI / Keychain)."
            }
            AuthTab::Register => {
                "Постоянный аккаунт позволяет входить с нескольких устройств по логину и паролю."
            }
        }
    }
}

/// Interactive hit-boxes recorded during the last render of [`AuthScreenState`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuthScreenLayout {
    pub card_rect: Rect,
    pub tab_rects: [(AuthTab, Rect); 3],
    pub server_url_rect: Rect,
    pub invite_code_rect: Option<Rect>,
    pub username_rect: Option<Rect>,
    pub display_name_rect: Option<Rect>,
    pub password_rect: Option<Rect>,
    pub error_banner_rect: Option<Rect>,
    pub keyring_banner_rect: Option<Rect>,
    pub submit_button_rect: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthFieldId {
    ServerUrl,
    InviteCode,
    Username,
    DisplayName,
    Password,
}

/// Local UI state for the authentication screen.
#[derive(Clone, Debug)]
pub struct AuthScreenState {
    pub active_tab: AuthTab,
    pub server_url: TextInput,
    pub invite_code: TextInput,
    pub username: TextInput,
    pub display_name: TextInput,
    pub password: TextInput,
    pub local_error: Option<String>,
    pub probe_in_flight: bool,
    pub user_edited_server_url: bool,
    pub scroll: ScrollArea,
    last_probed_url: Option<String>,
    hovered_tab: Option<AuthTab>,
    submit_hovered: bool,
    submit_pressed: bool,
    last_auth_phase: AuthPhase,
    last_layout_scroll_px: Option<f32>,
    last_layout_viewport: Option<Viewport>,
    layout: AuthScreenLayout,
}

impl Default for AuthScreenState {
    fn default() -> Self {
        Self::new()
    }
}

impl AuthScreenState {
    pub fn new() -> Self {
        let mut display_name = TextInput::single_line("Ваш ник");
        display_name.set_focused(true);
        Self {
            active_tab: AuthTab::Guest,
            server_url: TextInput::single_line("https://rudis.wexy-dev.ru")
                .with_value(rudis_core::DEFAULT_SERVER_URL),
            invite_code: TextInput::single_line("RUDIS-2026-HOME"),
            username: TextInput::single_line("username"),
            display_name,
            password: TextInput::single_line("••••••••••••").with_masked(true),
            local_error: None,
            probe_in_flight: false,
            user_edited_server_url: false,
            scroll: ScrollArea::new(),
            last_probed_url: None,
            hovered_tab: None,
            submit_hovered: false,
            submit_pressed: false,
            last_auth_phase: AuthPhase::LoggedOut,
            last_layout_scroll_px: None,
            last_layout_viewport: None,
            layout: AuthScreenLayout::default(),
        }
    }

    pub fn layout(&self) -> &AuthScreenLayout {
        &self.layout
    }

    /// Advances smooth scroll animation on the authentication screen.
    pub fn tick_animations(&mut self, dt_secs: f32) -> bool {
        self.scroll.tick(dt_secs)
    }

    /// Returns `true` while the authentication screen scroll animation is active.
    pub fn is_animating(&self) -> bool {
        self.scroll.is_animating()
    }

    /// Immediately completes any running scroll animation on the authentication screen.
    pub fn settle_animations(&mut self) {
        self.scroll.settle();
    }

    /// Switches the active authentication tab and moves focus to its primary field.
    pub fn set_tab(&mut self, tab: AuthTab) {
        if self.active_tab == tab {
            return;
        }
        self.active_tab = tab;
        self.local_error = None;
        self.scroll.jump_to(0.0);
        self.clear_all_focus();
        match tab {
            AuthTab::Guest => self.display_name.set_focused(true),
            AuthTab::Login | AuthTab::Register => self.username.set_focused(true),
        }
    }

    /// Synchronizes local auth screen state with a fresh [`AppStateSnapshot`].
    pub fn sync_from_snapshot(&mut self, snapshot: &AppStateSnapshot) {
        let entered_authenticated = snapshot.auth_phase == AuthPhase::Authenticated;
        let returned_from_authenticated = self.last_auth_phase == AuthPhase::Authenticated
            && snapshot.auth_phase == AuthPhase::LoggedOut;
        if returned_from_authenticated {
            self.user_edited_server_url = false;
        }
        if !self.user_edited_server_url && !snapshot.server_url.trim().is_empty() {
            self.server_url.set_value(snapshot.server_url.trim());
            self.last_probed_url = normalize_server_url(self.server_url.value());
        }
        if snapshot.server_info.is_some() || snapshot.auth_error.is_some() {
            self.probe_in_flight = false;
        }
        if entered_authenticated || returned_from_authenticated {
            self.clear_sensitive_fields();
        }
        self.last_auth_phase = snapshot.auth_phase;
    }

    /// Clears sensitive credential fields and transient error/input state.
    pub fn clear_sensitive_fields(&mut self) {
        self.password.set_value("");
        self.invite_code.set_value("");
        self.local_error = None;
        self.probe_in_flight = false;
        self.clear_all_focus();
    }

    pub fn desired_cursor(
        &self,
        snapshot: &AppStateSnapshot,
        pointer: Option<(f32, f32)>,
    ) -> UiCursor {
        if self.scroll.is_hovered() || self.scroll.is_dragging() {
            return UiCursor::Pointer;
        }
        let mut cursor = UiCursor::Default;
        for (_, rect) in &self.layout.tab_rects {
            apply_pointer_cursor(*rect, pointer, false, &mut cursor);
        }
        apply_text_cursor(self.layout.server_url_rect, pointer, &mut cursor);
        for rect in [
            self.layout.invite_code_rect,
            self.layout.username_rect,
            self.layout.display_name_rect,
            self.layout.password_rect,
        ]
        .into_iter()
        .flatten()
        {
            apply_text_cursor(rect, pointer, &mut cursor);
        }
        let is_busy = snapshot.auth_phase == AuthPhase::Authenticating;
        apply_pointer_cursor(
            self.layout.submit_button_rect,
            pointer,
            is_busy,
            &mut cursor,
        );
        cursor
    }

    /// Returns whether the invite code field should be shown for the current tab
    /// and server info.
    ///
    /// - Hidden on `Login`.
    /// - On `Guest` and `Register`: hidden when `server_info` is known and
    ///   `require_invite_code == false`; shown otherwise.
    pub fn invite_field_visible(&self, snapshot: &AppStateSnapshot) -> bool {
        if self.active_tab == AuthTab::Login {
            return false;
        }
        match &snapshot.server_info {
            Some(info) => info.require_invite_code,
            None => true,
        }
    }

    /// Returns the error text currently displayed in the error banner, if any.
    pub fn visible_error_text<'a>(&'a self, snapshot: &'a AppStateSnapshot) -> Option<&'a str> {
        if let Some(local) = self.local_error.as_deref()
            && !local.trim().is_empty()
        {
            return Some(local);
        }
        snapshot
            .auth_error
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    }

    /// Returns the keyring warning text currently displayed, if any.
    pub fn visible_keyring_warning<'a>(&self, snapshot: &'a AppStateSnapshot) -> Option<&'a str> {
        snapshot
            .secret_store_warning
            .as_deref()
            .filter(|s| !s.trim().is_empty())
    }

    /// Handles a UI input event while on the auth screen.
    pub fn handle_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        ts: &mut TextSystem,
        viewport: Viewport,
    ) -> Vec<UiAction> {
        let mut actions = Vec::new();
        let s = safe_scale(viewport.scale);
        let vp_rect = Rect::new(0.0, 0.0, viewport.width_dp(), viewport.height_dp());

        // Ensure layout rects are populated and match the current scroll offset & viewport.
        if self.layout.card_rect.w <= 0.0
            || self.last_layout_viewport != Some(viewport)
            || self.last_layout_scroll_px != Some(self.scroll.offset_px(s))
        {
            self.compute_layout(snapshot, ts, viewport);
        }

        match event {
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                if self.scroll.handle_mouse_move(*x_dp, *y_dp, vp_rect, s) {
                    self.compute_layout(snapshot, ts, viewport);
                    return actions;
                }
                self.hovered_tab = self
                    .layout
                    .tab_rects
                    .iter()
                    .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
                    .map(|(tab, _)| *tab);
                self.submit_hovered = rect_contains(self.layout.submit_button_rect, *x_dp, *y_dp);
                self.route_event_to_inputs(event, snapshot, ts, s, &mut actions);
                return actions;
            }
            UiInputEvent::Scroll { delta_y_dp, .. } => {
                self.scroll.scroll_by(*delta_y_dp, s);
                return actions;
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } => {
                if self.scroll.handle_mouse_down(*x_dp, *y_dp, vp_rect, s) {
                    self.compute_layout(snapshot, ts, viewport);
                    return actions;
                }
                for (tab, rect) in self.layout.tab_rects {
                    if rect_contains(rect, *x_dp, *y_dp) {
                        self.set_tab(tab);
                        self.compute_layout(snapshot, ts, viewport);
                        return actions;
                    }
                }
                if rect_contains(self.layout.submit_button_rect, *x_dp, *y_dp) {
                    self.submit_pressed = true;
                    return actions;
                }
                self.route_event_to_inputs(event, snapshot, ts, s, &mut actions);
                return actions;
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                x_dp,
                y_dp,
                ..
            } => {
                if self.scroll.handle_mouse_up() {
                    self.submit_pressed = false;
                    return actions;
                }
                let was_pressed = self.submit_pressed;
                self.submit_pressed = false;
                if was_pressed && rect_contains(self.layout.submit_button_rect, *x_dp, *y_dp) {
                    if let Some(cmd) = self.validate_and_build_submit(snapshot) {
                        actions.push(UiAction::Core(cmd));
                    }
                    return actions;
                }
                self.route_event_to_inputs(event, snapshot, ts, s, &mut actions);
                return actions;
            }
            UiInputEvent::FocusChanged(false) => {
                self.scroll.handle_mouse_up();
                self.submit_pressed = false;
            }
            UiInputEvent::KeyDown {
                key: KeyCode::Tab,
                modifiers,
                ..
            } => {
                self.cycle_focus(snapshot, modifiers.shift);
                return actions;
            }
            _ => {}
        }

        self.route_event_to_inputs(event, snapshot, ts, s, &mut actions);
        actions
    }

    /// Validates the active form and returns a [`CoreCommand`] on success, or
    /// sets `self.local_error` on failure.
    pub fn validate_and_build_submit(
        &mut self,
        snapshot: &AppStateSnapshot,
    ) -> Option<CoreCommand> {
        if snapshot.auth_phase == AuthPhase::Authenticating {
            return None;
        }
        let Some(server_url) = normalize_server_url(self.server_url.value()) else {
            self.local_error =
                Some("Укажите корректный адрес сервера (http:// или https://)".to_string());
            return None;
        };

        let invite_visible = self.invite_field_visible(snapshot);
        let invite_trimmed = self.invite_code.value().trim();
        let invite_required = snapshot
            .server_info
            .as_ref()
            .is_some_and(|info| info.require_invite_code);

        match self.active_tab {
            AuthTab::Guest => {
                if snapshot
                    .server_info
                    .as_ref()
                    .is_some_and(|info| !info.allow_guest_join)
                {
                    self.local_error = Some(
                        "Гостевой вход отключён на этом сервере — используйте «Войти» или «Регистрация»"
                            .to_string(),
                    );
                    return None;
                }
                let nick = self.display_name.value().trim();
                if nick.is_empty() {
                    self.local_error = Some("Введите ваш ник для подключения".to_string());
                    return None;
                }
                if invite_visible && invite_required && invite_trimmed.is_empty() {
                    self.local_error = Some("Введите код-приглашение сервера".to_string());
                    return None;
                }
                self.local_error = None;
                Some(CoreCommand::GuestLogin {
                    server_url,
                    display_name: nick.to_string(),
                    invite_code: if invite_visible && !invite_trimmed.is_empty() {
                        Some(invite_trimmed.to_string())
                    } else {
                        None
                    },
                })
            }
            AuthTab::Login => {
                let user = self.username.value().trim();
                let pass = self.password.value();
                if user.is_empty() {
                    self.local_error = Some("Введите логин".to_string());
                    return None;
                }
                if pass.is_empty() {
                    self.local_error = Some("Введите пароль".to_string());
                    return None;
                }
                self.local_error = None;
                Some(CoreCommand::Login {
                    server_url,
                    username: user.to_string(),
                    password: pass.to_string(),
                })
            }
            AuthTab::Register => {
                let user = self.username.value().trim();
                let nick = self.display_name.value().trim();
                let pass = self.password.value();
                if invite_visible && invite_required && invite_trimmed.is_empty() {
                    self.local_error = Some("Введите код-приглашение сервера".to_string());
                    return None;
                }
                if user.is_empty() {
                    self.local_error = Some("Введите логин для нового аккаунта".to_string());
                    return None;
                }
                if nick.is_empty() {
                    self.local_error = Some("Введите отображаемое имя".to_string());
                    return None;
                }
                if pass.is_empty() {
                    self.local_error = Some("Введите пароль".to_string());
                    return None;
                }
                self.local_error = None;
                Some(CoreCommand::Register {
                    server_url,
                    username: user.to_string(),
                    display_name: nick.to_string(),
                    password: pass.to_string(),
                    invite_code: if invite_visible && !invite_trimmed.is_empty() {
                        Some(invite_trimmed.to_string())
                    } else {
                        None
                    },
                })
            }
        }
    }

    /// Renders the centered authentication card matching `02-auth-login.png`.
    pub fn render(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) {
        let s = safe_scale(viewport.scale);
        self.compute_layout(snapshot, ts, viewport);
        let layout = self.layout.clone();

        // Card container.
        draw_card(list, layout.card_rect, 16.0, s);

        let pad = 28.0;
        let content_x = layout.card_rect.x + pad;
        let content_w = (layout.card_rect.w - pad * 2.0).max(160.0);

        // Header: purple square "R" badge + title & subtitle.
        let header_y = layout.card_rect.y + pad;
        let badge_rect = snap_rect(Rect::new(content_x, header_y, 40.0, 40.0), s);
        list.rounded_rect(badge_rect, [10.0; 4], palette::ACCENT);

        let mut badge_r = Paragraph::new(Wrap::Words);
        badge_r.push("R", TextStyle::sans_bold(20.0, palette::TEXT));
        badge_r.layout(ts, 40.0, s);
        let r_x_px = round_px(
            badge_rect.x + ((badge_rect.w - badge_r.max_line_width_px() / s) * 0.5).max(0.0),
            s,
        );
        let r_y_px = round_px(
            badge_rect.y + ((badge_rect.h - badge_r.height_dp()) * 0.5).max(0.0),
            s,
        );
        ts.draw_paragraph(list, &badge_r, r_x_px / s, r_y_px / s);

        let title_x = badge_rect.right() + 14.0;
        let title_w = (content_x + content_w - title_x).max(80.0);
        let mut title = Paragraph::new(Wrap::Words);
        title.push(
            "Подключение к Rudis",
            TextStyle::sans_bold(19.0, palette::TEXT),
        );
        title.layout(ts, title_w, s);
        ts.draw_paragraph(
            list,
            &title,
            round_px(title_x, s) / s,
            round_px(header_y - 1.0, s) / s,
        );

        let mut subtitle = Paragraph::new(Wrap::Words);
        subtitle.push(
            self.active_tab.subtitle(),
            TextStyle::sans(12.5, palette::TEXT_MUTED),
        );
        subtitle.layout(ts, title_w, s);
        ts.draw_paragraph(
            list,
            &subtitle,
            round_px(title_x, s) / s,
            round_px(header_y + 23.0, s) / s,
        );

        // Segmented tab bar (Гость / Войти / Регистрация).
        let tab_bar_y = header_y + 56.0;
        let tab_bar_rect = snap_rect(Rect::new(content_x, tab_bar_y, content_w, 38.0), s);
        list.rounded_rect(tab_bar_rect, [10.0; 4], palette::CODE_BG);
        list.rounded_rect_border(tab_bar_rect, [10.0; 4], 1.0, palette::BORDER);

        for (tab, rect) in layout.tab_rects {
            let is_active = tab == self.active_tab;
            let is_hovered = self.hovered_tab == Some(tab);
            if is_active {
                let pill = snap_rect(rect, s);
                list.rounded_rect(pill, [7.0; 4], palette::SURFACE);
                list.rounded_rect_border(pill, [7.0; 4], 1.0, palette::BORDER);
            } else if is_hovered {
                let pill = snap_rect(rect, s);
                list.rounded_rect(pill, [7.0; 4], palette::SURFACE.with_alpha(0.45));
            }
            let fg = if is_active {
                palette::TEXT
            } else if is_hovered {
                palette::TEXT_SECONDARY
            } else {
                palette::TEXT_MUTED
            };
            let mut label = Paragraph::new(Wrap::Words);
            label.push(
                tab.label(),
                if is_active {
                    TextStyle::sans_bold(13.0, fg).ellipsis()
                } else {
                    TextStyle::sans(13.0, fg).ellipsis()
                },
            );
            label.layout(ts, (rect.w - 8.0).max(20.0), s);
            let lx_px = round_px(
                rect.x + ((rect.w - label.max_line_width_px() / s) * 0.5).max(0.0),
                s,
            );
            let ly_px = round_px(rect.y + ((rect.h - label.height_dp()) * 0.5).max(0.0), s);
            ts.draw_paragraph(list, &label, lx_px / s, ly_px / s);
        }

        // Server URL label + live status indicator on the right.
        let status = self.server_status_badge(snapshot);
        draw_field_label_row(
            list,
            ts,
            LabelRow {
                x: content_x,
                y: layout.server_url_rect.y - 22.0,
                width: content_w,
                label: "Адрес сервера",
                right_status: status,
            },
            s,
        );
        self.server_url.render(list, ts, layout.server_url_rect, s);

        if let Some(invite_rect) = layout.invite_code_rect {
            draw_field_label_row(
                list,
                ts,
                LabelRow {
                    x: content_x,
                    y: invite_rect.y - 22.0,
                    width: content_w,
                    label: "Код-приглашение",
                    right_status: None,
                },
                s,
            );
            self.invite_code.render(list, ts, invite_rect, s);
        }

        if let Some(user_rect) = layout.username_rect {
            draw_field_label_row(
                list,
                ts,
                LabelRow {
                    x: content_x,
                    y: user_rect.y - 22.0,
                    width: content_w,
                    label: "Логин",
                    right_status: None,
                },
                s,
            );
            self.username.render(list, ts, user_rect, s);
        }

        if let Some(nick_rect) = layout.display_name_rect {
            let label = if self.active_tab == AuthTab::Guest {
                "Ваш ник"
            } else {
                "Отображаемое имя"
            };
            draw_field_label_row(
                list,
                ts,
                LabelRow {
                    x: content_x,
                    y: nick_rect.y - 22.0,
                    width: content_w,
                    label,
                    right_status: None,
                },
                s,
            );
            self.display_name.render(list, ts, nick_rect, s);
        }

        if let Some(pass_rect) = layout.password_rect {
            draw_field_label_row(
                list,
                ts,
                LabelRow {
                    x: content_x,
                    y: pass_rect.y - 22.0,
                    width: content_w,
                    label: "Пароль",
                    right_status: None,
                },
                s,
            );
            self.password.render(list, ts, pass_rect, s);
        }

        // Hint text below last input.
        let last_input_bottom = layout
            .password_rect
            .or(layout.display_name_rect)
            .or(layout.username_rect)
            .or(layout.invite_code_rect)
            .unwrap_or(layout.server_url_rect)
            .bottom();
        let mut hint = Paragraph::new(Wrap::Words);
        hint.push(
            self.active_tab.hint_text(),
            TextStyle::sans(11.5, palette::TEXT_MUTED),
        );
        hint.layout(ts, content_w, s);
        ts.draw_paragraph(
            list,
            &hint,
            round_px(content_x, s) / s,
            round_px(last_input_bottom + 10.0, s) / s,
        );

        // Keyring unavailable warning banner (if active).
        if let (Some(banner_rect), Some(warn_text)) = (
            layout.keyring_banner_rect,
            self.visible_keyring_warning(snapshot),
        ) {
            draw_banner(
                list,
                ts,
                icons,
                Banner {
                    rect: banner_rect,
                    text: warn_text,
                    icon: Icon::Shield,
                    accent: palette::WARNING,
                },
                s,
            );
        }

        // Error banner (if active).
        if let (Some(banner_rect), Some(err_text)) =
            (layout.error_banner_rect, self.visible_error_text(snapshot))
        {
            draw_banner(
                list,
                ts,
                icons,
                Banner {
                    rect: banner_rect,
                    text: err_text,
                    icon: Icon::Alert,
                    accent: palette::ERROR,
                },
                s,
            );
        }

        // Primary submit button (flat purple, no neon/gradient).
        let is_busy = snapshot.auth_phase == AuthPhase::Authenticating;
        let btn_label = if is_busy {
            "Подключение..."
        } else {
            self.active_tab.submit_label()
        };
        draw_button(
            list,
            ts,
            icons,
            layout.submit_button_rect,
            Button {
                label: btn_label,
                icon: None,
                style: ButtonStyle::Primary,
                state: ButtonState {
                    hovered: self.submit_hovered,
                    pressed: self.submit_pressed,
                    disabled: is_busy,
                },
            },
            s,
        );

        let vp_rect = Rect::new(0.0, 0.0, viewport.width_dp(), viewport.height_dp());
        self.scroll.draw_scrollbar(list, vp_rect, s);
    }

    fn server_status_badge(&self, snapshot: &AppStateSnapshot) -> Option<(&'static str, Color)> {
        let raw = self.server_url.value().trim();
        if raw.is_empty() {
            return None;
        }
        let Some(normalized) = normalize_server_url(raw) else {
            return Some(("Неверный URL", palette::ERROR));
        };
        if snapshot.server_info.is_some()
            && (snapshot.server_url.trim().is_empty()
                || normalize_server_url(&snapshot.server_url).as_deref()
                    == Some(normalized.as_str()))
        {
            return Some(("Доступен", palette::SUCCESS));
        }
        if self.probe_in_flight {
            return Some(("Проверка...", palette::TEXT_MUTED));
        }
        if snapshot.auth_error.is_some() {
            return Some(("Недоступен", palette::ERROR));
        }
        None
    }

    fn compute_layout(
        &mut self,
        snapshot: &AppStateSnapshot,
        ts: &mut TextSystem,
        viewport: Viewport,
    ) {
        let s = safe_scale(viewport.scale);
        let vw = viewport.width_dp();
        let vh = viewport.height_dp();

        let card_w = 432.0f32.min((vw - 32.0).max(280.0));
        let pad = 28.0;
        let content_w = (card_w - pad * 2.0).max(160.0);

        let invite_visible = self.invite_field_visible(snapshot);
        let visible_fields = self.visible_fields(invite_visible);

        // Measure dynamic heights: hint + optional keyring banner + optional error banner.
        let mut hint = Paragraph::new(Wrap::Words);
        hint.push(
            self.active_tab.hint_text(),
            TextStyle::sans(11.5, palette::TEXT_MUTED),
        );
        hint.layout(ts, content_w, s);
        let hint_h = hint.height_dp().ceil();

        let keyring_h = self
            .visible_keyring_warning(snapshot)
            .map(|text| measure_banner_height(ts, text, content_w, s));
        let error_h = self
            .visible_error_text(snapshot)
            .map(|text| measure_banner_height(ts, text, content_w, s));

        let header_h = 40.0;
        let tabs_h = 38.0;
        let field_block_h = 22.0 + 40.0; // label row + input box
        let field_gap = 14.0;
        let fields_total_h = visible_fields.len() as f32 * field_block_h
            + (visible_fields.len().saturating_sub(1)) as f32 * field_gap;

        let mut total_h =
            pad + header_h + 16.0 + tabs_h + 20.0 + fields_total_h + 10.0 + hint_h + 16.0;
        if let Some(kh) = keyring_h {
            total_h += kh + 10.0;
        }
        if let Some(eh) = error_h {
            total_h += eh + 10.0;
        }
        total_h += 42.0 + pad; // submit button + bottom padding

        let card_x = round_px(((vw - card_w) * 0.5).max(16.0), s) / s;
        let card_y = if total_h <= vh {
            self.scroll.set_bounds(vh, total_h, s);
            round_px(((vh - total_h) * 0.5).max(0.0), s) / s
        } else {
            let top_pad_dp = round_px(24.0, s) / s;
            let content_h = total_h + top_pad_dp * 2.0;
            self.scroll.set_bounds(vh, content_h, s);
            top_pad_dp - self.scroll.offset_dp(s)
        };
        let card_rect = snap_rect(Rect::new(card_x, card_y, card_w, total_h), s);
        self.last_layout_scroll_px = Some(self.scroll.offset_px(s));
        self.last_layout_viewport = Some(viewport);

        let content_x = card_rect.x + pad;
        let tab_bar_y = card_rect.y + pad + header_h + 16.0;
        let tab_inset = 4.0;
        let tab_w = (content_w - tab_inset * 2.0) / 3.0;
        let tab_h = tabs_h - tab_inset * 2.0;
        let tab_rects = [
            (
                AuthTab::Guest,
                snap_rect(
                    Rect::new(content_x + tab_inset, tab_bar_y + tab_inset, tab_w, tab_h),
                    s,
                ),
            ),
            (
                AuthTab::Login,
                snap_rect(
                    Rect::new(
                        content_x + tab_inset + tab_w,
                        tab_bar_y + tab_inset,
                        tab_w,
                        tab_h,
                    ),
                    s,
                ),
            ),
            (
                AuthTab::Register,
                snap_rect(
                    Rect::new(
                        content_x + tab_inset + tab_w * 2.0,
                        tab_bar_y + tab_inset,
                        tab_w,
                        tab_h,
                    ),
                    s,
                ),
            ),
        ];

        let mut cursor_y = tab_bar_y + tabs_h + 20.0;
        let mut server_url_rect = Rect::default();
        let mut invite_code_rect = None;
        let mut username_rect = None;
        let mut display_name_rect = None;
        let mut password_rect = None;

        for (idx, field) in visible_fields.iter().enumerate() {
            let input_rect = snap_rect(Rect::new(content_x, cursor_y + 22.0, content_w, 40.0), s);
            match field {
                AuthFieldId::ServerUrl => server_url_rect = input_rect,
                AuthFieldId::InviteCode => invite_code_rect = Some(input_rect),
                AuthFieldId::Username => username_rect = Some(input_rect),
                AuthFieldId::DisplayName => display_name_rect = Some(input_rect),
                AuthFieldId::Password => password_rect = Some(input_rect),
            }
            cursor_y += field_block_h;
            if idx + 1 < visible_fields.len() {
                cursor_y += field_gap;
            }
        }

        cursor_y += 10.0 + hint_h + 16.0;

        let keyring_banner_rect = keyring_h.map(|kh| {
            let r = snap_rect(Rect::new(content_x, cursor_y, content_w, kh), s);
            cursor_y += kh + 10.0;
            r
        });

        let error_banner_rect = error_h.map(|eh| {
            let r = snap_rect(Rect::new(content_x, cursor_y, content_w, eh), s);
            cursor_y += eh + 10.0;
            r
        });

        let submit_button_rect = snap_rect(Rect::new(content_x, cursor_y, content_w, 42.0), s);

        self.layout = AuthScreenLayout {
            card_rect,
            tab_rects,
            server_url_rect,
            invite_code_rect,
            username_rect,
            display_name_rect,
            password_rect,
            error_banner_rect,
            keyring_banner_rect,
            submit_button_rect,
        };
    }

    fn visible_fields(&self, invite_visible: bool) -> Vec<AuthFieldId> {
        let mut fields = vec![AuthFieldId::ServerUrl];
        match self.active_tab {
            AuthTab::Guest => {
                if invite_visible {
                    fields.push(AuthFieldId::InviteCode);
                }
                fields.push(AuthFieldId::DisplayName);
            }
            AuthTab::Login => {
                fields.push(AuthFieldId::Username);
                fields.push(AuthFieldId::Password);
            }
            AuthTab::Register => {
                if invite_visible {
                    fields.push(AuthFieldId::InviteCode);
                }
                fields.push(AuthFieldId::Username);
                fields.push(AuthFieldId::DisplayName);
                fields.push(AuthFieldId::Password);
            }
        }
        fields
    }

    fn clear_all_focus(&mut self) {
        self.server_url.set_focused(false);
        self.invite_code.set_focused(false);
        self.username.set_focused(false);
        self.display_name.set_focused(false);
        self.password.set_focused(false);
    }

    fn cycle_focus(&mut self, snapshot: &AppStateSnapshot, reverse: bool) {
        let fields = self.visible_fields(self.invite_field_visible(snapshot));
        if fields.is_empty() {
            return;
        }
        let current_idx = fields.iter().position(|f| self.field_is_focused(*f));
        let next_idx = match current_idx {
            Some(i) if reverse => (i + fields.len() - 1) % fields.len(),
            Some(i) => (i + 1) % fields.len(),
            None => 0,
        };
        self.clear_all_focus();
        self.set_field_focused(fields[next_idx], true);
    }

    fn field_is_focused(&self, field: AuthFieldId) -> bool {
        match field {
            AuthFieldId::ServerUrl => self.server_url.is_focused(),
            AuthFieldId::InviteCode => self.invite_code.is_focused(),
            AuthFieldId::Username => self.username.is_focused(),
            AuthFieldId::DisplayName => self.display_name.is_focused(),
            AuthFieldId::Password => self.password.is_focused(),
        }
    }

    fn set_field_focused(&mut self, field: AuthFieldId, focused: bool) {
        match field {
            AuthFieldId::ServerUrl => self.server_url.set_focused(focused),
            AuthFieldId::InviteCode => self.invite_code.set_focused(focused),
            AuthFieldId::Username => self.username.set_focused(focused),
            AuthFieldId::DisplayName => self.display_name.set_focused(focused),
            AuthFieldId::Password => self.password.set_focused(focused),
        }
    }

    fn route_event_to_inputs(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        ts: &mut TextSystem,
        scale: f32,
        actions: &mut Vec<UiAction>,
    ) {
        let layout = self.layout.clone();
        let mut submitted = false;
        let mut url_changed = false;

        let url_out = self
            .server_url
            .handle_event(event, layout.server_url_rect, ts, scale);
        match url_out {
            TextInputOutcome::Changed => {
                url_changed = true;
                self.user_edited_server_url = true;
                self.local_error = None;
            }
            TextInputOutcome::Submitted => submitted = true,
            TextInputOutcome::CopyToClipboard(s) => actions.push(UiAction::CopyToClipboard(s)),
            TextInputOutcome::RequestPaste => {
                actions.push(UiAction::RequestPaste {
                    allow_attachments: false,
                });
            }
            TextInputOutcome::Consumed | TextInputOutcome::Ignored => {}
        }

        if let Some(r) = layout.invite_code_rect {
            handle_input_outcome(
                self.invite_code.handle_event(event, r, ts, scale),
                &mut self.local_error,
                &mut submitted,
                actions,
            );
        }
        if let Some(r) = layout.username_rect {
            handle_input_outcome(
                self.username.handle_event(event, r, ts, scale),
                &mut self.local_error,
                &mut submitted,
                actions,
            );
        }
        if let Some(r) = layout.display_name_rect {
            handle_input_outcome(
                self.display_name.handle_event(event, r, ts, scale),
                &mut self.local_error,
                &mut submitted,
                actions,
            );
        }
        if let Some(r) = layout.password_rect {
            handle_input_outcome(
                self.password.handle_event(event, r, ts, scale),
                &mut self.local_error,
                &mut submitted,
                actions,
            );
        }

        if url_changed {
            if let Some(normalized) = normalize_server_url(self.server_url.value()) {
                if self.last_probed_url.as_deref() != Some(normalized.as_str()) {
                    self.last_probed_url = Some(normalized.clone());
                    self.probe_in_flight = true;
                    actions.push(UiAction::Core(CoreCommand::ProbeServerInfo {
                        server_url: normalized,
                    }));
                }
            } else {
                self.last_probed_url = None;
                self.probe_in_flight = false;
            }
        }

        if submitted && let Some(cmd) = self.validate_and_build_submit(snapshot) {
            actions.push(UiAction::Core(cmd));
        }
    }
}

fn handle_input_outcome(
    outcome: TextInputOutcome,
    local_error: &mut Option<String>,
    submitted: &mut bool,
    actions: &mut Vec<UiAction>,
) {
    match outcome {
        TextInputOutcome::Changed => {
            *local_error = None;
        }
        TextInputOutcome::Submitted => {
            *submitted = true;
        }
        TextInputOutcome::CopyToClipboard(s) => {
            actions.push(UiAction::CopyToClipboard(s));
        }
        TextInputOutcome::RequestPaste => {
            actions.push(UiAction::RequestPaste {
                allow_attachments: false,
            });
        }
        TextInputOutcome::Consumed | TextInputOutcome::Ignored => {}
    }
}

struct LabelRow<'a> {
    x: f32,
    y: f32,
    width: f32,
    label: &'a str,
    right_status: Option<(&'a str, Color)>,
}

fn draw_field_label_row(list: &mut DrawList, ts: &mut TextSystem, row: LabelRow<'_>, scale: f32) {
    let mut left_para = Paragraph::new(Wrap::Words);
    left_para.push(row.label, TextStyle::sans(12.5, palette::TEXT_SECONDARY));
    left_para.layout(ts, row.width, scale);
    ts.draw_paragraph(
        list,
        &left_para,
        round_px(row.x, scale) / scale,
        round_px(row.y, scale) / scale,
    );

    if let Some((status_text, color)) = row.right_status {
        let mut right_para = Paragraph::new(Wrap::Words);
        right_para.push(status_text, TextStyle::sans_bold(12.0, color));
        right_para.layout(ts, row.width, scale);
        let rx = row.x + (row.width - right_para.max_line_width_px() / scale).max(0.0);
        ts.draw_paragraph(
            list,
            &right_para,
            round_px(rx, scale) / scale,
            round_px(row.y, scale) / scale,
        );
    }
}

fn measure_banner_height(ts: &mut TextSystem, text: &str, width: f32, scale: f32) -> f32 {
    let text_w = (width - 12.0 - 16.0 - 8.0 - 12.0).max(80.0);
    let mut para = Paragraph::new(Wrap::Words);
    para.push(text, TextStyle::sans(12.5, palette::TEXT));
    para.layout(ts, text_w, scale);
    (para.height_dp() + 18.0).max(38.0).ceil()
}

struct Banner<'a> {
    rect: Rect,
    text: &'a str,
    icon: Icon,
    accent: Color,
}

fn draw_banner(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    banner: Banner<'_>,
    scale: f32,
) {
    let snapped = snap_rect(banner.rect, scale);
    list.rounded_rect(snapped, [8.0; 4], banner.accent.with_alpha(0.14));
    list.rounded_rect_border(snapped, [8.0; 4], 1.0, banner.accent.with_alpha(0.55));

    let icon_size = 16.0;
    let icon_rect = snap_rect(
        Rect::new(snapped.x + 12.0, snapped.y + 10.0, icon_size, icon_size),
        scale,
    );
    ts.draw_icon(list, icons, banner.icon, icon_rect, banner.accent);

    let text_x = icon_rect.right() + 8.0;
    let text_w = (snapped.right() - 12.0 - text_x).max(60.0);
    let mut para = Paragraph::new(Wrap::Words);
    para.push(banner.text, TextStyle::sans(12.5, palette::TEXT));
    para.layout(ts, text_w, scale);
    ts.draw_paragraph(
        list,
        &para,
        round_px(text_x, scale) / scale,
        round_px(snapped.y + 9.0, scale) / scale,
    );
}

/// Validates and normalizes an `http://` or `https://` server URL.
pub fn normalize_server_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.host_str()?;
    Some(trimmed.trim_end_matches('/').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Modifiers;

    #[test]
    fn small_viewport_scrolls_submit_button_into_view_and_clicks() {
        let mut screen = AuthScreenState::new();
        screen.set_tab(AuthTab::Register);
        screen.invite_code.set_value("RUDIS-TEST");
        screen.username.set_value("tester");
        screen.display_name.set_value("Tester");
        screen.password.set_value("secret-pass");

        let snapshot = AppStateSnapshot::default();
        let viewport = Viewport::new(1000, 520, 1.0);
        let mut ts = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(1.0);
        let mut list = DrawList::new();

        list.begin(viewport.width_px, viewport.height_px, viewport.scale, None);
        ts.begin_frame(&mut list);
        screen.render(&mut list, &mut ts, &mut icons, &snapshot, viewport);

        assert!(
            screen.scroll.max_scroll_dp() > 0.0,
            "register card must overflow 1000x520 viewport"
        );
        assert!(
            screen.layout().submit_button_rect.bottom() > viewport.height_dp(),
            "submit button should start below the bottom edge before scrolling"
        );

        let _ = screen.handle_event(
            &UiInputEvent::Scroll {
                delta_x_dp: 0.0,
                delta_y_dp: screen.scroll.max_scroll_dp() + 100.0,
                x_dp: 500.0,
                y_dp: 260.0,
            },
            &snapshot,
            &mut ts,
            viewport,
        );
        assert!(screen.is_animating());

        for _ in 0..300 {
            screen.tick_animations(1.0 / 120.0);
            if !screen.is_animating() {
                break;
            }
        }
        assert!(!screen.is_animating());

        list.begin(viewport.width_px, viewport.height_px, viewport.scale, None);
        ts.begin_frame(&mut list);
        screen.render(&mut list, &mut ts, &mut icons, &snapshot, viewport);

        let submit = screen.layout().submit_button_rect;
        assert!(
            submit.y >= 0.0 && submit.bottom() <= viewport.height_dp(),
            "submit button must be visible after scrolling down: {submit:?}"
        );

        let cx = submit.x + submit.w * 0.5;
        let cy = submit.y + submit.h * 0.5;
        let _ = screen.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp: cx,
                y_dp: cy,
                modifiers: Modifiers::default(),
            },
            &snapshot,
            &mut ts,
            viewport,
        );
        let actions = screen.handle_event(
            &UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                x_dp: cx,
                y_dp: cy,
                modifiers: Modifiers::default(),
            },
            &snapshot,
            &mut ts,
            viewport,
        );
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, UiAction::Core(CoreCommand::Register { .. }))),
            "clicking scrolled submit button must emit CoreCommand::Register, got {actions:?}"
        );
    }

    fn server_info(require_invite: bool, allow_guest: bool) -> rudis_proto::ServerInfoDto {
        rudis_proto::ServerInfoDto {
            server_name: "Test Server".to_string(),
            require_invite_code: require_invite,
            allow_guest_join: allow_guest,
            max_attachment_bytes: 50 * 1024 * 1024,
            proto_version: 1,
        }
    }

    #[test]
    fn guest_submit_when_server_info_missing_allows_optional_invite() {
        let mut screen = AuthScreenState::new();
        screen.set_tab(AuthTab::Guest);
        screen.server_url.set_value("  https://chat.example.com/  ");
        screen.display_name.set_value("  Сергей  ");

        let snapshot = AppStateSnapshot::default();
        assert!(snapshot.server_info.is_none());
        assert!(screen.invite_field_visible(&snapshot));

        // Empty invite is permitted while server_info is unknown so open servers work.
        let cmd = screen.validate_and_build_submit(&snapshot);
        assert_eq!(
            cmd,
            Some(CoreCommand::GuestLogin {
                server_url: "https://chat.example.com".to_string(),
                display_name: "Сергей".to_string(),
                invite_code: None,
            })
        );
        assert!(screen.local_error.is_none());

        // Non-empty invite is trimmed and forwarded.
        screen.invite_code.set_value("  RUDIS-2026  ");
        let cmd_with_invite = screen.validate_and_build_submit(&snapshot);
        assert_eq!(
            cmd_with_invite,
            Some(CoreCommand::GuestLogin {
                server_url: "https://chat.example.com".to_string(),
                display_name: "Сергей".to_string(),
                invite_code: Some("RUDIS-2026".to_string()),
            })
        );
    }

    #[test]
    fn guest_and_register_validation_respects_server_info_flags() {
        let mut screen = AuthScreenState::new();
        screen.server_url.set_value("https://chat.example.com");
        screen.display_name.set_value("Tester");
        screen.username.set_value("tester");
        screen.password.set_value("secret");

        // Guest disabled on server -> rejected with local_error.
        let no_guest_snap = AppStateSnapshot {
            server_info: Some(server_info(false, false)),
            ..AppStateSnapshot::default()
        };
        screen.set_tab(AuthTab::Guest);
        assert!(screen.validate_and_build_submit(&no_guest_snap).is_none());
        assert!(screen.local_error.is_some());

        // Invite required -> whitespace-only invite rejected on Guest and Register.
        let invite_req_snap = AppStateSnapshot {
            server_info: Some(server_info(true, true)),
            ..AppStateSnapshot::default()
        };
        screen.invite_code.set_value("   ");
        assert!(screen.validate_and_build_submit(&invite_req_snap).is_none());
        assert!(screen.local_error.is_some());

        screen.set_tab(AuthTab::Register);
        assert!(screen.validate_and_build_submit(&invite_req_snap).is_none());
        assert!(screen.local_error.is_some());

        // Invite not required -> hidden field does not leak stale invite_code.
        let open_snap = AppStateSnapshot {
            server_info: Some(server_info(false, true)),
            ..AppStateSnapshot::default()
        };
        screen.invite_code.set_value("STALE-CODE");
        assert!(!screen.invite_field_visible(&open_snap));
        assert_eq!(
            screen.validate_and_build_submit(&open_snap),
            Some(CoreCommand::Register {
                server_url: "https://chat.example.com".to_string(),
                username: "tester".to_string(),
                display_name: "Tester".to_string(),
                password: "secret".to_string(),
                invite_code: None,
            })
        );
    }

    #[test]
    fn login_and_url_validation_reject_invalid_inputs_and_busy_phase() {
        let mut screen = AuthScreenState::new();
        screen.set_tab(AuthTab::Login);
        let snapshot = AppStateSnapshot::default();

        // Non-HTTP(S) URL rejected.
        screen.server_url.set_value("ftp://chat.example.com");
        screen.username.set_value("alice");
        screen.password.set_value("pass");
        assert!(screen.validate_and_build_submit(&snapshot).is_none());
        assert!(screen.local_error.is_some());

        // Whitespace-only username rejected.
        screen.server_url.set_value("http://localhost:8080/");
        screen.username.set_value("   ");
        assert!(screen.validate_and_build_submit(&snapshot).is_none());
        assert!(screen.local_error.is_some());

        // Empty password rejected.
        screen.username.set_value("  alice  ");
        screen.password.set_value("");
        assert!(screen.validate_and_build_submit(&snapshot).is_none());
        assert!(screen.local_error.is_some());

        // Valid login trims username and preserves password verbatim (including spaces).
        screen.password.set_value("  p@ss  ");
        assert_eq!(
            screen.validate_and_build_submit(&snapshot),
            Some(CoreCommand::Login {
                server_url: "http://localhost:8080".to_string(),
                username: "alice".to_string(),
                password: "  p@ss  ".to_string(),
            })
        );
        assert!(screen.local_error.is_none());

        // Authenticating phase suppresses duplicate submit.
        let busy_snap = AppStateSnapshot {
            auth_phase: AuthPhase::Authenticating,
            ..AppStateSnapshot::default()
        };
        assert!(screen.validate_and_build_submit(&busy_snap).is_none());
    }
}
