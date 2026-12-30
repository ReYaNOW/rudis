//! Settings modal (`03-settings-admin.png`):
//! - Profile tab (display name update, logout, and guest -> registered upgrade)
//! - Audio & Video tab (device selectors, VAD/PTT toggle, VAD slider + mic meter,
//!   PTT key capture, mic/camera tests)
//! - Notifications & Tray tab (minimize-to-tray, notifications, sounds)
//! - Admin tab (strictly gated on `me.is_admin == true`)

use rudis_core::traits::{DeviceId, MediaDevice, VoiceMode};
use rudis_core::ui_contract::{AppStateSnapshot, AuthPhase, ClientSettingsView, CoreCommand};
use rudis_draw::{Color, Rect, palette};
use rudis_proto::{CreateInviteRequest, UpdateAdminSettingsRequest, UserKind};
use rudis_text::{Icon, TextStyle, TextSystem};
use uuid::Uuid;

use crate::call_panel::{CallRenderCtx, draw_text};
use crate::sidebar::{IconPillStyle, draw_icon_pill};
use crate::widgets::{
    ScrollArea, TextInput, TextInputOutcome, draw_card_with_fill, rect_contains, safe_scale,
    snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiInputEvent, Viewport};

const MODAL_MAX_W: f32 = 840.0;
const MODAL_MAX_H: f32 = 620.0;
const NAV_RAIL_W: f32 = 200.0;
pub(crate) const VAD_MIN_DB: f32 = -60.0;
pub(crate) const VAD_MAX_DB: f32 = -10.0;

