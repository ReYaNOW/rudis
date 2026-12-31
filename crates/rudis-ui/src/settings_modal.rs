//! Settings modal (`03-settings-admin.png`):
//! - Profile tab (display name update, logout, and guest -> registered upgrade)
//! - Audio & Video tab (device selectors, VAD/PTT toggle, VAD slider + mic meter,
//!   PTT key capture, mic/camera tests)
//! - Notifications & Tray tab (minimize-to-tray, notifications, sounds)
//! - Admin tab (strictly gated on `me.is_admin == true`)

use rudis_core::traits::{DeviceId, MediaDevice, VoiceMode};
use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase, ClientSettingsView, CoreCommand};
use rudis_draw::{Color, Rect, palette};
use rudis_proto::UserKind;
use rudis_text::{Icon, TextStyle, TextSystem};
use uuid::Uuid;

use crate::call_panel::{CallRenderCtx, draw_text};
use crate::widgets::{
    ButtonState, ButtonStyle, ScrollArea, TextInput, TextInputOutcome, apply_pointer_cursor,
    draw_card_with_fill, measure_button_width, rect_contains, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiCursor, UiInputEvent, Viewport};

const MODAL_MAX_W: f32 = 840.0;
const MODAL_MAX_H: f32 = 620.0;
const NAV_RAIL_W: f32 = 200.0;
pub(crate) const PROFILE_CARD_H: f32 = 150.0;
pub(crate) const PROFILE_CARD_H_ERR: f32 = 170.0;
pub(crate) const PROFILE_UPGRADE_CARD_H: f32 = 228.0;
pub(crate) const PROFILE_UPGRADE_CARD_H_ERR: f32 = 246.0;
pub(crate) const VAD_MIN_DB: f32 = -60.0;
pub(crate) const VAD_MAX_DB: f32 = -10.0;

pub(crate) fn profile_card_height(has_avatar_error: bool) -> f32 {
    if has_avatar_error {
        PROFILE_CARD_H_ERR
    } else {
        PROFILE_CARD_H
    }
}

pub(crate) fn profile_second_card_y(has_avatar_error: bool) -> f32 {
    profile_card_height(has_avatar_error) + 10.0
}

/// Active tab inside the Settings modal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    #[default]
    Profile,
    AudioVideo,
    NotificationsTray,
    Admin,
    Metrics,
}

fn is_admin_tab(tab: SettingsTab) -> bool {
    matches!(tab, SettingsTab::Admin | SettingsTab::Metrics)
}

/// Which device dropdown is currently expanded on the Audio & Video tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceDropdownKind {
    AudioInput,
    AudioOutput,
    Camera,
}

/// Admin row action hit-box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdminUserAction {
    RevokeSessions(Uuid),
    ToggleDisabled { user_id: Uuid, disabled: bool },
    DeleteGuest(Uuid),
}

/// Recorded hit-boxes for the Settings modal.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsModalLayout {
    pub card_rect: Rect,
    pub close_rect: Rect,
    pub nav_tabs: Vec<(SettingsTab, Rect)>,

    pub profile_viewport_rect: Option<Rect>,
    pub profile_avatar_rect: Option<Rect>,
    pub profile_avatar_upload_rect: Option<Rect>,
    pub profile_avatar_delete_rect: Option<Rect>,
    pub profile_name_rect: Option<Rect>,
    pub profile_save_rect: Option<Rect>,
    pub profile_logout_rect: Option<Rect>,
    pub upgrade_username_rect: Option<Rect>,
    pub upgrade_password_rect: Option<Rect>,
    pub upgrade_confirm_password_rect: Option<Rect>,
    pub upgrade_display_name_rect: Option<Rect>,
    pub upgrade_submit_rect: Option<Rect>,

    pub refresh_devices_rect: Option<Rect>,
    pub audio_in_rect: Option<Rect>,
    pub audio_out_rect: Option<Rect>,
    pub camera_rect: Option<Rect>,
    pub dropdown_items: Vec<(DeviceDropdownKind, Option<DeviceId>, Rect)>,
    pub vad_mode_rect: Option<Rect>,
    pub ptt_mode_rect: Option<Rect>,
    pub vad_slider_rect: Option<Rect>,
    pub ptt_capture_rect: Option<Rect>,
    pub mic_test_rect: Option<Rect>,
    pub camera_preview_rect: Option<Rect>,
    pub camera_preview_frame_rect: Option<Rect>,

    pub toggle_tray_rect: Option<Rect>,
    pub toggle_notifications_rect: Option<Rect>,
    pub toggle_sounds_rect: Option<Rect>,
    pub toggle_telemetry_rect: Option<Rect>,
    pub toggle_telemetry_row_rect: Option<Rect>,
    pub toggle_gif_metadata_rect: Option<Rect>,
    pub toggle_gif_metadata_row_rect: Option<Rect>,

    pub admin_copy_static_rect: Option<Rect>,
    pub admin_rotate_static_rect: Option<Rect>,
    pub admin_copy_onetime_rect: Option<Rect>,
    pub admin_toggle_require_invite_rect: Option<Rect>,
    pub admin_toggle_allow_guest_rect: Option<Rect>,
    pub admin_create_invite_rect: Option<Rect>,
    pub admin_users_viewport_rect: Option<Rect>,
    pub admin_user_actions: Vec<(AdminUserAction, Rect)>,

    pub metrics_period_1h_rect: Option<Rect>,
    pub metrics_period_24h_rect: Option<Rect>,
    pub metrics_period_7d_rect: Option<Rect>,
    pub metrics_refresh_rect: Option<Rect>,
}

/// Returns `true` iff the signed-in user in `snapshot` has admin privileges.
pub fn is_admin_user(snapshot: &AppStateSnapshot) -> bool {
    snapshot.me.as_ref().is_some_and(|u| u.is_admin)
}

/// Returns a [`ClientSettingsView`] with `vad_threshold` and `voice_mode` synced.
pub fn synced_settings_with_vad(
    base: &ClientSettingsView,
    threshold_db: f32,
) -> ClientSettingsView {
    let clamped = threshold_db.clamp(VAD_MIN_DB, VAD_MAX_DB);
    let mut next = base.clone();
    next.vad_threshold = clamped;
    next.voice_mode = VoiceMode::Vad {
        threshold_db: clamped,
    };
    next
}

/// Local UI state for the Settings modal.
#[derive(Clone, Debug)]
pub struct SettingsModalState {
    pub open: bool,
    pub active_tab: SettingsTab,
    pub profile_display_name: TextInput,
    pub upgrade_username: TextInput,
    pub upgrade_password: TextInput,
    pub upgrade_confirm_password: TextInput,
    pub upgrade_display_name: TextInput,
    pub upgrade_error: Option<String>,
    pub upgrade_success: Option<String>,
    pub local_avatar_error: Option<String>,
    pub open_dropdown: Option<DeviceDropdownKind>,
    pub dragging_vad: bool,
    pub capturing_ptt_key: bool,
    pub profile_scroll: ScrollArea,
    pub admin_users_scroll: ScrollArea,
    synced_user_id: Option<Uuid>,
    synced_user_kind: Option<UserKind>,
    synced_avatar_hash: Option<String>,
    pointer_pos: Option<(f32, f32)>,
    pointer_down: bool,
    desired_cursor: UiCursor,
    anim_y: Option<f32>,
    animating_close: bool,
    last_open_y: f32,
    pub(crate) layout: SettingsModalLayout,
}

impl Default for SettingsModalState {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsModalState {
    pub fn new() -> Self {
        Self {
            open: false,
            active_tab: SettingsTab::Profile,
            profile_display_name: TextInput::single_line("Отображаемое имя").with_font_size(14.0),
            upgrade_username: TextInput::single_line("Логин (латиница, цифры)")
                .with_font_size(14.0),
            upgrade_password: TextInput::single_line("Пароль (минимум 8 символов)")
                .with_masked(true)
                .with_font_size(14.0),
            upgrade_confirm_password: TextInput::single_line("Подтвердите пароль")
                .with_masked(true)
                .with_font_size(14.0),
            upgrade_display_name: TextInput::single_line("Имя (необязательно)")
                .with_font_size(14.0),
            upgrade_error: None,
            upgrade_success: None,
            local_avatar_error: None,
            open_dropdown: None,
            dragging_vad: false,
            capturing_ptt_key: false,
            profile_scroll: ScrollArea::new(),
            admin_users_scroll: ScrollArea::new(),
            synced_user_id: None,
            synced_user_kind: None,
            synced_avatar_hash: None,
            pointer_pos: None,
            pointer_down: false,
            desired_cursor: UiCursor::Default,
            anim_y: None,
            animating_close: false,
            last_open_y: 0.0,
            layout: SettingsModalLayout::default(),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Returns `true` while the modal is open or playing its closing animation.
    pub fn is_visible(&self) -> bool {
        self.open || self.animating_close
    }

    /// Returns the desired OS cursor computed during the latest modal render.
    pub fn desired_cursor(&self) -> UiCursor {
        self.desired_cursor
    }

    pub(crate) fn set_pointer_pos(&mut self, pos: Option<(f32, f32)>) {
        self.pointer_pos = pos;
    }

    pub(crate) fn pointer_pos(&self) -> Option<(f32, f32)> {
        self.pointer_pos
    }

    pub(crate) fn is_hovered(&self, rect: Rect) -> bool {
        self.pointer_pos
            .is_some_and(|(x, y)| rect_contains(rect, x, y))
    }

    pub(crate) fn is_pressed(&self, rect: Rect) -> bool {
        self.pointer_down && self.is_hovered(rect)
    }

    pub(crate) fn button_state(&self, rect: Rect, disabled: bool) -> ButtonState {
        let hovered = !disabled && self.is_hovered(rect);
        ButtonState {
            hovered,
            pressed: hovered && self.pointer_down,
            disabled,
        }
    }

    /// Returns `true` while the open/close slide animation is in progress.
    pub fn has_active_animation(&self) -> bool {
        self.anim_y.is_some() || self.animating_close
    }

    /// Immediately finishes any running open/close slide animation.
    pub fn settle_animation(&mut self) {
        self.anim_y = None;
        self.animating_close = false;
    }

    /// Advances the slide-up / slide-down animation by `dt_secs` (`tau = 100ms`).
    /// Returns `true` while the animation is still active.
    pub fn tick_animation(&mut self, dt_secs: f32, viewport: Viewport) -> bool {
        if !self.has_active_animation() {
            return false;
        }
        if !dt_secs.is_finite() || dt_secs <= 0.0 {
            return true;
        }
        let open_y = open_card_y(viewport);
        let start_y = closed_card_y(viewport);
        self.last_open_y = open_y;
        let target = if self.open { open_y } else { start_y };
        let mut y = self
            .anim_y
            .unwrap_or(if self.open { start_y } else { open_y });
        y += (target - y) * (10.0 * dt_secs).min(1.0);
        if (target - y).abs() <= 1.5 {
            self.anim_y = None;
            if !self.open {
                self.animating_close = false;
            }
            false
        } else {
            self.anim_y = Some(y);
            true
        }
    }

    pub fn active_tab(&self) -> SettingsTab {
        self.active_tab
    }

    pub fn is_capturing_ptt_key(&self) -> bool {
        self.open && self.capturing_ptt_key
    }

    pub fn is_any_text_input_focused(&self) -> bool {
        self.open
            && (self.profile_display_name.is_focused()
                || self.upgrade_username.is_focused()
                || self.upgrade_password.is_focused()
                || self.upgrade_confirm_password.is_focused()
                || self.upgrade_display_name.is_focused())
    }

    pub fn layout(&self) -> &SettingsModalLayout {
        &self.layout
    }

    pub fn set_local_avatar_error(&mut self, error: Option<String>) {
        self.local_avatar_error = error;
    }

    pub fn effective_avatar_error<'a>(&'a self, snapshot: &'a AppStateSnapshot) -> Option<&'a str> {
        self.local_avatar_error
            .as_deref()
            .or(snapshot.avatar_error.as_deref())
    }

    /// Opens the modal on `tab` immediately settled (refusing `Admin` for non-admin users).
    pub fn open_on_tab(&mut self, tab: SettingsTab, snapshot: &AppStateSnapshot) -> Vec<UiAction> {
        self.open = true;
        self.animating_close = false;
        self.anim_y = None;
        self.pointer_down = false;
        self.open_dropdown = None;
        self.dragging_vad = false;
        self.capturing_ptt_key = false;
        self.upgrade_error = None;
        self.upgrade_success = None;
        self.local_avatar_error = None;
        self.profile_scroll.set_offset_dp(0.0, 1.0);
        self.sync_profile_fields(snapshot);
        self.select_tab(tab, snapshot)
    }

    /// Opens the modal on `tab` with a slide-up animation from below `viewport`.
    pub fn open_on_tab_animated(
        &mut self,
        tab: SettingsTab,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) -> Vec<UiAction> {
        let start_y = closed_card_y(viewport);
        self.last_open_y = open_card_y(viewport);
        if self.anim_y.is_none() {
            self.anim_y = Some(start_y);
        }
        self.open = true;
        self.animating_close = false;
        self.pointer_down = false;
        self.open_dropdown = None;
        self.dragging_vad = false;
        self.capturing_ptt_key = false;
        self.upgrade_error = None;
        self.upgrade_success = None;
        self.local_avatar_error = None;
        self.profile_scroll.set_offset_dp(0.0, 1.0);
        self.sync_profile_fields(snapshot);
        self.select_tab(tab, snapshot)
    }

    /// Closes the modal (starting the slide-down animation) and stops any active mic test or camera preview.
    pub fn close(&mut self, snapshot: &AppStateSnapshot) -> Vec<UiAction> {
        let mut actions = Vec::new();
        if self.open {
            self.open = false;
            self.animating_close = true;
            if self.anim_y.is_none() {
                self.anim_y = Some(self.last_open_y);
            }
            self.pointer_down = false;
            self.open_dropdown = None;
            self.dragging_vad = false;
            self.capturing_ptt_key = false;
            self.local_avatar_error = None;
            self.unfocus_all_inputs();
            if snapshot.mic_test_active {
                actions.push(UiAction::Core(CoreCommand::SetMicTest(false)));
            }
            if snapshot.camera_preview_active {
                actions.push(UiAction::Core(CoreCommand::SetCameraPreview(false)));
            }
        }
        actions
    }

    /// Switches tabs while strictly enforcing `me.is_admin == true` for admin tabs.
    pub fn select_tab(&mut self, tab: SettingsTab, snapshot: &AppStateSnapshot) -> Vec<UiAction> {
        let mut actions = Vec::new();
        let target = if is_admin_tab(tab) && !is_admin_user(snapshot) {
            SettingsTab::Profile
        } else {
            tab
        };

        if self.active_tab != target {
            self.local_avatar_error = None;
        }

        if self.active_tab == SettingsTab::AudioVideo && target != SettingsTab::AudioVideo {
            if snapshot.mic_test_active {
                actions.push(UiAction::Core(CoreCommand::SetMicTest(false)));
            }
            if snapshot.camera_preview_active {
                actions.push(UiAction::Core(CoreCommand::SetCameraPreview(false)));
            }
        }

        self.active_tab = target;
        self.open_dropdown = None;
        self.dragging_vad = false;
        self.capturing_ptt_key = false;
        self.unfocus_all_inputs();

        match target {
            SettingsTab::AudioVideo => actions.push(UiAction::Core(CoreCommand::RefreshDevices)),
            SettingsTab::Admin if is_admin_user(snapshot) => {
                actions.push(UiAction::Core(CoreCommand::AdminLoadOverview));
            }
            SettingsTab::Metrics if is_admin_user(snapshot) => {
                actions.push(UiAction::Core(CoreCommand::AdminLoadTelemetry {
                    hours: snapshot.admin_telemetry_hours.max(1),
                }));
            }
            _ => {}
        }
        actions
    }

    /// Resets session-bound state and sensitive fields (used on logout or account switch).
    pub fn reset_session_state(&mut self) {
        self.open = false;
        self.animating_close = false;
        self.anim_y = None;
        self.pointer_down = false;
        self.desired_cursor = UiCursor::Default;
        self.active_tab = SettingsTab::Profile;
        self.profile_display_name.set_value("");
        self.clear_upgrade_fields();
        self.upgrade_success = None;
        self.local_avatar_error = None;
        self.open_dropdown = None;
        self.dragging_vad = false;
        self.capturing_ptt_key = false;
        self.profile_scroll.set_offset_dp(0.0, 1.0);
        self.admin_users_scroll.set_offset_dp(0.0, 1.0);
        self.synced_user_id = None;
        self.synced_user_kind = None;
        self.synced_avatar_hash = None;
        self.unfocus_all_inputs();
    }

    /// Syncs state with a new snapshot; leaves `Admin` immediately if `is_admin` drops.
    pub fn sync_from_snapshot(&mut self, snapshot: &AppStateSnapshot) {
        if snapshot.auth_phase != AuthPhase::Authenticated {
            self.reset_session_state();
            return;
        }
        if snapshot.avatar_uploading {
            self.local_avatar_error = None;
        }
        if is_admin_tab(self.active_tab) && !is_admin_user(snapshot) {
            self.active_tab = SettingsTab::Profile;
            self.unfocus_all_inputs();
        }
        self.sync_profile_fields(snapshot);
    }

    fn clear_upgrade_fields(&mut self) {
        self.upgrade_username.set_value("");
        self.upgrade_password.set_value("");
        self.upgrade_confirm_password.set_value("");
        self.upgrade_display_name.set_value("");
        self.upgrade_username.set_focused(false);
        self.upgrade_password.set_focused(false);
        self.upgrade_confirm_password.set_focused(false);
        self.upgrade_display_name.set_focused(false);
        self.upgrade_error = None;
    }

    fn sync_profile_fields(&mut self, snapshot: &AppStateSnapshot) {
        let Some(me) = snapshot.me.as_ref() else {
            return;
        };
        let user_changed = self.synced_user_id != Some(me.id);
        let upgraded_from_guest = self.synced_user_id == Some(me.id)
            && self.synced_user_kind == Some(UserKind::Guest)
            && me.kind == UserKind::Registered;
        let next_avatar_hash = me.avatar_hash.clone();

        if user_changed {
            if self.synced_user_id.is_some() {
                self.clear_upgrade_fields();
                self.upgrade_success = None;
            }
            self.local_avatar_error = None;
            self.synced_user_id = Some(me.id);
            self.profile_display_name.set_value(&me.display_name);
        } else {
            if self.synced_avatar_hash != next_avatar_hash {
                self.local_avatar_error = None;
            }
            if upgraded_from_guest {
                self.clear_upgrade_fields();
                self.upgrade_success = Some("Аккаунт зарегистрирован".to_string());
                self.profile_display_name.set_value(&me.display_name);
            }
        }
        self.synced_user_kind = Some(me.kind);
        self.synced_avatar_hash = next_avatar_hash;
    }

    fn unfocus_all_inputs(&mut self) {
        self.profile_display_name.set_focused(false);
        self.upgrade_username.set_focused(false);
        self.upgrade_password.set_focused(false);
        self.upgrade_confirm_password.set_focused(false);
        self.upgrade_display_name.set_focused(false);
    }

    /// Handles an input event while the Settings modal is open.
    pub fn handle_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        ts: &mut TextSystem,
        viewport: Viewport,
    ) -> Vec<UiAction> {
        if !self.open {
            return Vec::new();
        }
        match event {
            UiInputEvent::MouseMove { x_dp, y_dp } if x_dp.is_finite() && y_dp.is_finite() => {
                self.pointer_pos = Some((*x_dp, *y_dp));
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state,
                x_dp,
                y_dp,
                ..
            } => {
                if x_dp.is_finite() && y_dp.is_finite() {
                    self.pointer_pos = Some((*x_dp, *y_dp));
                }
                self.pointer_down = *state == ElementState::Pressed;
                if *state == ElementState::Released {
                    self.profile_scroll.handle_mouse_up();
                    self.admin_users_scroll.handle_mouse_up();
                }
            }
            UiInputEvent::FocusChanged(false) => {
                self.pointer_down = false;
                self.profile_scroll.handle_mouse_up();
                self.admin_users_scroll.handle_mouse_up();
            }
            _ => {}
        }
        if is_admin_tab(self.active_tab) && !is_admin_user(snapshot) {
            self.active_tab = SettingsTab::Profile;
        }
        self.compute_layout(snapshot, ts, viewport);
        let s = safe_scale(viewport.scale);
        let mut actions = Vec::new();

        if self.capturing_ptt_key
            && let UiInputEvent::KeyDown { key, .. } = event
        {
            self.capturing_ptt_key = false;
            if *key != KeyCode::Escape
                && let Some(binding) = key_code_to_binding(*key)
            {
                let mut next = snapshot.settings.clone();
                next.ptt_key = binding;
                actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(next)));
            }
            return actions;
        }