/// Active tab inside the Settings modal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    #[default]
    Profile,
    AudioVideo,
    NotificationsTray,
    Admin,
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

    pub profile_name_rect: Option<Rect>,
    pub profile_save_rect: Option<Rect>,
    pub profile_logout_rect: Option<Rect>,
    pub upgrade_username_rect: Option<Rect>,
    pub upgrade_password_rect: Option<Rect>,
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

    pub admin_copy_static_rect: Option<Rect>,
    pub admin_rotate_static_rect: Option<Rect>,
    pub admin_copy_onetime_rect: Option<Rect>,
    pub admin_toggle_require_invite_rect: Option<Rect>,
    pub admin_toggle_allow_guest_rect: Option<Rect>,
    pub admin_create_invite_rect: Option<Rect>,
    pub admin_users_viewport_rect: Option<Rect>,
    pub admin_user_actions: Vec<(AdminUserAction, Rect)>,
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
    pub upgrade_display_name: TextInput,
    pub upgrade_error: Option<String>,
    pub open_dropdown: Option<DeviceDropdownKind>,
    pub dragging_vad: bool,
    pub capturing_ptt_key: bool,
    pub admin_users_scroll: ScrollArea,
    synced_user_id: Option<Uuid>,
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
            upgrade_display_name: TextInput::single_line("Имя (необязательно)")
                .with_font_size(14.0),
            upgrade_error: None,
            open_dropdown: None,
            dragging_vad: false,
            capturing_ptt_key: false,
            admin_users_scroll: ScrollArea::new(),
            synced_user_id: None,
            layout: SettingsModalLayout::default(),
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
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
                || self.upgrade_display_name.is_focused())
    }

    pub fn layout(&self) -> &SettingsModalLayout {
        &self.layout
    }

    /// Opens the modal on `tab` (refusing `Admin` for non-admin users).
    pub fn open_on_tab(&mut self, tab: SettingsTab, snapshot: &AppStateSnapshot) -> Vec<UiAction> {
        self.open = true;
        self.open_dropdown = None;
        self.dragging_vad = false;
        self.capturing_ptt_key = false;
        self.upgrade_error = None;
        self.sync_profile_fields(snapshot);
        self.select_tab(tab, snapshot)
    }

    /// Closes the modal and stops any active mic test or camera preview.
    pub fn close(&mut self, snapshot: &AppStateSnapshot) -> Vec<UiAction> {
        let mut actions = Vec::new();
        if self.open {
            self.open = false;
            self.open_dropdown = None;
            self.dragging_vad = false;
            self.capturing_ptt_key = false;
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

    /// Switches tabs while strictly enforcing `me.is_admin == true` for `Admin`.
    pub fn select_tab(&mut self, tab: SettingsTab, snapshot: &AppStateSnapshot) -> Vec<UiAction> {
        let mut actions = Vec::new();
        let target = if tab == SettingsTab::Admin && !is_admin_user(snapshot) {
            if self.active_tab == SettingsTab::Admin {
                SettingsTab::Profile
            } else {
                self.active_tab
            }
        } else {
            tab
        };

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
            _ => {}
        }
        actions
    }

    /// Resets session-bound state and sensitive fields (used on logout or account switch).
    pub fn reset_session_state(&mut self) {
        self.open = false;
        self.active_tab = SettingsTab::Profile;
        self.profile_display_name.set_value("");
        self.upgrade_username.set_value("");
        self.upgrade_password.set_value("");
        self.upgrade_display_name.set_value("");
        self.upgrade_error = None;
        self.open_dropdown = None;
        self.dragging_vad = false;
        self.capturing_ptt_key = false;
        self.admin_users_scroll.set_offset_dp(0.0, 1.0);
        self.synced_user_id = None;
        self.unfocus_all_inputs();
    }

    /// Syncs state with a new snapshot; leaves `Admin` immediately if `is_admin` drops.
    pub fn sync_from_snapshot(&mut self, snapshot: &AppStateSnapshot) {
        if snapshot.auth_phase != AuthPhase::Authenticated {
            self.reset_session_state();
            return;
        }
        if self.active_tab == SettingsTab::Admin && !is_admin_user(snapshot) {
            self.active_tab = SettingsTab::Profile;
            self.unfocus_all_inputs();
        }
        self.sync_profile_fields(snapshot);
    }

    fn sync_profile_fields(&mut self, snapshot: &AppStateSnapshot) {
        if let Some(me) = snapshot.me.as_ref()
            && self.synced_user_id != Some(me.id)
        {
            if self.synced_user_id.is_some() {
                self.upgrade_username.set_value("");
                self.upgrade_password.set_value("");
                self.upgrade_display_name.set_value("");
                self.upgrade_error = None;
            }
            self.synced_user_id = Some(me.id);
            self.profile_display_name.set_value(&me.display_name);
        }
    }

    fn unfocus_all_inputs(&mut self) {
        self.profile_display_name.set_focused(false);
        self.upgrade_username.set_focused(false);
        self.upgrade_password.set_focused(false);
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
        if self.active_tab == SettingsTab::Admin && !is_admin_user(snapshot) {
            self.active_tab = SettingsTab::Profile;
        }
        self.compute_layout(snapshot, viewport);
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
                    self.handle_profile_click(event, snapshot, ts, s, &mut actions)
                }
                SettingsTab::AudioVideo => {
                    self.handle_audio_video_click(*x_dp, *y_dp, snapshot, &mut actions)
                }
                SettingsTab::NotificationsTray => {
                    self.handle_notifications_click(*x_dp, *y_dp, snapshot, &mut actions)
                }
                SettingsTab::Admin if is_admin_user(snapshot) => {
                    self.handle_admin_click(*x_dp, *y_dp, snapshot, &mut actions);
                }
                SettingsTab::Admin => {}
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
        if let Some(r) = self.layout.profile_name_rect {
            self.profile_display_name.handle_event(event, r, ts, scale);
        }
        if let Some(r) = self.layout.upgrade_username_rect {
            self.upgrade_username.handle_event(event, r, ts, scale);
        }
        if let Some(r) = self.layout.upgrade_password_rect {
            self.upgrade_password.handle_event(event, r, ts, scale);
        }
        if let Some(r) = self.layout.upgrade_display_name_rect {
            self.upgrade_display_name.handle_event(event, r, ts, scale);
        }

        if self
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
                TextInputOutcome::RequestPaste => actions.push(UiAction::RequestPaste),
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
            (self.layout.upgrade_display_name_rect, 2usize),
        ];
        for (rect_opt, idx) in inputs {
            let Some(r) = rect_opt else { continue };
            let input = match idx {
                0 => &mut self.upgrade_username,
                1 => &mut self.upgrade_password,
                _ => &mut self.upgrade_display_name,
            };
            if !input.is_focused() {
                continue;
            }
            match input.handle_event(event, r, ts, scale) {
                TextInputOutcome::Submitted => self.submit_guest_upgrade(actions),
                TextInputOutcome::CopyToClipboard(t) => actions.push(UiAction::CopyToClipboard(t)),
                TextInputOutcome::RequestPaste => actions.push(UiAction::RequestPaste),
                _ => {}
            }
            return;
        }
    }

    fn submit_guest_upgrade(&mut self, actions: &mut Vec<UiAction>) {
        let username = self.upgrade_username.value().trim().to_string();
        let password = self.upgrade_password.value().to_string();
        if username.is_empty() {
            self.upgrade_error = Some("Введите логин".to_string());
            return;
        }
        if password.len() < 8 {
            self.upgrade_error = Some("Пароль должен быть не короче 8 символов".to_string());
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
            && !snapshot.audio_inputs.is_empty()
        {
            self.open_dropdown = Some(DeviceDropdownKind::AudioInput);
        } else if self
            .layout
            .audio_out_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && !snapshot.audio_outputs.is_empty()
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
        } else {
            return;
        }
        actions.push(UiAction::Core(CoreCommand::UpdateClientSettings(next)));
    }

    fn handle_admin_click(
        &mut self,
        x: f32,
        y: f32,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) {
        if !is_admin_user(snapshot) {
            return;
        }
        if self
            .layout
            .admin_copy_static_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && let Some(ov) = snapshot.admin_overview.as_ref()
        {
            actions.push(UiAction::CopyToClipboard(ov.static_invite_code.clone()));
        } else if self
            .layout
            .admin_rotate_static_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            actions.push(UiAction::Core(CoreCommand::AdminRotateStaticInvite));
        } else if self
            .layout
            .admin_copy_onetime_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && let Some(code) = snapshot.last_created_invite_plaintext.as_ref()
        {
            actions.push(UiAction::CopyToClipboard(code.clone()));
        } else if self
            .layout
            .admin_toggle_require_invite_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && let Some(ov) = snapshot.admin_overview.as_ref()
        {
            actions.push(UiAction::Core(CoreCommand::AdminUpdateSettings(
                UpdateAdminSettingsRequest {
                    require_invite_code: Some(!ov.settings.require_invite_code),
                    allow_guest_join: None,
                    max_attachment_bytes: None,
                },
            )));
        } else if self
            .layout
            .admin_toggle_allow_guest_rect
            .is_some_and(|r| rect_contains(r, x, y))
            && let Some(ov) = snapshot.admin_overview.as_ref()
        {
            actions.push(UiAction::Core(CoreCommand::AdminUpdateSettings(
                UpdateAdminSettingsRequest {
                    require_invite_code: None,
                    allow_guest_join: Some(!ov.settings.allow_guest_join),
                    max_attachment_bytes: None,
                },
            )));
        } else if self
            .layout
            .admin_create_invite_rect
            .is_some_and(|r| rect_contains(r, x, y))
        {
            actions.push(UiAction::Core(CoreCommand::AdminCreateInvite(
                CreateInviteRequest {
                    max_uses: Some(1),
                    expires_in_hours: Some(24),
                },
            )));
        } else if let Some((act, _)) = self
            .layout
            .admin_user_actions
            .iter()
            .find(|(_, r)| rect_contains(*r, x, y))
        {
            let cmd = match *act {
                AdminUserAction::RevokeSessions(user_id) => {
                    CoreCommand::AdminRevokeUserSessions { user_id }
                }
                AdminUserAction::ToggleDisabled { user_id, disabled } => {
                    CoreCommand::AdminSetUserDisabled { user_id, disabled }
                }
                AdminUserAction::DeleteGuest(user_id) => CoreCommand::AdminDeleteUser { user_id },
            };
            actions.push(UiAction::Core(cmd));
        }
    }

    /// Renders the Settings modal overlay when open.
    pub fn render(
        &mut self,
        ctx: &mut CallRenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) {
        if !self.open {
            return;
        }
        if self.active_tab == SettingsTab::Admin && !is_admin_user(snapshot) {
            self.active_tab = SettingsTab::Profile;
        }
        self.compute_layout(snapshot, viewport);
        let s = safe_scale(viewport.scale);
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;

        list.rect(
            Rect::new(0.0, 0.0, viewport.width_dp(), viewport.height_dp()),
            Color::hex(0x0D0E14).with_alpha(0.68),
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
            if active {
                list.rounded_rect(*r, [8.0; 4], palette::SURFACE);
            }
            let (label, icon) = match tab {
                SettingsTab::Profile => ("Профиль", None),
                SettingsTab::AudioVideo => ("Аудио и видео", None),
                SettingsTab::NotificationsTray => ("Уведомления и трей", None),
                SettingsTab::Admin => ("Админ", Some(Icon::Shield)),
            };
            let fg = if active {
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
        draw_icon_pill(
            list,
            ts,
            icons,
            self.layout.close_rect,
            Icon::Close,
            IconPillStyle {
                hovered: false,
                pressed: false,
                color: palette::TEXT_SECONDARY,
            },
        );

        let body = Rect::new(cx, card.y + 58.0, cw, (card.h - 76.0).max(160.0));
        match self.active_tab {
            SettingsTab::Profile => self.render_profile_tab(list, ts, icons, snapshot, body, s),
            SettingsTab::AudioVideo => self.render_audio_video_tab(ctx, snapshot, body, s),
            SettingsTab::NotificationsTray => {
                self.render_notifications_tab(list, ts, snapshot, body, s)
            }
            SettingsTab::Admin if is_admin_user(snapshot) => {
                self.render_admin_tab(list, ts, icons, snapshot, body, s);
            }
            SettingsTab::Admin => {}
        }
    }

    fn compute_layout(&mut self, snapshot: &AppStateSnapshot, viewport: Viewport) {
        let s = safe_scale(viewport.scale);
        let (vw, vh) = (viewport.width_dp(), viewport.height_dp());
        let card_w = MODAL_MAX_W.min((vw - 48.0).max(560.0));
        let card_h = MODAL_MAX_H.min((vh - 48.0).max(440.0));
        let card = snap_rect(
            Rect::new((vw - card_w) * 0.5, (vh - card_h) * 0.5, card_w, card_h),
            s,
        );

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
                layout.profile_name_rect = Some(snap_rect(
                    Rect::new(cx + 16.0, cy + 92.0, (cw - 148.0).max(160.0), 36.0),
                    s,
                ));
                layout.profile_save_rect = Some(snap_rect(
                    Rect::new(cx + cw - 124.0, cy + 92.0, 108.0, 36.0),
                    s,
                ));
                layout.profile_logout_rect = Some(snap_rect(
                    Rect::new(cx + cw - 172.0, cy + 20.0, 156.0, 32.0),
                    s,
                ));
                if snapshot
                    .me
                    .as_ref()
                    .is_some_and(|u| u.kind == UserKind::Guest)
                {
                    let (uy, fw) = (cy + 164.0, (cw - 32.0).max(160.0));
                    layout.upgrade_username_rect =
                        Some(snap_rect(Rect::new(cx + 16.0, uy + 62.0, fw, 36.0), s));
                    layout.upgrade_password_rect =
                        Some(snap_rect(Rect::new(cx + 16.0, uy + 108.0, fw, 36.0), s));
                    layout.upgrade_display_name_rect =
                        Some(snap_rect(Rect::new(cx + 16.0, uy + 154.0, fw, 36.0), s));
                    layout.upgrade_submit_rect =
                        Some(snap_rect(Rect::new(cx + 16.0, uy + 204.0, 224.0, 36.0), s));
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
                    let (anchor, devices): (Rect, &[MediaDevice]) = match kind {
                        DeviceDropdownKind::AudioInput => (r_in, &snapshot.audio_inputs),
                        DeviceDropdownKind::AudioOutput => (r_out, &snapshot.audio_outputs),
                        DeviceDropdownKind::Camera => (r_cam, &snapshot.cameras),
                    };
                    for (idx, dev) in devices.iter().enumerate() {
                        layout.dropdown_items.push((
                            kind,
                            Some(dev.id.clone()),
                            snap_rect(
                                Rect::new(
                                    anchor.x,
                                    anchor.bottom() + 4.0 + idx as f32 * 30.0,
                                    anchor.w,
                                    30.0,
                                ),
                                s,
                            ),
                        ));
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
                        layout.ptt_capture_rect = Some(snap_rect(
                            Rect::new(cx + cw - 136.0, voice_y + 88.0, 120.0, 32.0),
                            s,
                        ));
                    }
                }
                let btn_y = voice_y + 146.0;
                layout.mic_test_rect = Some(snap_rect(Rect::new(cx + 16.0, btn_y, 174.0, 34.0), s));
                layout.camera_preview_rect =
                    Some(snap_rect(Rect::new(cx + 200.0, btn_y, 166.0, 34.0), s));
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
            }
            SettingsTab::Admin if is_admin_user(snapshot) => {
                let inv_y = cy + 88.0;
                layout.admin_rotate_static_rect = Some(snap_rect(
                    Rect::new(cx + cw - 164.0, inv_y + 38.0, 148.0, 34.0),
                    s,
                ));
                layout.admin_copy_static_rect = Some(snap_rect(
                    Rect::new(cx + cw - 300.0, inv_y + 38.0, 128.0, 34.0),
                    s,
                ));
                let sw_x = cx + cw - 58.0;
                layout.admin_toggle_require_invite_rect =
                    Some(snap_rect(Rect::new(sw_x, inv_y + 84.0, 42.0, 22.0), s));
                layout.admin_toggle_allow_guest_rect =
                    Some(snap_rect(Rect::new(sw_x, inv_y + 116.0, 42.0, 22.0), s));
                if snapshot.last_created_invite_plaintext.is_some() {
                    layout.admin_copy_onetime_rect = Some(snap_rect(
                        Rect::new(cx + cw - 120.0, inv_y + 148.0, 104.0, 26.0),
                        s,
                    ));
                }
                let users_y = inv_y
                    + if snapshot.last_created_invite_plaintext.is_some() {
                        192.0
                    } else {
                        158.0
                    };
                layout.admin_create_invite_rect = Some(snap_rect(
                    Rect::new(cx + cw - 232.0, users_y + 8.0, 216.0, 30.0),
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
                for (idx, user) in snapshot.admin_users.iter().enumerate() {
                    let ry = list_rect.y + idx as f32 * row_h - scroll_y;
                    if ry + row_h < list_rect.y || ry > list_rect.bottom() || me_id == Some(user.id)
                    {
                        continue;
                    }
                    let right_r =
                        snap_rect(Rect::new(list_rect.right() - 86.0, ry + 6.0, 80.0, 28.0), s);
                    let rev_r = snap_rect(Rect::new(right_r.x - 158.0, ry + 6.0, 152.0, 28.0), s);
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
            SettingsTab::Admin => {}
        }
        self.layout = layout;
    }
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