        if let UiInputEvent::KeyDown {
            key: KeyCode::Escape,
            ..
        } = event
        {
            if self.open_dropdown.is_some() {
                self.open_dropdown = None;
                return actions;
            }
            return self.close(snapshot);
        }

        if self.dragging_vad {
            match event {
                UiInputEvent::MouseMove { x_dp, .. } => {
                    if let Some(slider) = self.layout.vad_slider_rect {
                        let db = slider_x_to_vad_db(*x_dp, slider);
                        actions.push(UiAction::Core(CoreCommand::SetVadThreshold(db)));
                    }
                    return actions;
                }
                UiInputEvent::MouseButton {
                    button: MouseButtonKind::Left,
                    state: ElementState::Released,
                    ..
                } => {
                    self.dragging_vad = false;
                    return actions;
                }
                _ => {}
            }
        }

        if self.active_tab == SettingsTab::Profile
            && let Some(vp) = self.layout.profile_viewport_rect
            && let UiInputEvent::MouseMove { x_dp, y_dp } = event
            && self.profile_scroll.handle_mouse_move(*x_dp, *y_dp, vp, s)
        {
            return actions;
        }

        if let UiInputEvent::Scroll {
            delta_y_dp,
            x_dp,
            y_dp,
            ..
        } = event
            && self.active_tab == SettingsTab::Profile
            && self
                .layout
                .profile_viewport_rect
                .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
        {
            self.profile_scroll.scroll_by(*delta_y_dp, s);
            return actions;
        }

        if self.active_tab == SettingsTab::Admin
            && is_admin_user(snapshot)
            && let Some(vp) = self.layout.admin_users_viewport_rect
            && let UiInputEvent::MouseMove { x_dp, y_dp } = event
            && self
                .admin_users_scroll
                .handle_mouse_move(*x_dp, *y_dp, vp, s)
        {
            return actions;
        }

        if let UiInputEvent::Scroll {
            delta_y_dp,
            x_dp,
            y_dp,
            ..
        } = event
            && self.active_tab == SettingsTab::Admin
            && is_admin_user(snapshot)
            && self
                .layout
                .admin_users_viewport_rect
                .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
        {
            self.admin_users_scroll.scroll_by(*delta_y_dp, s);
            return actions;
        }

        if let UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp,
            y_dp,
            ..
        } = event
        {
            if !rect_contains(self.layout.card_rect, *x_dp, *y_dp)
                || rect_contains(self.layout.close_rect, *x_dp, *y_dp)
            {
                return self.close(snapshot);
            }
            if self.open_dropdown.is_some() {
                for (kind, dev_id, r) in &self.layout.dropdown_items {
                    if rect_contains(*r, *x_dp, *y_dp) {
                        let (mut a_in, mut a_out, mut cam) = (
                            snapshot.settings.selected_audio_input.clone(),
                            snapshot.settings.selected_audio_output.clone(),
                            snapshot.settings.selected_camera.clone(),
                        );
                        match kind {
                            DeviceDropdownKind::AudioInput => a_in = dev_id.clone(),
                            DeviceDropdownKind::AudioOutput => a_out = dev_id.clone(),
                            DeviceDropdownKind::Camera => cam = dev_id.clone(),
                        }
                        self.open_dropdown = None;
                        actions.push(UiAction::Core(CoreCommand::SelectDevices {
                            audio_in: a_in,
                            audio_out: a_out,
                            camera: cam,
                        }));
                        return actions;
                    }
                }
                self.open_dropdown = None;
                return actions;
            }
            for (tab, rect) in &self.layout.nav_tabs {
                if rect_contains(*rect, *x_dp, *y_dp) {
                    return self.select_tab(*tab, snapshot);
                }
            }
            match self.active_tab {
                SettingsTab::Profile => {
                    if self.layout.profile_viewport_rect.is_some_and(|vp| {
                        self.profile_scroll.handle_mouse_down(*x_dp, *y_dp, vp, s)
                    }) {
                        return actions;
                    }
                    self.handle_profile_click(event, snapshot, ts, s, &mut actions)
                }
                SettingsTab::AudioVideo => {
                    self.handle_audio_video_click(*x_dp, *y_dp, snapshot, &mut actions)
                }
                SettingsTab::NotificationsTray => {
                    self.handle_notifications_click(*x_dp, *y_dp, snapshot, &mut actions)
                }
                SettingsTab::Admin if is_admin_user(snapshot) => {
                    if self.layout.admin_users_viewport_rect.is_some_and(|vp| {
                        self.admin_users_scroll
                            .handle_mouse_down(*x_dp, *y_dp, vp, s)
                    }) {
                        return actions;
                    }
                    self.handle_admin_click(*x_dp, *y_dp, snapshot, &mut actions);
                }
                SettingsTab::Metrics if is_admin_user(snapshot) => {
                    self.handle_metrics_click(*x_dp, *y_dp, snapshot, &mut actions);
                }
                SettingsTab::Admin | SettingsTab::Metrics => {}
            }
            return actions;
        }

        if self.active_tab == SettingsTab::Profile {
            self.route_profile_text_event(event, snapshot, ts, s, &mut actions);
        }
        actions
    }

    fn handle_profile_click(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        ts: &mut TextSystem,
        scale: f32,
        actions: &mut Vec<UiAction>,
    ) {
        let UiInputEvent::MouseButton { x_dp, y_dp, .. } = *event else {
            return;
        };
        if self
            .layout
            .profile_viewport_rect
            .is_some_and(|vp| !rect_contains(vp, x_dp, y_dp))
        {
            self.unfocus_all_inputs();
            return;
        }
        if let Some(r) = self.layout.profile_name_rect {
            self.profile_display_name.handle_event(event, r, ts, scale);
        }
        if let Some(r) = self.layout.upgrade_username_rect {
            self.upgrade_username.handle_event(event, r, ts, scale);
        }
        if let Some(r) = self.layout.upgrade_password_rect {
            self.upgrade_password.handle_event(event, r, ts, scale);
        }
        if let Some(r) = self.layout.upgrade_confirm_password_rect {
            self.upgrade_confirm_password
                .handle_event(event, r, ts, scale);
        }
        if let Some(r) = self.layout.upgrade_display_name_rect {
            self.upgrade_display_name.handle_event(event, r, ts, scale);
        }

        if (self
            .layout
            .profile_avatar_rect
            .is_some_and(|r| rect_contains(r, x_dp, y_dp))
            || self
                .layout
                .profile_avatar_upload_rect
                .is_some_and(|r| rect_contains(r, x_dp, y_dp)))
            && !snapshot.avatar_uploading
        {
            self.local_avatar_error = None;
            actions.push(UiAction::PickAvatarImage);
        } else if self
            .layout
            .profile_avatar_delete_rect
            .is_some_and(|r| rect_contains(r, x_dp, y_dp))
            && !snapshot.avatar_uploading
        {
            self.local_avatar_error = None;
            actions.push(UiAction::Core(CoreCommand::DeleteMyAvatar));
        } else if self
            .layout
            .profile_save_rect
            .is_some_and(|r| rect_contains(r, x_dp, y_dp))
        {
            let name = self.profile_display_name.value().trim().to_string();
            if !name.is_empty() {
                actions.push(UiAction::Core(CoreCommand::UpdateProfile {
                    display_name: name,
                }));
            }
        } else if self
            .layout
            .profile_logout_rect
            .is_some_and(|r| rect_contains(r, x_dp, y_dp))
        {
            actions.extend(self.close(snapshot));
            self.reset_session_state();
            actions.push(UiAction::Core(CoreCommand::Logout));
        } else if self
            .layout
            .upgrade_submit_rect
            .is_some_and(|r| rect_contains(r, x_dp, y_dp))
            && snapshot
                .me
                .as_ref()
                .is_some_and(|u| u.kind == UserKind::Guest)
        {
            self.submit_guest_upgrade(actions);
        }
    }

    fn route_profile_text_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        ts: &mut TextSystem,
        scale: f32,
        actions: &mut Vec<UiAction>,
    ) {
        if let Some(r) = self.layout.profile_name_rect
            && self.profile_display_name.is_focused()
        {
            match self.profile_display_name.handle_event(event, r, ts, scale) {
                TextInputOutcome::Submitted => {
                    let name = self.profile_display_name.value().trim().to_string();
                    if !name.is_empty() {
                        actions.push(UiAction::Core(CoreCommand::UpdateProfile {
                            display_name: name,
                        }));
                    }
                }
                TextInputOutcome::CopyToClipboard(t) => actions.push(UiAction::CopyToClipboard(t)),
                TextInputOutcome::RequestPaste => actions.push(UiAction::RequestPaste {
                    allow_attachments: false,
                }),
                _ => {}
            }
            return;
        }
        if !snapshot
            .me
            .as_ref()
            .is_some_and(|u| u.kind == UserKind::Guest)
        {
            return;
        }
        let inputs = [
            (self.layout.upgrade_username_rect, 0usize),
            (self.layout.upgrade_password_rect, 1usize),
            (self.layout.upgrade_confirm_password_rect, 2usize),
            (self.layout.upgrade_display_name_rect, 3usize),
        ];
        for (rect_opt, idx) in inputs {
            let Some(r) = rect_opt else { continue };
            let input = match idx {
                0 => &mut self.upgrade_username,
                1 => &mut self.upgrade_password,
                2 => &mut self.upgrade_confirm_password,
                _ => &mut self.upgrade_display_name,
            };
            if !input.is_focused() {
                continue;
            }
            match input.handle_event(event, r, ts, scale) {
                TextInputOutcome::Submitted => self.submit_guest_upgrade(actions),
                TextInputOutcome::CopyToClipboard(t) => actions.push(UiAction::CopyToClipboard(t)),
                TextInputOutcome::RequestPaste => actions.push(UiAction::RequestPaste {
                    allow_attachments: false,
                }),
                _ => {}
            }
            return;
        }
    }

    fn submit_guest_upgrade(&mut self, actions: &mut Vec<UiAction>) {
        let username = self.upgrade_username.value().trim().to_string();
        let password = self.upgrade_password.value().to_string();
        let confirm_password = self.upgrade_confirm_password.value();
        if let Err(msg) = validate_guest_upgrade(&username, &password, confirm_password) {
            self.upgrade_error = Some(msg.to_string());
            return;
        }
        self.upgrade_error = None;
        let trimmed = self.upgrade_display_name.value().trim();
        let display_name = (!trimmed.is_empty()).then(|| trimmed.to_string());
        actions.push(UiAction::Core(CoreCommand::UpgradeGuest {
            username,
            password,
            display_name,
        }));
    }

    fn handle_audio_video_click(
        &mut self,
        x: f32,
        y: f32,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) {
        if self
            .layout
            .refresh_devices_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            actions.push(UiAction::Core(CoreCommand::RefreshDevices));
        } else if self
            .layout
            .audio_in_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && (!snapshot.audio_inputs.is_empty()
                || snapshot.settings.selected_audio_input.is_some())
        {
            self.open_dropdown = Some(DeviceDropdownKind::AudioInput);
        } else if self
            .layout
            .audio_out_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && (!snapshot.audio_outputs.is_empty()
                || snapshot.settings.selected_audio_output.is_some())
        {
            self.open_dropdown = Some(DeviceDropdownKind::AudioOutput);
        } else if self
            .layout
            .camera_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && !snapshot.cameras.is_empty()
        {
            self.open_dropdown = Some(DeviceDropdownKind::Camera);
        } else if self
            .layout
            .vad_mode_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            let db = snapshot
                .settings
                .vad_threshold
                .clamp(VAD_MIN_DB, VAD_MAX_DB);
            actions.push(UiAction::Core(CoreCommand::SetVoiceMode(VoiceMode::Vad {
                threshold_db: db,
            })));
            actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(
                synced_settings_with_vad(&snapshot.settings, db),
            )));
        } else if self
            .layout
            .ptt_mode_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            let mode = VoiceMode::PushToTalk { active: false };
            let mut next = snapshot.settings.clone();
            next.voice_mode = mode;
            actions.push(UiAction::Core(CoreCommand::SetVoiceMode(mode)));
            actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(next)));
        } else if let Some(slider) = self.layout.vad_slider_rect
            && rect_contains(
                Rect::new(
                    slider.x - 6.0,
                    slider.y - 10.0,
                    slider.w + 12.0,
                    slider.h + 20.0,
                ),
                x,
                y,
            )
        {
            self.dragging_vad = true;
            let db = slider_x_to_vad_db(x, slider);
            actions.push(UiAction::Core(CoreCommand::SetVadThreshold(db)));
            actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(
                synced_settings_with_vad(&snapshot.settings, db),
            )));
        } else if self
            .layout
            .ptt_capture_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            self.capturing_ptt_key = !self.capturing_ptt_key;
        } else if self
            .layout
            .mic_test_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && (!snapshot.audio_inputs.is_empty() || snapshot.mic_test_active)
        {
            actions.push(UiAction::Core(CoreCommand::SetMicTest(
                !snapshot.mic_test_active,
            )));
        } else if self
            .layout
            .camera_preview_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && (!snapshot.cameras.is_empty() || snapshot.camera_preview_active)
        {
            actions.push(UiAction::Core(CoreCommand::SetCameraPreview(
                !snapshot.camera_preview_active,
            )));
        }
    }

    fn handle_notifications_click(
        &mut self,
        x: f32,
        y: f32,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) {
        let mut next = snapshot.settings.clone();
        if self
            .layout
            .toggle_tray_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            next.minimize_to_tray = !next.minimize_to_tray;
        } else if self
            .layout
            .toggle_notifications_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            next.notifications_enabled = !next.notifications_enabled;
        } else if self
            .layout
            .toggle_sounds_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            next.sounds_enabled = !next.sounds_enabled;
        } else if self
            .layout
            .toggle_telemetry_rect
            .is_some_and(|r| rect_contains(r, x, y))
            || self
                .layout
                .toggle_telemetry_row_rect
                .is_some_and(|r| rect_contains(r, x, y))
        {
            next.telemetry_enabled = !next.telemetry_enabled;
        } else if self
            .layout
            .toggle_gif_metadata_rect
            .is_some_and(|r| rect_contains(r, x, y))
            || self
                .layout
                .toggle_gif_metadata_row_rect
                .is_some_and(|r| rect_contains(r, x, y))
        {
            next.show_gif_metadata = !next.show_gif_metadata;
        } else {
            return;
        }
        actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(next)));
    }

    /// Renders the Settings modal overlay when open or animating closed.
    pub fn render(
        &mut self,
        ctx: &mut CallRenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) {
        if !self.is_visible() {
            self.desired_cursor = UiCursor::Default;
            return;
        }
        if is_admin_tab(self.active_tab) && !is_admin_user(snapshot) {
            self.active_tab = SettingsTab::Profile;
        }
        self.compute_layout(snapshot, ctx.ts, viewport);
        let s = safe_scale(viewport.scale);
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;

        let open_y = open_card_y(viewport);
        let start_y = closed_card_y(viewport);
        let current_y = self
            .anim_y
            .unwrap_or(if self.open { open_y } else { start_y });
        let p = ((start_y - current_y) / (start_y - open_y).max(1.0)).clamp(0.0, 1.0);
        let smooth = p * p * (3.0 - 2.0 * p);
        let backdrop_alpha = smooth * 0.6;

        let mut cursor = UiCursor::Default;

        list.rect(
            Rect::new(0.0, 0.0, viewport.width_dp(), viewport.height_dp()),
            Color::hex(0x0D0E14).with_alpha(backdrop_alpha),
        );
        let card = self.layout.card_rect;
        draw_card_with_fill(list, card, 14.0, palette::SURFACE, palette::BORDER, s);

        let nav = snap_rect(Rect::new(card.x, card.y, NAV_RAIL_W, card.h), s);
        list.rounded_rect(nav, [14.0, 0.0, 0.0, 14.0], palette::BG);
        list.rect(
            snap_rect(Rect::new(nav.right(), card.y, 1.0, card.h), s),
            palette::BORDER,
        );
        draw_text(
            list,
            ts,
            (snap_dp(nav.x + 18.0, s), snap_dp(nav.y + 22.0, s)),
            NAV_RAIL_W - 28.0,
            "НАСТРОЙКИ",
            TextStyle::sans_bold(11.0, palette::TEXT_MUTED),
            s,
        );

        for (tab, r) in &self.layout.nav_tabs {
            let active = *tab == self.active_tab;
            let hovered = self.open && self.is_hovered(*r);
            let pressed = hovered && self.pointer_down;
            if hovered {
                apply_pointer_cursor(*r, self.pointer_pos, false, &mut cursor);
            }
            if active {
                list.rounded_rect(*r, [8.0; 4], palette::SURFACE);
            } else if pressed {
                list.rounded_rect(*r, [8.0; 4], palette::CODE_BG);
            } else if hovered {
                list.rounded_rect(*r, [8.0; 4], palette::SURFACE.with_alpha(0.65));
            }
            let (label, icon) = match tab {
                SettingsTab::Profile => ("Профиль", None),
                SettingsTab::AudioVideo => ("Аудио и видео", None),
                SettingsTab::NotificationsTray => ("Уведомления и трей", None),
                SettingsTab::Admin => ("Админ", Some(Icon::Shield)),
                SettingsTab::Metrics => ("Метрики", None),
            };
            let fg = if active || hovered {
                palette::TEXT
            } else {
                palette::TEXT_SECONDARY
            };
            let mut tx = r.x + 12.0;
            if let Some(ic) = icon {
                ts.draw_icon(
                    list,
                    icons,
                    ic,
                    snap_rect(Rect::new(tx, r.y + (r.h - 15.0) * 0.5, 15.0, 15.0), s),
                    fg,
                );
                tx += 21.0;
            }
            let style = if active {
                TextStyle::sans_bold(13.5, fg)
            } else {
                TextStyle::sans(13.5, fg)
            };
            draw_text(
                list,
                ts,
                (snap_dp(tx, s), snap_dp(r.y + 8.0, s)),
                (r.right() - tx - 8.0).max(40.0),
                label,
                style,
                s,
            );
        }

        let cx = nav.right() + 24.0;
        let cw = (card.right() - 24.0 - cx).max(200.0);
        let title_str = match self.active_tab {
            SettingsTab::Profile => "Профиль",
            SettingsTab::AudioVideo => "Аудио и видео",
            SettingsTab::NotificationsTray => "Уведомления и трей",
            SettingsTab::Admin => "Управление сервером",
            SettingsTab::Metrics => "Метрики",
        };
        draw_text(
            list,
            ts,
            (snap_dp(cx, s), snap_dp(card.y + 20.0, s)),
            cw - 40.0,
            title_str,
            TextStyle::sans_bold(18.0, palette::TEXT),
            s,
        );

        let close_r = self.layout.close_rect;
        let close_hovered = self.open && self.is_hovered(close_r);
        let close_pressed = close_hovered && self.pointer_down;
        if close_hovered {
            apply_pointer_cursor(close_r, self.pointer_pos, false, &mut cursor);
        }
        if close_pressed {
            list.rounded_rect(close_r, [8.0; 4], Color::hex(0x3B3E4D));
            list.rounded_rect_border(close_r, [8.0; 4], 1.0, palette::TEXT_MUTED);
        } else if close_hovered {
            list.rounded_rect(close_r, [8.0; 4], palette::CODE_BG);
            list.rounded_rect_border(close_r, [8.0; 4], 1.0, palette::BORDER);
        }
        let close_icon_color = if close_hovered || close_pressed {
            palette::TEXT
        } else {
            palette::TEXT_SECONDARY
        };
        let close_icon_sz = 16.0;
        let close_ir = snap_rect(
            Rect::new(
                close_r.x + (close_r.w - close_icon_sz) * 0.5,
                close_r.y + (close_r.h - close_icon_sz) * 0.5,
                close_icon_sz,
                close_icon_sz,
            ),
            s,
        );
        ts.draw_icon(list, icons, Icon::Close, close_ir, close_icon_color);

        let body = Rect::new(cx, card.y + 58.0, cw, (card.h - 76.0).max(160.0));
        match self.active_tab {
            SettingsTab::Profile => self.render_profile_tab(ctx, snapshot, body, s, &mut cursor),
            SettingsTab::AudioVideo => {
                self.render_audio_video_tab(ctx, snapshot, body, s, &mut cursor)
            }
            SettingsTab::NotificationsTray => {
                self.render_notifications_tab(list, ts, snapshot, body, s, &mut cursor)
            }
            SettingsTab::Admin if is_admin_user(snapshot) => {
                self.render_admin_tab(ctx, snapshot, body, s, &mut cursor);
            }
            SettingsTab::Metrics if is_admin_user(snapshot) => {
                self.render_metrics_tab(ctx, snapshot, body, s, &mut cursor);
            }
            SettingsTab::Admin | SettingsTab::Metrics => {}
        }

        self.desired_cursor = if self.open { cursor } else { UiCursor::Default };
    }

    fn compute_layout(
        &mut self,
        snapshot: &AppStateSnapshot,
        ts: &mut TextSystem,
        viewport: Viewport,
    ) {
        let s = safe_scale(viewport.scale);
        let (vw, vh) = (viewport.width_dp(), viewport.height_dp());
        let card_w = MODAL_MAX_W.min((vw - 48.0).max(560.0));
        let card_h = MODAL_MAX_H.min((vh - 48.0).max(440.0));
        let open_y = open_card_y(viewport);
        let start_y = closed_card_y(viewport);
        self.last_open_y = open_y;
        let current_y = self
            .anim_y
            .unwrap_or(if self.open { open_y } else { start_y });
        let card = snap_rect(Rect::new((vw - card_w) * 0.5, current_y, card_w, card_h), s);

        let mut layout = SettingsModalLayout {
            card_rect: card,
            close_rect: snap_rect(Rect::new(card.right() - 48.0, card.y + 16.0, 30.0, 30.0), s),
            ..SettingsModalLayout::default()
        };

        let mut tabs = vec![
            SettingsTab::Profile,
            SettingsTab::AudioVideo,
            SettingsTab::NotificationsTray,
        ];
        if is_admin_user(snapshot) {
            tabs.push(SettingsTab::Admin);
            tabs.push(SettingsTab::Metrics);
        }
        for (i, tab) in tabs.into_iter().enumerate() {
            layout.nav_tabs.push((
                tab,
                snap_rect(
                    Rect::new(
                        card.x + 12.0,
                        card.y + 48.0 + i as f32 * 38.0,
                        NAV_RAIL_W - 24.0,
                        34.0,
                    ),
                    s,
                ),
            ));
        }

        let cx = card.x + NAV_RAIL_W + 24.0;
        let cw = (card.right() - 24.0 - cx).max(200.0);
        let cy = card.y + 58.0;

        match self.active_tab {
            SettingsTab::Profile => {
                let body_h = (card.h - 76.0).max(160.0);
                let vp = snap_rect(Rect::new(cx, cy, cw, body_h), s);
                layout.profile_viewport_rect = Some(vp);

                let is_guest = snapshot
                    .me
                    .as_ref()
                    .is_some_and(|u| u.kind == UserKind::Guest);
                let has_avatar = snapshot
                    .me
                    .as_ref()
                    .and_then(|u| u.avatar_hash.as_deref())
                    .is_some_and(|h| !h.trim().is_empty());
                let has_avatar_err = self.effective_avatar_error(snapshot).is_some();
                let content_h = profile_content_height(
                    is_guest,
                    self.upgrade_error.is_some(),
                    self.upgrade_success.is_some(),
                    has_avatar_err,
                );
                self.profile_scroll.set_bounds(vp.h, content_h, s);
                let top_y = cy - self.profile_scroll.offset_dp(s);

                let av_size = 64.0;
                layout.profile_avatar_rect = Some(snap_rect(
                    Rect::new(cx + 16.0, top_y + 12.0, av_size, av_size),
                    s,
                ));

                let upload_label = if snapshot.avatar_uploading {
                    "Загрузка..."
                } else if has_avatar {
                    "Сменить аватар"
                } else {
                    "Загрузить аватар"
                };
                let upload_x = cx + 94.0;
                let upload_w = btn_w(ts, upload_label, None, ButtonStyle::Secondary, s)
                    .max(132.0)
                    .min((cw - 110.0).max(116.0));
                layout.profile_avatar_upload_rect = Some(snap_rect(
                    Rect::new(upload_x, top_y + 44.0, upload_w, 28.0),
                    s,
                ));
                if has_avatar {
                    let del_w = btn_w(ts, "Удалить", None, ButtonStyle::Danger, s)
                        .max(84.0)
                        .min((cx + cw - 16.0 - (upload_x + upload_w + 8.0)).max(72.0));
                    layout.profile_avatar_delete_rect = Some(snap_rect(
                        Rect::new(upload_x + upload_w + 8.0, top_y + 44.0, del_w, 28.0),
                        s,
                    ));
                }

                let save_w = btn_w(ts, "Сохранить", Some(Icon::Check), ButtonStyle::Primary, s)
                    .max(116.0)
                    .min((cw - 196.0).max(108.0));
                let logout_w = btn_w(ts, "Выйти из аккаунта", None, ButtonStyle::Danger, s)
                    .max(156.0)
                    .min((cw - 120.0).max(140.0));
                let name_input_y = top_y + if has_avatar_err { 122.0 } else { 104.0 };
                layout.profile_name_rect = Some(snap_rect(
                    Rect::new(
                        cx + 16.0,
                        name_input_y,
                        (cw - 40.0 - save_w).max(160.0),
                        32.0,
                    ),
                    s,
                ));
                layout.profile_save_rect = Some(snap_rect(
                    Rect::new(cx + cw - 16.0 - save_w, name_input_y, save_w, 32.0),
                    s,
                ));
                layout.profile_logout_rect = Some(snap_rect(
                    Rect::new(cx + cw - 16.0 - logout_w, top_y + 12.0, logout_w, 30.0),
                    s,
                ));
                if is_guest {
                    let (uy, fw) = (
                        top_y + profile_second_card_y(has_avatar_err),
                        (cw - 32.0).max(160.0),
                    );
                    let submit_w = btn_w(
                        ts,
                        "Создать постоянный аккаунт",
                        Some(Icon::Check),
                        ButtonStyle::Primary,
                        s,
                    )
                    .max(224.0)
                    .min(fw);
                    layout.upgrade_username_rect =
                        Some(snap_rect(Rect::new(cx + 16.0, uy + 46.0, fw, 30.0), s));
                    layout.upgrade_password_rect =
                        Some(snap_rect(Rect::new(cx + 16.0, uy + 82.0, fw, 30.0), s));
                    layout.upgrade_confirm_password_rect =
                        Some(snap_rect(Rect::new(cx + 16.0, uy + 118.0, fw, 30.0), s));
                    layout.upgrade_display_name_rect =
                        Some(snap_rect(Rect::new(cx + 16.0, uy + 154.0, fw, 30.0), s));
                    layout.upgrade_submit_rect = Some(snap_rect(
                        Rect::new(cx + 16.0, uy + 190.0, submit_w, 32.0),
                        s,
                    ));
                }
            }
            SettingsTab::AudioVideo => {
                let dev_y = cy + if snapshot.livekit_degraded { 40.0 } else { 0.0 };
                let sel_w = (cw - 32.0).max(160.0);
                layout.refresh_devices_rect = Some(snap_rect(
                    Rect::new(cx + cw - 44.0, dev_y + 10.0, 28.0, 28.0),
                    s,
                ));
                let r_in = snap_rect(Rect::new(cx + 16.0, dev_y + 52.0, sel_w, 34.0), s);
                let r_out = snap_rect(Rect::new(cx + 16.0, dev_y + 110.0, sel_w, 34.0), s);
                let r_cam = snap_rect(Rect::new(cx + 16.0, dev_y + 168.0, sel_w, 34.0), s);
                layout.audio_in_rect = Some(r_in);
                layout.audio_out_rect = Some(r_out);
                layout.camera_rect = Some(r_cam);

                if let Some(kind) = self.open_dropdown {
                    let (anchor, devices, has_system_row): (Rect, &[MediaDevice], bool) = match kind
                    {
                        DeviceDropdownKind::AudioInput => (r_in, &snapshot.audio_inputs, true),
                        DeviceDropdownKind::AudioOutput => (r_out, &snapshot.audio_outputs, true),
                        DeviceDropdownKind::Camera => (r_cam, &snapshot.cameras, false),
                    };
                    let mut row_idx = 0usize;
                    if has_system_row {
                        layout.dropdown_items.push((
                            kind,
                            None,
                            snap_rect(
                                Rect::new(anchor.x, anchor.bottom() + 4.0, anchor.w, 30.0),
                                s,
                            ),
                        ));
                        row_idx = 1;
                    }
                    for dev in devices {
                        layout.dropdown_items.push((
                            kind,
                            Some(dev.id.clone()),
                            snap_rect(
                                Rect::new(
                                    anchor.x,
                                    anchor.bottom() + 4.0 + row_idx as f32 * 30.0,
                                    anchor.w,
                                    30.0,
                                ),
                                s,
                            ),
                        ));
                        row_idx += 1;
                    }
                }

                let voice_y = dev_y + 226.0;
                let seg_w = (cw - 36.0) * 0.5;
                layout.vad_mode_rect = Some(snap_rect(
                    Rect::new(cx + 16.0, voice_y + 38.0, seg_w, 32.0),
                    s,
                ));
                layout.ptt_mode_rect = Some(snap_rect(
                    Rect::new(cx + 20.0 + seg_w, voice_y + 38.0, seg_w, 32.0),
                    s,
                ));
                match snapshot.settings.voice_mode {
                    VoiceMode::Vad { .. } => {
                        layout.vad_slider_rect = Some(snap_rect(
                            Rect::new(cx + 16.0, voice_y + 106.0, cw - 32.0, 10.0),
                            s,
                        ));
                    }
                    VoiceMode::PushToTalk { .. } => {
                        let ptt_w = btn_w(ts, "Назначить", None, ButtonStyle::Secondary, s)
                            .max(btn_w(ts, "Нажмите...", None, ButtonStyle::Primary, s))
                            .max(120.0)
                            .min((cw - 120.0).max(110.0));
                        layout.ptt_capture_rect = Some(snap_rect(
                            Rect::new(cx + cw - 16.0 - ptt_w, voice_y + 88.0, ptt_w, 32.0),
                            s,
                        ));
                    }
                }
                let btn_y = voice_y + 146.0;
                let mut mic_w = btn_w(
                    ts,
                    "Проверить микрофон",
                    Some(Icon::Mic),
                    ButtonStyle::Secondary,
                    s,
                )
                .max(btn_w(
                    ts,
                    "Остановить тест",
                    Some(Icon::Mic),
                    ButtonStyle::Danger,
                    s,
                ))
                .max(196.0);
                let mut cam_w = btn_w(
                    ts,
                    "Проверить камеру",
                    Some(Icon::Video),
                    ButtonStyle::Secondary,
                    s,
                )
                .max(btn_w(
                    ts,
                    "Остановить превью",
                    Some(Icon::Video),
                    ButtonStyle::Danger,
                    s,
                ))
                .max(188.0);
                let avail_row = (cw - 42.0).max(200.0);
                if mic_w + cam_w > avail_row {
                    let ratio = avail_row / (mic_w + cam_w);
                    mic_w = (mic_w * ratio).floor();
                    cam_w = (avail_row - mic_w).max(80.0);
                }
                layout.mic_test_rect = Some(snap_rect(Rect::new(cx + 16.0, btn_y, mic_w, 34.0), s));
                layout.camera_preview_rect = Some(snap_rect(
                    Rect::new(cx + 16.0 + mic_w + 10.0, btn_y, cam_w, 34.0),
                    s,
                ));
                if snapshot.camera_preview_active {
                    layout.camera_preview_frame_rect = Some(snap_rect(
                        Rect::new(cx + 16.0, btn_y + 44.0, 192.0, 108.0),
                        s,
                    ));
                }
            }
            SettingsTab::NotificationsTray => {
                let sw_x = cx + cw - 58.0;
                layout.toggle_tray_rect =
                    Some(snap_rect(Rect::new(sw_x, cy + 48.0, 42.0, 22.0), s));
                layout.toggle_notifications_rect =
                    Some(snap_rect(Rect::new(sw_x, cy + 92.0, 42.0, 22.0), s));
                layout.toggle_sounds_rect =
                    Some(snap_rect(Rect::new(sw_x, cy + 136.0, 42.0, 22.0), s));
                layout.toggle_telemetry_rect =
                    Some(snap_rect(Rect::new(sw_x, cy + 180.0, 42.0, 22.0), s));
                layout.toggle_telemetry_row_rect = Some(snap_rect(
                    Rect::new(cx + 12.0, cy + 176.0, cw - 24.0, 48.0),
                    s,
                ));
                layout.toggle_gif_metadata_rect =
                    Some(snap_rect(Rect::new(sw_x, cy + 232.0, 42.0, 22.0), s));
                layout.toggle_gif_metadata_row_rect = Some(snap_rect(
                    Rect::new(cx + 12.0, cy + 228.0, cw - 24.0, 48.0),
                    s,
                ));
            }
            SettingsTab::Admin if is_admin_user(snapshot) => {
                let inv_y = cy + 88.0;
                let rotate_w = btn_w(ts, "Перевыпустить", None, ButtonStyle::Secondary, s)
                    .max(140.0)
                    .min((cw * 0.32).max(120.0));
                let copy_w = btn_w(ts, "Копировать", Some(Icon::Copy), ButtonStyle::Primary, s)
                    .max(132.0)
                    .min((cw * 0.3).max(116.0));
                let rotate_x = cx + cw - 16.0 - rotate_w;
                let copy_x = rotate_x - 8.0 - copy_w;
                layout.admin_rotate_static_rect = Some(snap_rect(
                    Rect::new(rotate_x, inv_y + 38.0, rotate_w, 34.0),
                    s,
                ));
                layout.admin_copy_static_rect =
                    Some(snap_rect(Rect::new(copy_x, inv_y + 38.0, copy_w, 34.0), s));
                let sw_x = cx + cw - 58.0;
                layout.admin_toggle_require_invite_rect =
                    Some(snap_rect(Rect::new(sw_x, inv_y + 84.0, 42.0, 22.0), s));
                layout.admin_toggle_allow_guest_rect =
                    Some(snap_rect(Rect::new(sw_x, inv_y + 116.0, 42.0, 22.0), s));
                if snapshot.last_created_invite_plaintext.is_some() {
                    let onetime_copy_w =
                        btn_w(ts, "Копировать", None, ButtonStyle::Secondary, s).max(104.0);
                    layout.admin_copy_onetime_rect = Some(snap_rect(
                        Rect::new(
                            cx + cw - 16.0 - onetime_copy_w,
                            inv_y + 148.0,
                            onetime_copy_w,
                            26.0,
                        ),
                        s,
                    ));
                }
                let users_y = inv_y
                    + if snapshot.last_created_invite_plaintext.is_some() {
                        192.0
                    } else {
                        158.0
                    };
                let create_inv_w =
                    btn_w(ts, "+ Одноразовый инвайт", None, ButtonStyle::Secondary, s)
                        .max(204.0)
                        .min((cw - 160.0).max(180.0));
                layout.admin_create_invite_rect = Some(snap_rect(
                    Rect::new(
                        cx + cw - 16.0 - create_inv_w,
                        users_y + 8.0,
                        create_inv_w,
                        30.0,
                    ),
                    s,
                ));
                let list_h = (card.bottom() - 24.0 - (users_y + 46.0)).max(90.0);
                let list_rect =
                    snap_rect(Rect::new(cx + 12.0, users_y + 46.0, cw - 24.0, list_h), s);
                layout.admin_users_viewport_rect = Some(list_rect);

                let row_h = 40.0;
                self.admin_users_scroll.set_bounds(
                    list_rect.h,
                    snapshot.admin_users.len() as f32 * row_h,
                    s,
                );
                let scroll_y = self.admin_users_scroll.offset_dp(s);
                let me_id = snapshot.me.as_ref().map(|m| m.id);
                let right_btn_w = btn_w(ts, "Разбан", None, ButtonStyle::Secondary, s)
                    .max(btn_w(ts, "Удалить", None, ButtonStyle::Danger, s))
                    .max(84.0);
                let rev_btn_w =
                    btn_w(ts, "Сбросить сессии", None, ButtonStyle::Secondary, s).max(152.0);
                for (idx, user) in snapshot.admin_users.iter().enumerate() {
                    let ry = list_rect.y + idx as f32 * row_h - scroll_y;
                    if ry + row_h < list_rect.y || ry > list_rect.bottom() || me_id == Some(user.id)
                    {
                        continue;
                    }
                    let right_r = snap_rect(
                        Rect::new(
                            list_rect.right() - 6.0 - right_btn_w,
                            ry + 6.0,
                            right_btn_w,
                            28.0,
                        ),
                        s,
                    );
                    let rev_r = snap_rect(
                        Rect::new(right_r.x - 6.0 - rev_btn_w, ry + 6.0, rev_btn_w, 28.0),
                        s,
                    );
                    layout
                        .admin_user_actions
                        .push((AdminUserAction::RevokeSessions(user.id), rev_r));
                    let second = if user.kind == UserKind::Guest {
                        AdminUserAction::DeleteGuest(user.id)
                    } else {
                        AdminUserAction::ToggleDisabled {
                            user_id: user.id,
                            disabled: user.disabled_at.is_none(),
                        }
                    };
                    layout.admin_user_actions.push((second, right_r));
                }
            }
            SettingsTab::Metrics if is_admin_user(snapshot) => {
                crate::settings_metrics_tab::compute_metrics_layout(&mut layout, cx, cy, cw, ts, s);
            }
            SettingsTab::Admin | SettingsTab::Metrics => {}
        }
        self.layout = layout;
    }
}

fn btn_w(
    ts: &mut TextSystem,
    label: &str,
    icon: Option<Icon>,
    style: ButtonStyle,
    scale: f32,
) -> f32 {
    measure_button_width(ts, label, icon, style, scale)
}

fn open_card_y(viewport: Viewport) -> f32 {
    let vh = viewport.height_dp();
    let card_h = MODAL_MAX_H.min((vh - 48.0).max(440.0));
    (vh - card_h) * 0.5
}

fn closed_card_y(viewport: Viewport) -> f32 {
    viewport.height_dp() + 100.0
}

fn slider_x_to_vad_db(x_dp: f32, slider: Rect) -> f32 {
    if slider.w <= 0.0 || !x_dp.is_finite() {
        return -42.0;
    }
    let frac = ((x_dp - slider.x) / slider.w).clamp(0.0, 1.0);
    (VAD_MIN_DB + frac * (VAD_MAX_DB - VAD_MIN_DB)).round()
}

fn key_code_to_binding(key: KeyCode) -> Option<String> {
    match key {
        KeyCode::V => Some("KeyV".to_string()),
        KeyCode::M => Some("KeyM".to_string()),
        KeyCode::A => Some("KeyA".to_string()),
        KeyCode::C => Some("KeyC".to_string()),
        KeyCode::X => Some("KeyX".to_string()),
        KeyCode::Space => Some("Space".to_string()),
        KeyCode::Other(code) => Some(format!("Key({code})")),
        _ => None,
    }
}

fn profile_content_height(
    is_guest: bool,
    has_error: bool,
    has_success: bool,
    has_avatar_error: bool,
) -> f32 {
    if is_guest {
        profile_second_card_y(has_avatar_error)
            + if has_error {
                PROFILE_UPGRADE_CARD_H_ERR
            } else {
                PROFILE_UPGRADE_CARD_H
            }
    } else if has_success {
        profile_second_card_y(has_avatar_error) + 48.0
    } else {
        profile_card_height(has_avatar_error)
    }
}

pub(crate) fn validate_guest_upgrade(
    username: &str,
    password: &str,
    confirm_password: &str,
) -> Result<(), &'static str> {
    let char_count = username.chars().count();
    if !(3..=32).contains(&char_count) {
        return Err("Логин: от 3 до 32 символов (a-z, 0-9, _, ., -)");
    }
    if !username
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err("Логин: только строчные латинские буквы, цифры и _ . -");
    }
    if password.len() < 8 {
        return Err("Пароль должен быть не короче 8 байт");
    }
    if password.len() > 128 {
        return Err("Пароль должен быть не длиннее 128 байт");
    }
    if password != confirm_password {
        return Err("Пароли не совпадают");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_guest_upgrade_rules() {
        assert!(validate_guest_upgrade("alice_1.2-3", "secret123", "secret123").is_ok());
        assert!(validate_guest_upgrade("ab", "secret123", "secret123").is_err());
        assert!(validate_guest_upgrade(&"a".repeat(33), "secret123", "secret123").is_err());
        assert!(validate_guest_upgrade("Alice", "secret123", "secret123").is_err());
        assert!(validate_guest_upgrade("алиса", "secret123", "secret123").is_err());
        assert!(validate_guest_upgrade("alice", "short", "short").is_err());
        let too_long = "p".repeat(129);
        assert!(validate_guest_upgrade("alice", &too_long, &too_long).is_err());
        assert!(validate_guest_upgrade("alice", "secret123", "secret124").is_err());
    }

    #[test]
    fn guest_upgrade_fits_inside_modal_at_default_height() {
        let vh = 560.0f32;
        let card_h = MODAL_MAX_H.min((vh - 48.0).max(440.0));
        let body_h = (card_h - 76.0).max(160.0);
        assert!(profile_content_height(true, false, false, false) <= body_h);
        assert!(profile_content_height(true, true, false, false) <= body_h);
    }
}
