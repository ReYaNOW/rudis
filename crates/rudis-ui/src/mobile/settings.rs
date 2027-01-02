//! Mobile `Settings` screen (`ScreenId::Settings`, O1 navigation without bottom tab bar).
//!
//! Layout follows `docs/superpowers/specs/assets/stage3-android/05-settings-profile.png`:
//! - Header `← Настройки`.
//! - Profile card: circular avatar with edit badge (`ShellEffect::OpenAvatarPicker`),
//!   display name, `@username`, server host + connection status + ping in `мс`.
//! - Guest upgrade card when `me.kind == UserKind::Guest`.
//! - Sections: `АУДИО И ВИДЕО`, `УВЕДОМЛЕНИЯ И ЧАТ`, `ПАМЯТЬ И АККАУНТ`
//!   (formatted `media_cache_bytes` + «Очистить», «Выйти из аккаунта`), version footer.

use std::collections::HashMap;

use rudis_core::traits::VoiceMode;
use rudis_core::ui_contract::{
    AppStateSnapshot, ClientSettingsView, CoreCommand, WsConnectionState,
};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::{EffectiveNetworkMode, NetworkModePreference, UserKind};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};

use crate::avatar_cache::{AvatarTextureCache, UserAvatarSpec, draw_user_avatar};
use crate::call_context_menu::local_rtt_ms;
use crate::settings_modal::validate_guest_upgrade;
use crate::widgets::{rect_contains, round_px, snap_rect};

use super::gesture::{GestureDrag, GestureNodeId, GestureTarget, safe_mobile_scale};
use super::icons::{draw_icon, draw_logout_icon};
use super::ime::{
    AutofillHint, COMPOSER_MIN_HEIGHT_DP, ImeAction, ImeFieldId, ImeFieldSpec, ImeInputType,
    ImeLayer,
};
use super::stack::ScreenId;
use super::{MobileInsets, ShellEffect};

/// Reserved `GestureNodeId` range for `MobileSettingsScreen`.
pub(crate) const SETTINGS_NODE_MIN: u64 = 60_000;
pub(crate) const SETTINGS_NODE_MAX: u64 = 69_999;

const NODE_SETTINGS_SCROLL: GestureNodeId = GestureNodeId(60_000);
const NODE_SETTINGS_BACK: GestureNodeId = GestureNodeId(60_001);
const NODE_SETTINGS_AVATAR: GestureNodeId = GestureNodeId(60_002);
const NODE_SETTINGS_DELETE_AVATAR: GestureNodeId = GestureNodeId(60_003);
const NODE_SETTINGS_GUEST_UPGRADE_CARD: GestureNodeId = GestureNodeId(60_004);
const NODE_SETTINGS_UPGRADE_USERNAME: GestureNodeId = GestureNodeId(60_005);
const NODE_SETTINGS_UPGRADE_PASSWORD: GestureNodeId = GestureNodeId(60_006);
const NODE_SETTINGS_UPGRADE_SUBMIT: GestureNodeId = GestureNodeId(60_007);
const NODE_SETTINGS_UPGRADE_CANCEL: GestureNodeId = GestureNodeId(60_008);
const NODE_SETTINGS_VOICE_MODE: GestureNodeId = GestureNodeId(60_010);
const NODE_SETTINGS_AI_NOISE: GestureNodeId = GestureNodeId(60_011);
const NODE_SETTINGS_AUDIO_OUTPUT: GestureNodeId = GestureNodeId(60_012);
const NODE_SETTINGS_DEVICES: GestureNodeId = GestureNodeId(60_013);
const NODE_SETTINGS_NOTIFICATIONS: GestureNodeId = GestureNodeId(60_020);
const NODE_SETTINGS_SOUNDS: GestureNodeId = GestureNodeId(60_021);
const NODE_SETTINGS_AUTOSCROLL: GestureNodeId = GestureNodeId(60_022);
const NODE_SETTINGS_GIF_META: GestureNodeId = GestureNodeId(60_023);
const NODE_SETTINGS_CLEAR_CACHE: GestureNodeId = GestureNodeId(60_030);
const NODE_SETTINGS_LOGOUT: GestureNodeId = GestureNodeId(60_031);
const NODE_SETTINGS_NET_AUTO: GestureNodeId = GestureNodeId(60_040);
const NODE_SETTINGS_NET_NORMAL: GestureNodeId = GestureNodeId(60_041);
const NODE_SETTINGS_NET_LOWBW: GestureNodeId = GestureNodeId(60_042);

/// Recorded layout geometry from the last render of [`MobileSettingsScreen`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MobileSettingsLayout {
    pub has_bottom_tab_bar: bool,
    pub header_title: String,
    pub back_rect: Rect,
    pub avatar_rect: Rect,
    pub guest_upgrade_card_rect: Option<Rect>,
    pub guest_upgrade_title: Option<String>,
    pub guest_upgrade_form_open: bool,
    pub guest_upgrade_username_rect: Option<Rect>,
    pub guest_upgrade_password_rect: Option<Rect>,
    pub guest_upgrade_submit_rect: Option<Rect>,
    pub guest_upgrade_cancel_rect: Option<Rect>,
    pub guest_upgrade_error: Option<String>,
    pub network_mode_auto_rect: Rect,
    pub network_mode_normal_rect: Rect,
    pub network_mode_lowbw_rect: Rect,
    pub network_mode_status: String,
    pub voice_mode_row_rect: Rect,
    pub ai_noise_row_rect: Rect,
    pub audio_output_row_rect: Rect,
    pub devices_row_rect: Rect,
    pub notifications_row_rect: Rect,
    pub sounds_row_rect: Rect,
    pub autoscroll_row_rect: Rect,
    pub gif_meta_row_rect: Rect,
    pub cache_subtitle: String,
    pub clear_cache_button_rect: Rect,
    pub logout_row_rect: Rect,
    pub version_label: String,
}

/// Outcome of handling a tap on [`MobileSettingsScreen`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsTapOutcome {
    pub commands: Vec<CoreCommand>,
    pub shell_effects: Vec<ShellEffect>,
    pub pop_settings: bool,
    pub focus_field: Option<Option<ImeFieldId>>,
    pub clear_upgrade_fields: bool,
}

#[derive(Clone, Debug)]
enum SettingsHitAction {
    Back,
    PickAvatar,
    DeleteAvatar,
    OpenGuestUpgrade,
    FocusUpgradeUsername,
    FocusUpgradePassword,
    SubmitGuestUpgrade,
    CancelGuestUpgrade,
    SetNetworkMode(NetworkModePreference),
    ToggleVoiceMode,
    ToggleAiNoise,
    CycleAudioOutput,
    RefreshDevices,
    ToggleNotifications,
    ToggleSounds,
    ToggleAutoscroll,
    ToggleGifMeta,
    ClearMediaCache,
    Logout,
}

/// Arguments for [`MobileSettingsScreen::render`].
pub(crate) struct SettingsRenderArgs<'a> {
    pub list: &'a mut DrawList,
    pub text: &'a mut TextSystem,
    pub icons: &'a mut IconRasterizer,
    pub avatars: &'a mut AvatarTextureCache,
    pub snapshot: &'a AppStateSnapshot,
    pub ime_texts: &'a HashMap<ImeFieldId, String>,
    pub focused_field: Option<ImeFieldId>,
    pub native_ime_overlay: bool,
    pub insets: MobileInsets,
    pub viewport_px: (u32, u32),
    pub scale: f32,
}

/// Stateful controller for the O1 mobile `Settings` screen.
#[derive(Clone, Debug, Default)]
pub struct MobileSettingsScreen {
    layout: MobileSettingsLayout,
    scroll_y_px: f32,
    max_scroll_px: i32,
    hits: Vec<(GestureNodeId, Rect, SettingsHitAction)>,
    cached_settings: ClientSettingsView,
    cached_audio_outputs: Vec<String>,
    guest_upgrade_open: bool,
    guest_upgrade_error: Option<String>,
    viewport_height_px: f32,
    content_height_px: f32,
    last_render_scroll_y_px: f32,
    last_clip_top_px: f32,
    last_clip_bottom_px: f32,
    pending_scroll_field: Option<ImeFieldId>,
    needs_scroll_redraw: bool,
}

impl MobileSettingsScreen {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn layout(&self) -> &MobileSettingsLayout {
        &self.layout
    }

    #[must_use]
    pub fn scroll_y_px(&self) -> f32 {
        self.scroll_y_px
    }

    #[must_use]
    pub fn max_scroll_px(&self) -> i32 {
        self.max_scroll_px
    }

    pub fn scroll_by_px(&mut self, dy_px: f32) {
        if !dy_px.is_finite() {
            return;
        }
        let max = self.max_scroll_px.max(0) as f32;
        self.scroll_y_px = (self.scroll_y_px + dy_px).clamp(0.0, max).round();
    }

    pub fn set_scroll_y_px(&mut self, pos_px: f32) {
        if !pos_px.is_finite() {
            return;
        }
        let max = self.max_scroll_px.max(0) as f32;
        self.scroll_y_px = pos_px.clamp(0.0, max).round();
    }

    pub fn reset(&mut self) {
        self.scroll_y_px = 0.0;
        self.max_scroll_px = 0;
        self.viewport_height_px = 0.0;
        self.content_height_px = 0.0;
        self.last_render_scroll_y_px = 0.0;
        self.last_clip_top_px = 0.0;
        self.last_clip_bottom_px = 0.0;
        self.pending_scroll_field = None;
        self.needs_scroll_redraw = false;
        self.hits.clear();
        self.layout = MobileSettingsLayout::default();
        self.guest_upgrade_open = false;
        self.guest_upgrade_error = None;
    }

    pub fn take_scroll_redraw_needed(&mut self) -> bool {
        std::mem::take(&mut self.needs_scroll_redraw)
    }

    fn field_rect_dp(&self, field: ImeFieldId) -> Option<Rect> {
        let r = match field {
            ImeFieldId::SettingsUpgradeUsername => self.layout.guest_upgrade_username_rect,
            ImeFieldId::SettingsUpgradePassword => self.layout.guest_upgrade_password_rect,
            _ => None,
        }?;
        (r.w > 0.0 && r.h > 0.0).then_some(r)
    }

    /// Adjusts vertical scroll so `field` stays visible below the Settings
    /// header and above the software keyboard with a 16 dp margin.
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
        let top_dp = (insets.top_px.max(0) as f32 / s).round();
        let visible_top = ((top_dp + 52.0) * s).round();
        let effective_bottom_px = insets.ime_px.max(insets.bottom_px).max(0) as f32;
        let visible_bottom = (self.viewport_height_px - effective_bottom_px)
            .max(visible_top)
            .round();
        let body_h_px = (visible_bottom - visible_top).max(0.0);
        let max_scroll = (self.content_height_px - body_h_px).max(0.0);
        self.max_scroll_px = max_scroll.round() as i32;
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

    /// Validates and submits the inline guest-upgrade form.
    pub fn submit_guest_upgrade(
        &mut self,
        ime_texts: &HashMap<ImeFieldId, String>,
    ) -> SettingsTapOutcome {
        let mut out = SettingsTapOutcome::default();
        if !self.guest_upgrade_open {
            return out;
        }
        let username = ime_texts
            .get(&ImeFieldId::SettingsUpgradeUsername)
            .map(String::as_str)
            .unwrap_or("")
            .trim();
        let password = ime_texts
            .get(&ImeFieldId::SettingsUpgradePassword)
            .map(String::as_str)
            .unwrap_or("");
        if let Err(msg) = validate_guest_upgrade(username, password, password) {
            self.guest_upgrade_error = Some(msg.to_owned());
            let focus_target = if username.is_empty() || msg.starts_with("Логин") {
                ImeFieldId::SettingsUpgradeUsername
            } else {
                ImeFieldId::SettingsUpgradePassword
            };
            out.focus_field = Some(Some(focus_target));
            return out;
        }
        self.guest_upgrade_error = None;
        self.guest_upgrade_open = false;
        out.commands.push(CoreCommand::UpgradeGuest {
            username: username.to_owned(),
            password: password.to_owned(),
            display_name: None,
        });
        out.focus_field = Some(None);
        out.clear_upgrade_fields = true;
        out
    }

    pub fn clear_guest_upgrade(&mut self) {
        self.guest_upgrade_open = false;
        self.guest_upgrade_error = None;
    }

    pub fn clear_guest_upgrade_error(&mut self) {
        self.guest_upgrade_error = None;
    }

    /// Collects active native Android `EditText` overlays for the guest upgrade form.
    #[must_use]
    pub fn collect_ime_fields(
        &self,
        ime_texts: &HashMap<ImeFieldId, String>,
        focused: Option<ImeFieldId>,
        scale: f32,
    ) -> Vec<ImeFieldSpec> {
        if !self.guest_upgrade_open {
            return Vec::new();
        }
        let s = safe_mobile_scale(scale);
        let h = (COMPOSER_MIN_HEIGHT_DP * s).round() as i32;
        let to_px = |r: Rect| {
            Rect::new(
                (r.x * s).round(),
                (r.y * s).round(),
                (r.w * s).round(),
                (r.h * s).round(),
            )
        };
        let mut fields = Vec::new();
        if let Some(r) = self.layout.guest_upgrade_username_rect {
            fields.push(ImeFieldSpec {
                id: ImeFieldId::SettingsUpgradeUsername,
                layer: ImeLayer::Screen(ScreenId::Settings),
                rect_px: to_px(r),
                text: ime_texts
                    .get(&ImeFieldId::SettingsUpgradeUsername)
                    .cloned()
                    .unwrap_or_default(),
                placeholder: "Логин".to_owned(),
                input_type: ImeInputType::Username,
                ime_action: ImeAction::Next,
                autofill_hint: AutofillHint::NewUsername,
                focused: focused == Some(ImeFieldId::SettingsUpgradeUsername),
                multiline: false,
                min_height_px: h,
                max_height_px: h,
            });
        }
        if let Some(r) = self.layout.guest_upgrade_password_rect {
            fields.push(ImeFieldSpec {
                id: ImeFieldId::SettingsUpgradePassword,
                layer: ImeLayer::Screen(ScreenId::Settings),
                rect_px: to_px(r),
                text: ime_texts
                    .get(&ImeFieldId::SettingsUpgradePassword)
                    .cloned()
                    .unwrap_or_default(),
                placeholder: "Пароль (от 8 символов)".to_owned(),
                input_type: ImeInputType::Password,
                ime_action: ImeAction::Done,
                autofill_hint: AutofillHint::NewPassword,
                focused: focused == Some(ImeFieldId::SettingsUpgradePassword),
                multiline: false,
                min_height_px: h,
                max_height_px: h,
            });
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

    /// Hit-tests `(x_px, y_px)` against interactive rows and buttons.
    #[must_use]
    pub fn hit_test(&self, x_px: f32, y_px: f32, scale: f32) -> GestureTarget {
        let s = safe_mobile_scale(scale);
        let (x, y) = (x_px / s, y_px / s);
        for (node, rect, _) in self.hits.iter().rev() {
            if rect_contains(*rect, x, y) {
                return GestureTarget {
                    tap: Some(*node),
                    drag: GestureDrag::Scroll(NODE_SETTINGS_SCROLL),
                    ..GestureTarget::default()
                };
            }
        }
        GestureTarget {
            drag: GestureDrag::Scroll(NODE_SETTINGS_SCROLL),
            ..GestureTarget::default()
        }
    }

    /// Dispatches a tap on a settings control.
    pub fn handle_tap(
        &mut self,
        node_id: GestureNodeId,
        ime_texts: &HashMap<ImeFieldId, String>,
    ) -> SettingsTapOutcome {
        let Some(action) = self
            .hits
            .iter()
            .rev()
            .find(|(id, _, _)| *id == node_id)
            .map(|(_, _, a)| a.clone())
        else {
            return SettingsTapOutcome::default();
        };

        let mut out = SettingsTapOutcome::default();
        match action {
            SettingsHitAction::Back => out.pop_settings = true,
            SettingsHitAction::PickAvatar => out.shell_effects.push(ShellEffect::OpenAvatarPicker),
            SettingsHitAction::DeleteAvatar => out.commands.push(CoreCommand::DeleteMyAvatar),
            SettingsHitAction::OpenGuestUpgrade => {
                self.guest_upgrade_open = true;
                self.guest_upgrade_error = None;
                out.focus_field = Some(Some(ImeFieldId::SettingsUpgradeUsername));
            }
            SettingsHitAction::FocusUpgradeUsername => {
                out.focus_field = Some(Some(ImeFieldId::SettingsUpgradeUsername));
            }
            SettingsHitAction::FocusUpgradePassword => {
                out.focus_field = Some(Some(ImeFieldId::SettingsUpgradePassword));
            }
            SettingsHitAction::CancelGuestUpgrade => {
                self.guest_upgrade_open = false;
                self.guest_upgrade_error = None;
                out.focus_field = Some(None);
                out.clear_upgrade_fields = true;
            }
            SettingsHitAction::SubmitGuestUpgrade => {
                return self.submit_guest_upgrade(ime_texts);
            }
            SettingsHitAction::SetNetworkMode(pref) => {
                self.cached_settings.network_mode_pref = pref;
                out.commands
                    .push(CoreCommand::SetNetworkModePreference(pref));
            }
            SettingsHitAction::ToggleVoiceMode => {
                if matches!(
                    self.cached_settings.voice_mode,
                    VoiceMode::PushToTalk { .. }
                ) {
                    let mut next = self.cached_settings.clone();
                    next.voice_mode = VoiceMode::Vad {
                        threshold_db: next.vad_threshold,
                    };
                    self.cached_settings = next.clone();
                    out.commands
                        .push(CoreCommand::UpdateClientSettings(Box::new(next)));
                }
            }
            SettingsHitAction::ToggleAiNoise => {
                let mut next = self.cached_settings.clone();
                next.ai_noise_suppression = !next.ai_noise_suppression;
                self.cached_settings = next.clone();
                out.commands
                    .push(CoreCommand::UpdateClientSettings(Box::new(next)));
            }
            SettingsHitAction::CycleAudioOutput => {
                if !self.cached_audio_outputs.is_empty() {
                    let cur = self
                        .cached_settings
                        .selected_audio_output
                        .as_deref()
                        .and_then(|id| self.cached_audio_outputs.iter().position(|d| d == id))
                        .unwrap_or(0);
                    let next = (cur + 1) % self.cached_audio_outputs.len();
                    if let Some(dev_id) = self.cached_audio_outputs.get(next).cloned() {
                        self.cached_settings.selected_audio_output = Some(dev_id.clone());
                        out.commands.push(CoreCommand::SelectDevices {
                            audio_in: self.cached_settings.selected_audio_input.clone(),
                            audio_out: Some(dev_id),
                            camera: self.cached_settings.selected_camera.clone(),
                        });
                    }
                } else {
                    out.commands.push(CoreCommand::RefreshDevices);
                }
            }
            SettingsHitAction::RefreshDevices => out.commands.push(CoreCommand::RefreshDevices),
            SettingsHitAction::ToggleNotifications => {
                let mut next = self.cached_settings.clone();
                next.notifications_enabled = !next.notifications_enabled;
                self.cached_settings = next.clone();
                out.commands
                    .push(CoreCommand::UpdateClientSettings(Box::new(next)));
            }
            SettingsHitAction::ToggleSounds => {
                let mut next = self.cached_settings.clone();
                next.sounds_enabled = !next.sounds_enabled;
                self.cached_settings = next.clone();
                out.commands
                    .push(CoreCommand::UpdateClientSettings(Box::new(next)));
            }
            SettingsHitAction::ToggleAutoscroll => {
                let mut next = self.cached_settings.clone();
                next.autoscroll_on_typing = !next.autoscroll_on_typing;
                self.cached_settings = next.clone();
                out.commands
                    .push(CoreCommand::UpdateClientSettings(Box::new(next)));
            }
            SettingsHitAction::ToggleGifMeta => {
                let mut next = self.cached_settings.clone();
                next.show_gif_metadata = !next.show_gif_metadata;
                self.cached_settings = next.clone();
                out.commands
                    .push(CoreCommand::UpdateClientSettings(Box::new(next)));
            }
            SettingsHitAction::ClearMediaCache => out.commands.push(CoreCommand::ClearMediaCache),
            SettingsHitAction::Logout => out.commands.push(CoreCommand::Logout),
        }
        out
    }

    /// Renders the O1 `Settings` screen without a bottom tab bar.
    pub(crate) fn render(&mut self, mut args: SettingsRenderArgs<'_>) {
        self.hits.clear();
        self.layout = MobileSettingsLayout::default();

        if args.viewport_px.0 == 0 || args.viewport_px.1 == 0 {
            return;
        }
        let s = safe_mobile_scale(args.scale);
        let vw = (args.viewport_px.0 as f32 / s).round();
        let vh = (args.viewport_px.1 as f32 / s).round();
        if vw <= 0.0 || vh <= 0.0 {
            return;
        }

        self.cached_settings = args.snapshot.settings.clone();
        self.cached_audio_outputs = args
            .snapshot
            .audio_outputs
            .iter()
            .map(|d| d.id.clone())
            .collect();

        args.list
            .rounded_rect(Rect::new(0.0, 0.0, vw, vh), [0.0; 4], palette::BG);

        let top_dp = (args.insets.top_px.max(0) as f32 / s).round();
        let bot_dp = (args.insets.bottom_px.max(args.insets.ime_px).max(0) as f32 / s).round();
        let header_h = 52.0;
        let header_bottom = (top_dp + header_h).round();
        let pad = 16.0;
        let iw = (vw - pad * 2.0).max(120.0);

        let scroll_dp = self.scroll_y_px.round() / s;
        self.viewport_height_px = args.viewport_px.1 as f32;
        self.last_render_scroll_y_px = self.scroll_y_px.round();
        let body_top = header_bottom;
        let body_h = (vh - body_top - bot_dp).max(0.0);
        let body_clip = Rect::new(0.0, body_top, vw, body_h);
        self.last_clip_top_px = (body_top * s).round();
        self.last_clip_bottom_px = ((body_top + body_h) * s).round();
        args.list.push_clip(body_clip);

        let mut cy = body_top + 12.0 - scroll_dp;
        cy = self.render_profile_card(&mut args, pad, iw, cy, s);
        let is_guest = args
            .snapshot
            .me
            .as_ref()
            .is_some_and(|u| u.kind == UserKind::Guest);
        if is_guest {
            cy = self.render_guest_upgrade_card(&mut args, pad, iw, cy, s);
        } else {
            self.guest_upgrade_open = false;
            self.guest_upgrade_error = None;
        }
        cy = self.render_network_section(&mut args, pad, iw, cy, s);
        cy = self.render_audio_video_section(&mut args, pad, iw, cy, s);
        cy = self.render_notifications_section(&mut args, pad, iw, cy, s);
        cy = self.render_storage_account_section(&mut args, pad, iw, cy, s);

        let version = format!("Rudis · v{}", env!("CARGO_PKG_VERSION"));
        let ver_rect = Rect::new(pad, cy + 14.0, iw, 24.0);
        draw_centered_text(
            args.list,
            args.text,
            ver_rect,
            &version,
            12.0,
            palette::TEXT_MUTED,
            s,
        );
        self.layout.version_label = version;
        cy = ver_rect.bottom() + 20.0;

        args.list.pop_clip();

        let content_h = (cy + scroll_dp - body_top).max(0.0);
        self.content_height_px = (content_h * s).round();
        let max_scroll_dp = (content_h - body_h).max(0.0);
        self.max_scroll_px = (max_scroll_dp * s).round() as i32;
        let old_scroll = self.last_render_scroll_y_px;
        self.scroll_y_px = self
            .scroll_y_px
            .clamp(0.0, self.max_scroll_px.max(0) as f32)
            .round();
        if let Some(field) = self.pending_scroll_field.take() {
            let _ = self.scroll_into_view(field, args.insets, s);
        }
        let delta_scroll_px = self.scroll_y_px - old_scroll;
        if delta_scroll_px.abs() > 0.5 {
            self.shift_body_layout_y(-delta_scroll_px / s);
            self.last_render_scroll_y_px = self.scroll_y_px.round();
            self.needs_scroll_redraw = true;
        }

        // Clip scrolled body hit-targets to the visible body viewport before adding header hits.
        self.hits.retain_mut(|(_, r, _)| {
            if let Some(clipped) = intersect_rect(*r, body_clip) {
                *r = clipped;
                true
            } else {
                false
            }
        });

        self.render_header(args.list, args.text, vw, top_dp, header_h, s);
    }

    fn shift_body_layout_y(&mut self, dy_dp: f32) {
        let shift = |r: &mut Rect| r.y += dy_dp;
        shift(&mut self.layout.avatar_rect);
        if let Some(r) = &mut self.layout.guest_upgrade_card_rect {
            shift(r);
        }
        if let Some(r) = &mut self.layout.guest_upgrade_username_rect {
            shift(r);
        }
        if let Some(r) = &mut self.layout.guest_upgrade_password_rect {
            shift(r);
        }
        if let Some(r) = &mut self.layout.guest_upgrade_submit_rect {
            shift(r);
        }
        if let Some(r) = &mut self.layout.guest_upgrade_cancel_rect {
            shift(r);
        }
        shift(&mut self.layout.network_mode_auto_rect);
        shift(&mut self.layout.network_mode_normal_rect);
        shift(&mut self.layout.network_mode_lowbw_rect);
        shift(&mut self.layout.voice_mode_row_rect);
        shift(&mut self.layout.ai_noise_row_rect);
        shift(&mut self.layout.audio_output_row_rect);
        shift(&mut self.layout.devices_row_rect);
        shift(&mut self.layout.notifications_row_rect);
        shift(&mut self.layout.sounds_row_rect);
        shift(&mut self.layout.autoscroll_row_rect);
        shift(&mut self.layout.gif_meta_row_rect);
        shift(&mut self.layout.clear_cache_button_rect);
        shift(&mut self.layout.logout_row_rect);
        for (_, r, _) in &mut self.hits {
            shift(r);
        }
    }

    fn render_header(
        &mut self,
        list: &mut DrawList,
        text: &mut TextSystem,
        vw: f32,
        top_dp: f32,
        header_h: f32,
        s: f32,
    ) {
        let hr = snap_rect(Rect::new(0.0, 0.0, vw, top_dp + header_h), s);
        list.rounded_rect(hr, [0.0; 4], palette::BG);
        list.rounded_rect(
            snap_rect(Rect::new(0.0, hr.bottom() - 1.0, vw, 1.0), s),
            [0.0; 4],
            palette::BORDER,
        );

        let back = snap_rect(Rect::new(10.0, top_dp + 6.0, 40.0, 40.0), s);
        draw_centered_text(list, text, back, "←", 20.0, palette::TEXT, s);
        self.layout.back_rect = back;
        self.hits
            .push((NODE_SETTINGS_BACK, back, SettingsHitAction::Back));

        let title = "Настройки";
        draw_left_text(
            list,
            text,
            Rect::new(
                back.right() + 6.0,
                top_dp,
                (vw - back.right() - 20.0).max(80.0),
                header_h,
            ),
            title,
            TextStyle::sans_bold(19.0, palette::TEXT),
            s,
        );
        self.layout.header_title = title.to_owned();
    }

    fn render_profile_card(
        &mut self,
        args: &mut SettingsRenderArgs<'_>,
        x: f32,
        w: f32,
        cy: f32,
        s: f32,
    ) -> f32 {
        let card = snap_rect(Rect::new(x, cy, w, 96.0), s);
        args.list.rounded_rect(card, [14.0; 4], palette::BG_PANEL);
        args.list
            .rounded_rect_border(card, [14.0; 4], 1.0, palette::BORDER);

        let av = snap_rect(Rect::new(card.x + 14.0, card.y + 18.0, 56.0, 56.0), s);
        if let Some(me) = args.snapshot.me.as_ref() {
            draw_user_avatar(
                args.list,
                args.text,
                args.avatars,
                args.snapshot,
                UserAvatarSpec {
                    rect: av,
                    user_id: me.id,
                    display_name: &me.display_name,
                    avatar_hash: me.avatar_hash.as_deref(),
                    is_group: false,
                    scale: s,
                },
            );
        } else {
            args.list.rounded_rect(av, [28.0; 4], palette::ACCENT);
        }

        let edit_badge = snap_rect(
            Rect::new(av.right() - 18.0, av.bottom() - 18.0, 20.0, 20.0),
            s,
        );
        args.list
            .rounded_rect(edit_badge, [10.0; 4], palette::ACCENT);
        draw_icon(
            args.list,
            args.text,
            args.icons,
            Icon::Edit,
            edit_badge,
            12.0,
            palette::TEXT,
        );
        self.layout.avatar_rect = av;
        self.hits
            .push((NODE_SETTINGS_AVATAR, av, SettingsHitAction::PickAvatar));

        let tx = (av.right() + 14.0).round();
        let tw = (card.right() - tx - 14.0).max(60.0);
        let name = args
            .snapshot
            .me
            .as_ref()
            .map_or("Профиль", |u| u.display_name.as_str());
        let handle = args.snapshot.me.as_ref().map_or_else(
            || "@guest".to_owned(),
            |u| match (&u.username, u.kind) {
                (Some(un), _) if !un.is_empty() => format!("@{un}"),
                (_, UserKind::Guest) => "Гость".to_owned(),
                _ => String::new(),
            },
        );
        draw_left_text(
            args.list,
            args.text,
            Rect::new(tx, card.y + 14.0, tw, 24.0),
            name,
            TextStyle::sans_bold(16.5, palette::TEXT),
            s,
        );
        draw_left_text(
            args.list,
            args.text,
            Rect::new(tx, card.y + 39.0, tw, 20.0),
            &handle,
            TextStyle::sans(13.0, palette::TEXT_SECONDARY),
            s,
        );

        let status_dot_col = match args.snapshot.ws_state {
            WsConnectionState::Connected => palette::SUCCESS,
            WsConnectionState::Connecting | WsConnectionState::Reconnecting => palette::WARNING,
            WsConnectionState::Disconnected => palette::TEXT_MUTED,
        };
        let dot = snap_rect(Rect::new(tx, card.y + 68.0, 7.0, 7.0), s);
        args.list.rounded_rect(dot, [3.5; 4], status_dot_col);
        let status_line = format_server_status_line(args.snapshot);
        draw_left_text(
            args.list,
            args.text,
            Rect::new(tx + 12.0, card.y + 61.0, (tw - 12.0).max(40.0), 20.0),
            &status_line,
            TextStyle::sans(12.0, status_dot_col),
            s,
        );

        if args
            .snapshot
            .me
            .as_ref()
            .and_then(|u| u.avatar_hash.as_deref())
            .is_some_and(|h| !h.is_empty())
        {
            let del = snap_rect(Rect::new(card.right() - 78.0, card.y + 12.0, 64.0, 24.0), s);
            args.list.rounded_rect(del, [8.0; 4], palette::BTN_NEUTRAL);
            draw_centered_text(
                args.list,
                args.text,
                del,
                "Удалить",
                11.0,
                palette::ERROR,
                s,
            );
            self.hits.push((
                NODE_SETTINGS_DELETE_AVATAR,
                del,
                SettingsHitAction::DeleteAvatar,
            ));
        }

        (card.bottom() + 18.0).round()
    }

    fn render_guest_upgrade_card(
        &mut self,
        args: &mut SettingsRenderArgs<'_>,
        x: f32,
        w: f32,
        cy: f32,
        s: f32,
    ) -> f32 {
        let title = "Перейти на постоянный аккаунт";
        self.layout.guest_upgrade_title = Some(title.to_owned());

        if !self.guest_upgrade_open {
            let card = snap_rect(Rect::new(x, cy, w, 92.0), s);
            args.list
                .rounded_rect(card, [14.0; 4], palette::ACCENT.with_alpha(0.18));
            args.list
                .rounded_rect_border(card, [14.0; 4], 1.0, palette::ACCENT);

            draw_left_text(
                args.list,
                args.text,
                Rect::new(
                    card.x + 14.0,
                    card.y + 12.0,
                    (card.w - 28.0).max(60.0),
                    22.0,
                ),
                title,
                TextStyle::sans_bold(14.5, palette::TEXT),
                s,
            );
            draw_left_text(
                args.list,
                args.text,
                Rect::new(
                    card.x + 14.0,
                    card.y + 36.0,
                    (card.w - 28.0).max(60.0),
                    42.0,
                ),
                "Задайте логин и пароль, чтобы сохранить чаты и входить с других устройств.",
                TextStyle::sans(12.0, palette::TEXT_SECONDARY),
                s,
            );
            self.layout.guest_upgrade_card_rect = Some(card);
            self.hits.push((
                NODE_SETTINGS_GUEST_UPGRADE_CARD,
                card,
                SettingsHitAction::OpenGuestUpgrade,
            ));
            return (card.bottom() + 18.0).round();
        }

        let has_err = self.guest_upgrade_error.is_some();
        let card_h = if has_err { 236.0 } else { 210.0 };
        let card = snap_rect(Rect::new(x, cy, w, card_h), s);
        args.list
            .rounded_rect(card, [14.0; 4], palette::ACCENT.with_alpha(0.14));
        args.list
            .rounded_rect_border(card, [14.0; 4], 1.0, palette::ACCENT);

        let inner_x = (card.x + 14.0).round();
        let inner_w = (card.w - 28.0).max(80.0);
        let mut y = (card.y + 12.0).round();

        draw_left_text(
            args.list,
            args.text,
            Rect::new(inner_x, y, inner_w, 22.0),
            title,
            TextStyle::sans_bold(14.5, palette::TEXT),
            s,
        );
        y = (y + 30.0).round();

        let user_r = snap_rect(Rect::new(inner_x, y, inner_w, COMPOSER_MIN_HEIGHT_DP), s);
        let user_val = args
            .ime_texts
            .get(&ImeFieldId::SettingsUpgradeUsername)
            .map(String::as_str)
            .unwrap_or("");
        let user_focused = args.focused_field == Some(ImeFieldId::SettingsUpgradeUsername);
        let user_in_clip = self.is_rect_in_ime_clip(user_r, s);
        draw_upgrade_input(
            args.list,
            args.text,
            UpgradeInputArgs {
                rect: user_r,
                value: user_val,
                placeholder: "Логин",
                focused: user_focused,
                native_ime_overlay: args.native_ime_overlay && user_in_clip,
                scale: s,
            },
        );
        self.layout.guest_upgrade_username_rect = Some(user_r);
        self.hits.push((
            NODE_SETTINGS_UPGRADE_USERNAME,
            user_r,
            SettingsHitAction::FocusUpgradeUsername,
        ));
        y = (user_r.bottom() + 10.0).round();

        let pass_r = snap_rect(Rect::new(inner_x, y, inner_w, COMPOSER_MIN_HEIGHT_DP), s);
        let pass_raw = args
            .ime_texts
            .get(&ImeFieldId::SettingsUpgradePassword)
            .map(String::as_str)
            .unwrap_or("");
        let pass_masked = if pass_raw.is_empty() {
            String::new()
        } else {
            "•".repeat(pass_raw.chars().count())
        };
        let pass_focused = args.focused_field == Some(ImeFieldId::SettingsUpgradePassword);
        let pass_in_clip = self.is_rect_in_ime_clip(pass_r, s);
        draw_upgrade_input(
            args.list,
            args.text,
            UpgradeInputArgs {
                rect: pass_r,
                value: &pass_masked,
                placeholder: "Пароль (от 8 символов)",
                focused: pass_focused,
                native_ime_overlay: args.native_ime_overlay && pass_in_clip,
                scale: s,
            },
        );
        self.layout.guest_upgrade_password_rect = Some(pass_r);
        self.hits.push((
            NODE_SETTINGS_UPGRADE_PASSWORD,
            pass_r,
            SettingsHitAction::FocusUpgradePassword,
        ));
        y = (pass_r.bottom() + 10.0).round();

        if let Some(err) = self.guest_upgrade_error.as_deref() {
            draw_left_text(
                args.list,
                args.text,
                Rect::new(inner_x, y, inner_w, 20.0),
                err,
                TextStyle::sans(11.5, palette::ERROR),
                s,
            );
            self.layout.guest_upgrade_error = Some(err.to_owned());
            y = (y + 24.0).round();
        }

        let gap = 10.0;
        let btn_w = ((inner_w - gap) * 0.5).max(40.0).round();
        let cancel_r = snap_rect(Rect::new(inner_x, y, btn_w, 40.0), s);
        let submit_r = snap_rect(Rect::new(cancel_r.right() + gap, y, btn_w, 40.0), s);

        args.list
            .rounded_rect(cancel_r, [10.0; 4], palette::BTN_NEUTRAL);
        draw_centered_text(
            args.list,
            args.text,
            cancel_r,
            "Отмена",
            13.5,
            palette::TEXT,
            s,
        );
        args.list.rounded_rect(submit_r, [10.0; 4], palette::ACCENT);
        draw_centered_text(
            args.list,
            args.text,
            submit_r,
            "Сохранить",
            13.5,
            palette::TEXT,
            s,
        );

        self.layout.guest_upgrade_card_rect = Some(card);
        self.layout.guest_upgrade_form_open = true;
        self.layout.guest_upgrade_cancel_rect = Some(cancel_r);
        self.layout.guest_upgrade_submit_rect = Some(submit_r);
        self.hits.push((
            NODE_SETTINGS_UPGRADE_CANCEL,
            cancel_r,
            SettingsHitAction::CancelGuestUpgrade,
        ));
        self.hits.push((
            NODE_SETTINGS_UPGRADE_SUBMIT,
            submit_r,
            SettingsHitAction::SubmitGuestUpgrade,
        ));

        (card.bottom() + 18.0).round()
    }

    fn render_network_section(
        &mut self,
        args: &mut SettingsRenderArgs<'_>,
        x: f32,
        w: f32,
        cy: f32,
        s: f32,
    ) -> f32 {
        draw_section_header(args.list, args.text, x, cy, w, "СЕТЬ И ТРАФИК", s);
        if args.snapshot.effective_network_mode == EffectiveNetworkMode::Survival {
            let status = "Активен: 12–15 КБ/с";
            self.layout.network_mode_status = status.to_owned();
            let mut p = Paragraph::new(Wrap::Words);
            p.push(status, TextStyle::sans_bold(11.0, palette::WARNING));
            p.layout(args.text, (w * 0.5).max(80.0), s);
            let tw = p.max_line_width_px() / s;
            let sx = round_px(x + w - tw - 4.0, s) / s;
            let sy = round_px(cy + 2.0, s) / s;
            args.text.draw_paragraph(args.list, &p, sx, sy);
        }

        let card_y = (cy + 22.0).round();
        let card_h = 48.0;
        let card = snap_rect(Rect::new(x, card_y, w, card_h), s);
        args.list.rounded_rect(card, [14.0; 4], palette::BG_PANEL);
        args.list
            .rounded_rect_border(card, [14.0; 4], 1.0, palette::BORDER);

        let inner_pad = 6.0;
        let gap = 4.0;
        let seg_w = ((w - inner_pad * 2.0 - gap * 2.0) / 3.0).max(40.0).floor();
        let seg_h = (card_h - inner_pad * 2.0).round();
        let seg_y = (card_y + inner_pad).round();
        let active = args.snapshot.network_mode_pref;

        let items = [
            (NODE_SETTINGS_NET_AUTO, NetworkModePreference::Auto, "Авто"),
            (
                NODE_SETTINGS_NET_NORMAL,
                NetworkModePreference::Normal,
                "Обычный",
            ),
            (
                NODE_SETTINGS_NET_LOWBW,
                NetworkModePreference::LowBandwidth,
                "12–15 КБ/с",
            ),
        ];

        for (idx, (node, pref, label)) in items.into_iter().enumerate() {
            let sx = (x + inner_pad + (seg_w + gap) * idx as f32).round();
            let sw = if idx == 2 {
                (x + w - inner_pad - sx).max(seg_w).round()
            } else {
                seg_w
            };
            let rect = snap_rect(Rect::new(sx, seg_y, sw, seg_h), s);
            let is_selected = active == pref;
            let bg = if is_selected {
                palette::ACCENT
            } else {
                palette::BG
            };
            let fg = if is_selected {
                palette::TEXT
            } else {
                palette::TEXT_SECONDARY
            };
            args.list.rounded_rect(rect, [10.0; 4], bg);
            draw_centered_text(args.list, args.text, rect, label, 12.5, fg, s);
            match pref {
                NetworkModePreference::Auto => self.layout.network_mode_auto_rect = rect,
                NetworkModePreference::Normal => self.layout.network_mode_normal_rect = rect,
                NetworkModePreference::LowBandwidth => self.layout.network_mode_lowbw_rect = rect,
            }
            self.hits
                .push((node, rect, SettingsHitAction::SetNetworkMode(pref)));
        }

        (card.bottom() + 14.0).round()
    }

    fn render_audio_video_section(
        &mut self,
        args: &mut SettingsRenderArgs<'_>,
        x: f32,
        w: f32,
        cy: f32,
        s: f32,
    ) -> f32 {
        draw_section_header(args.list, args.text, x, cy, w, "АУДИО И ВИДЕО", s);
        let card_y = (cy + 24.0).round();
        let row_h = 54.0;
        let card = snap_rect(Rect::new(x, card_y, w, row_h * 4.0), s);
        args.list.rounded_rect(card, [14.0; 4], palette::BG_PANEL);
        args.list
            .rounded_rect_border(card, [14.0; 4], 1.0, palette::BORDER);

        let voice_val = "Активация голосом";
        let r0 = snap_rect(Rect::new(x, card_y, w, row_h), s);
        draw_value_row(
            args.list,
            args.text,
            r0,
            "Режим микрофона",
            None,
            voice_val,
            s,
        );
        self.layout.voice_mode_row_rect = r0;
        self.hits.push((
            NODE_SETTINGS_VOICE_MODE,
            r0,
            SettingsHitAction::ToggleVoiceMode,
        ));
        draw_divider(args.list, x, r0.bottom(), w, s);

        let r1 = snap_rect(Rect::new(x, r0.bottom(), w, row_h), s);
        draw_toggle_row(
            args.list,
            args.text,
            r1,
            "ИИ-шумоподавление",
            Some("FastEnhancer"),
            args.snapshot.settings.ai_noise_suppression,
            s,
        );
        self.layout.ai_noise_row_rect = r1;
        self.hits
            .push((NODE_SETTINGS_AI_NOISE, r1, SettingsHitAction::ToggleAiNoise));
        draw_divider(args.list, x, r1.bottom(), w, s);

        let out_name = active_audio_output_label(args.snapshot);
        let r2 = snap_rect(Rect::new(x, r1.bottom(), w, row_h), s);
        draw_value_row(args.list, args.text, r2, "Вывод звука", None, &out_name, s);
        self.layout.audio_output_row_rect = r2;
        self.hits.push((
            NODE_SETTINGS_AUDIO_OUTPUT,
            r2,
            SettingsHitAction::CycleAudioOutput,
        ));
        draw_divider(args.list, x, r2.bottom(), w, s);

        let r3 = snap_rect(Rect::new(x, r2.bottom(), w, row_h), s);
        draw_value_row(
            args.list,
            args.text,
            r3,
            "Громкость и устройства",
            None,
            "Микрофон, камера ›",
            s,
        );
        self.layout.devices_row_rect = r3;
        self.hits
            .push((NODE_SETTINGS_DEVICES, r3, SettingsHitAction::RefreshDevices));

        (card.bottom() + 20.0).round()
    }

    fn render_notifications_section(
        &mut self,
        args: &mut SettingsRenderArgs<'_>,
        x: f32,
        w: f32,
        cy: f32,
        s: f32,
    ) -> f32 {
        draw_section_header(args.list, args.text, x, cy, w, "УВЕДОМЛЕНИЯ И ЧАТ", s);
        let card_y = (cy + 24.0).round();
        let row_h = 52.0;
        let card = snap_rect(Rect::new(x, card_y, w, row_h * 4.0), s);
        args.list.rounded_rect(card, [14.0; 4], palette::BG_PANEL);
        args.list
            .rounded_rect_border(card, [14.0; 4], 1.0, palette::BORDER);

        let st = &args.snapshot.settings;
        let r0 = snap_rect(Rect::new(x, card_y, w, row_h), s);
        draw_toggle_row(
            args.list,
            args.text,
            r0,
            "Уведомления",
            None,
            st.notifications_enabled,
            s,
        );
        self.layout.notifications_row_rect = r0;
        self.hits.push((
            NODE_SETTINGS_NOTIFICATIONS,
            r0,
            SettingsHitAction::ToggleNotifications,
        ));
        draw_divider(args.list, x, r0.bottom(), w, s);

        let r1 = snap_rect(Rect::new(x, r0.bottom(), w, row_h), s);
        draw_toggle_row(
            args.list,
            args.text,
            r1,
            "Звуки",
            None,
            st.sounds_enabled,
            s,
        );
        self.layout.sounds_row_rect = r1;
        self.hits
            .push((NODE_SETTINGS_SOUNDS, r1, SettingsHitAction::ToggleSounds));
        draw_divider(args.list, x, r1.bottom(), w, s);

        let r2 = snap_rect(Rect::new(x, r1.bottom(), w, row_h), s);
        draw_toggle_row(
            args.list,
            args.text,
            r2,
            "Автопрокрутка при наборе",
            None,
            st.autoscroll_on_typing,
            s,
        );
        self.layout.autoscroll_row_rect = r2;
        self.hits.push((
            NODE_SETTINGS_AUTOSCROLL,
            r2,
            SettingsHitAction::ToggleAutoscroll,
        ));
        draw_divider(args.list, x, r2.bottom(), w, s);

        let r3 = snap_rect(Rect::new(x, r2.bottom(), w, row_h), s);
        draw_toggle_row(
            args.list,
            args.text,
            r3,
            "Подписи под GIF",
            None,
            st.show_gif_metadata,
            s,
        );
        self.layout.gif_meta_row_rect = r3;
        self.hits
            .push((NODE_SETTINGS_GIF_META, r3, SettingsHitAction::ToggleGifMeta));

        (card.bottom() + 20.0).round()
    }

    fn render_storage_account_section(
        &mut self,
        args: &mut SettingsRenderArgs<'_>,
        x: f32,
        w: f32,
        cy: f32,
        s: f32,
    ) -> f32 {
        draw_section_header(args.list, args.text, x, cy, w, "ПАМЯТЬ И АККАУНТ", s);
        let card_y = (cy + 24.0).round();
        let row0_h = 62.0;
        let row1_h = 52.0;
        let card = snap_rect(Rect::new(x, card_y, w, row0_h + row1_h), s);
        args.list.rounded_rect(card, [14.0; 4], palette::BG_PANEL);
        args.list
            .rounded_rect_border(card, [14.0; 4], 1.0, palette::BORDER);

        let cache_sub = format!(
            "{} / 256 МБ",
            format_cache_bytes(args.snapshot.media_cache_bytes)
        );
        let r0 = snap_rect(Rect::new(x, card_y, w, row0_h), s);
        draw_left_text(
            args.list,
            args.text,
            Rect::new(r0.x + 14.0, r0.y + 10.0, (r0.w - 118.0).max(60.0), 22.0),
            "Кэш медиа",
            TextStyle::sans(14.5, palette::TEXT),
            s,
        );
        draw_left_text(
            args.list,
            args.text,
            Rect::new(r0.x + 14.0, r0.y + 32.0, (r0.w - 118.0).max(60.0), 18.0),
            &cache_sub,
            TextStyle::sans(12.0, palette::TEXT_MUTED),
            s,
        );
        let clear_btn = snap_rect(Rect::new(r0.right() - 96.0, r0.y + 14.0, 82.0, 34.0), s);
        args.list
            .rounded_rect(clear_btn, [10.0; 4], palette::BTN_NEUTRAL);
        args.list
            .rounded_rect_border(clear_btn, [10.0; 4], 1.0, palette::BORDER);
        draw_centered_text(
            args.list,
            args.text,
            clear_btn,
            "Очистить",
            12.5,
            palette::TEXT,
            s,
        );

        self.layout.cache_subtitle = cache_sub;
        self.layout.clear_cache_button_rect = clear_btn;
        self.hits.push((
            NODE_SETTINGS_CLEAR_CACHE,
            clear_btn,
            SettingsHitAction::ClearMediaCache,
        ));
        draw_divider(args.list, x, r0.bottom(), w, s);

        let r1 = snap_rect(Rect::new(x, r0.bottom(), w, row1_h), s);
        draw_left_text(
            args.list,
            args.text,
            Rect::new(r1.x + 14.0, r1.y, (r1.w - 56.0).max(60.0), r1.h),
            "Выйти из аккаунта",
            TextStyle::sans_bold(14.5, palette::ERROR),
            s,
        );
        draw_logout_icon(
            args.list,
            Rect::new(r1.right() - 40.0, r1.y, 28.0, r1.h),
            16.0,
            palette::ERROR,
            s,
        );
        self.layout.logout_row_rect = r1;
        self.hits
            .push((NODE_SETTINGS_LOGOUT, r1, SettingsHitAction::Logout));

        (card.bottom() + 14.0).round()
    }

    fn is_rect_in_ime_clip(&self, r_dp: Rect, s: f32) -> bool {
        if self.viewport_height_px <= 0.0 {
            return true;
        }
        let y_px = (r_dp.y * s).round();
        let h_px = (r_dp.h * s).round();
        y_px >= self.last_clip_top_px - 0.5 && y_px + h_px <= self.last_clip_bottom_px + 0.5
    }
}

fn format_cache_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{} МБ", bytes / MIB)
    } else if bytes >= KIB {
        format!("{} КБ", bytes / KIB)
    } else {
        format!("{bytes} Б")
    }
}

fn format_server_status_line(snapshot: &AppStateSnapshot) -> String {
    let host = snapshot
        .server_url
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let host = if host.is_empty() {
        "сервер"
    } else {
        host
    };
    let status = match snapshot.ws_state {
        WsConnectionState::Connected => "Доступен",
        WsConnectionState::Connecting | WsConnectionState::Reconnecting => "Подключение",
        WsConnectionState::Disconnected => "Нет связи",
    };
    match local_rtt_ms(snapshot) {
        Some(ms) => format!("{host} · {status} · {ms} мс"),
        None => format!("{host} · {status}"),
    }
}

fn active_audio_output_label(snapshot: &AppStateSnapshot) -> String {
    let active_id = snapshot
        .active_audio_output
        .as_deref()
        .or(snapshot.settings.selected_audio_output.as_deref());
    if let Some(id) = active_id
        && let Some(dev) = snapshot.audio_outputs.iter().find(|d| d.id == id)
    {
        return format!("{} ›", dev.name);
    }
    "Bluetooth / Авто ›".to_owned()
}

fn draw_section_header(
    list: &mut DrawList,
    text: &mut TextSystem,
    x: f32,
    y: f32,
    w: f32,
    title: &str,
    s: f32,
) {
    draw_left_text(
        list,
        text,
        Rect::new(x + 4.0, y, (w - 8.0).max(40.0), 18.0),
        title,
        TextStyle::sans_bold(11.5, palette::TEXT_MUTED),
        s,
    );
}

fn draw_divider(list: &mut DrawList, x: f32, y: f32, w: f32, s: f32) {
    list.rounded_rect(
        snap_rect(Rect::new(x + 14.0, y, (w - 28.0).max(20.0), 1.0), s),
        [0.0; 4],
        palette::BORDER,
    );
}

fn draw_value_row(
    list: &mut DrawList,
    text: &mut TextSystem,
    row: Rect,
    title: &str,
    subtitle: Option<&str>,
    value: &str,
    s: f32,
) {
    let left_w = (row.w * 0.52).max(80.0);
    if let Some(sub) = subtitle {
        draw_left_text(
            list,
            text,
            Rect::new(row.x + 14.0, row.y + 8.0, left_w, 20.0),
            title,
            TextStyle::sans(14.5, palette::TEXT),
            s,
        );
        draw_left_text(
            list,
            text,
            Rect::new(row.x + 14.0, row.y + 29.0, left_w, 16.0),
            sub,
            TextStyle::sans(11.5, palette::TEXT_MUTED),
            s,
        );
    } else {
        draw_left_text(
            list,
            text,
            Rect::new(row.x + 14.0, row.y, left_w, row.h),
            title,
            TextStyle::sans(14.5, palette::TEXT),
            s,
        );
    }
    let val_w = (row.w - left_w - 28.0).max(40.0);
    let mut para = Paragraph::new(Wrap::Words);
    para.push(value, TextStyle::sans(13.0, palette::TEXT_SECONDARY));
    para.layout(text, val_w, s);
    let tw = para.max_line_width_px() / s;
    let th = para.height_px() as f32 / s;
    let vx = round_px((row.right() - 14.0 - tw).max(row.x + 14.0 + left_w), s) / s;
    let vy = round_px(row.y + (row.h - th) * 0.5, s) / s;
    text.draw_paragraph(list, &para, vx, vy);
}

fn draw_toggle_row(
    list: &mut DrawList,
    text: &mut TextSystem,
    row: Rect,
    title: &str,
    subtitle: Option<&str>,
    enabled: bool,
    s: f32,
) {
    let left_w = (row.w - 80.0).max(80.0);
    if let Some(sub) = subtitle {
        draw_left_text(
            list,
            text,
            Rect::new(row.x + 14.0, row.y + 8.0, left_w, 20.0),
            title,
            TextStyle::sans(14.5, palette::TEXT),
            s,
        );
        draw_left_text(
            list,
            text,
            Rect::new(row.x + 14.0, row.y + 29.0, left_w, 16.0),
            sub,
            TextStyle::sans(11.5, palette::TEXT_MUTED),
            s,
        );
    } else {
        draw_left_text(
            list,
            text,
            Rect::new(row.x + 14.0, row.y, left_w, row.h),
            title,
            TextStyle::sans(14.5, palette::TEXT),
            s,
        );
    }

    let track = snap_rect(
        Rect::new(row.right() - 58.0, row.y + (row.h - 26.0) * 0.5, 44.0, 26.0),
        s,
    );
    let track_col = if enabled {
        palette::ACCENT
    } else {
        palette::BTN_NEUTRAL
    };
    list.rounded_rect(track, [13.0; 4], track_col);
    let knob_x = if enabled {
        track.right() - 23.0
    } else {
        track.x + 3.0
    };
    let knob = snap_rect(Rect::new(knob_x, track.y + 3.0, 20.0, 20.0), s);
    list.rounded_rect(knob, [10.0; 4], palette::TEXT);
}

fn intersect_rect(a: Rect, b: Rect) -> Option<Rect> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = a.right().min(b.right());
    let y1 = a.bottom().min(b.bottom());
    (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1 - x0, y1 - y0))
}

struct UpgradeInputArgs<'a> {
    rect: Rect,
    value: &'a str,
    placeholder: &'a str,
    focused: bool,
    native_ime_overlay: bool,
    scale: f32,
}

fn draw_upgrade_input(list: &mut DrawList, text: &mut TextSystem, args: UpgradeInputArgs<'_>) {
    let rect = args.rect;
    list.rounded_rect(rect, [10.0; 4], palette::BG);
    let border = if args.focused {
        palette::ACCENT
    } else {
        palette::BORDER
    };
    list.rounded_rect_border(rect, [10.0; 4], 1.0, border);
    if args.native_ime_overlay {
        return;
    }
    let (display, color) = if args.value.is_empty() {
        (args.placeholder, palette::TEXT_MUTED)
    } else {
        (args.value, palette::TEXT)
    };
    draw_left_text(
        list,
        text,
        Rect::new(rect.x + 12.0, rect.y, (rect.w - 24.0).max(40.0), rect.h),
        display,
        TextStyle::sans(14.0, color),
        args.scale,
    );
}

fn draw_centered_text(
    list: &mut DrawList,
    text: &mut TextSystem,
    rect: Rect,
    content: &str,
    size: f32,
    color: Color,
    s: f32,
) {
    let mut para = Paragraph::new(Wrap::Words);
    para.push(content, TextStyle::sans_bold(size, color));
    para.layout(text, rect.w.max(16.0), s);
    let tw = para.max_line_width_px() / s;
    let th = para.height_px() as f32 / s;
    let x = round_px(rect.x + (rect.w - tw) * 0.5, s) / s;
    let y = round_px(rect.y + (rect.h - th) * 0.5, s) / s;
    text.draw_paragraph(list, &para, x, y);
}

fn draw_left_text(
    list: &mut DrawList,
    text: &mut TextSystem,
    rect: Rect,
    content: &str,
    style: TextStyle,
    s: f32,
) {
    let mut para = Paragraph::new(Wrap::Words);
    para.push(content, style);
    para.layout(text, rect.w.max(16.0), s);
    let th = para.height_px() as f32 / s;
    let x = round_px(rect.x, s) / s;
    let y = round_px(rect.y + (rect.h - th) * 0.5, s) / s;
    text.draw_paragraph(list, &para, x, y);
}

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;

#[cfg(test)]
mod wave7_tests {
    use super::*;

    #[test]
    fn test_voice_mode_tap_does_not_switch_vad_to_ptt() {
        let mut screen = MobileSettingsScreen::new();
        screen.cached_settings.voice_mode = VoiceMode::Vad {
            threshold_db: -42.0,
        };
        screen.hits.push((
            NODE_SETTINGS_VOICE_MODE,
            Rect::new(0.0, 0.0, 200.0, 54.0),
            SettingsHitAction::ToggleVoiceMode,
        ));

        let out = screen.handle_tap(NODE_SETTINGS_VOICE_MODE, &HashMap::new());
        assert!(out.commands.is_empty());
    }

    #[test]
    fn test_voice_mode_tap_resets_ptt_back_to_vad_via_update_client_settings() {
        let mut screen = MobileSettingsScreen::new();
        screen.cached_settings.vad_threshold = -38.0;
        screen.cached_settings.voice_mode = VoiceMode::PushToTalk { active: false };
        screen.hits.push((
            NODE_SETTINGS_VOICE_MODE,
            Rect::new(0.0, 0.0, 200.0, 54.0),
            SettingsHitAction::ToggleVoiceMode,
        ));

        let out = screen.handle_tap(NODE_SETTINGS_VOICE_MODE, &HashMap::new());
        assert_eq!(out.commands.len(), 1);
        match &out.commands[0] {
            CoreCommand::UpdateClientSettings(settings) => {
                assert_eq!(
                    settings.voice_mode,
                    VoiceMode::Vad {
                        threshold_db: -38.0,
                    }
                );
            }
            other => panic!("expected UpdateClientSettings, got {other:?}"),
        }
    }

    #[test]
    fn test_rapid_two_toggles_without_render_preserve_both_changes() {
        let mut screen = MobileSettingsScreen::new();
        screen.cached_settings.notifications_enabled = true;
        screen.cached_settings.sounds_enabled = true;
        screen.hits.push((
            NODE_SETTINGS_NOTIFICATIONS,
            Rect::new(0.0, 0.0, 200.0, 54.0),
            SettingsHitAction::ToggleNotifications,
        ));
        screen.hits.push((
            NODE_SETTINGS_SOUNDS,
            Rect::new(0.0, 60.0, 200.0, 54.0),
            SettingsHitAction::ToggleSounds,
        ));

        let out1 = screen.handle_tap(NODE_SETTINGS_NOTIFICATIONS, &HashMap::new());
        let out2 = screen.handle_tap(NODE_SETTINGS_SOUNDS, &HashMap::new());

        assert_eq!(out1.commands.len(), 1);
        match &out1.commands[0] {
            CoreCommand::UpdateClientSettings(settings) => {
                assert!(!settings.notifications_enabled);
                assert!(settings.sounds_enabled);
            }
            other => panic!("expected UpdateClientSettings, got {other:?}"),
        }

        assert_eq!(out2.commands.len(), 1);
        match &out2.commands[0] {
            CoreCommand::UpdateClientSettings(settings) => {
                assert!(!settings.notifications_enabled);
                assert!(!settings.sounds_enabled);
            }
            other => panic!("expected UpdateClientSettings, got {other:?}"),
        }
    }

    #[test]
    fn test_rapid_network_mode_then_toggle_preserves_network_mode_pref() {
        let mut screen = MobileSettingsScreen::new();
        screen.cached_settings.network_mode_pref = NetworkModePreference::Auto;
        screen.cached_settings.notifications_enabled = true;
        screen.hits.push((
            NODE_SETTINGS_NET_LOWBW,
            Rect::new(0.0, 0.0, 200.0, 54.0),
            SettingsHitAction::SetNetworkMode(NetworkModePreference::LowBandwidth),
        ));
        screen.hits.push((
            NODE_SETTINGS_NOTIFICATIONS,
            Rect::new(0.0, 60.0, 200.0, 54.0),
            SettingsHitAction::ToggleNotifications,
        ));

        let out1 = screen.handle_tap(NODE_SETTINGS_NET_LOWBW, &HashMap::new());
        let out2 = screen.handle_tap(NODE_SETTINGS_NOTIFICATIONS, &HashMap::new());

        assert!(matches!(
            out1.commands.as_slice(),
            [CoreCommand::SetNetworkModePreference(
                NetworkModePreference::LowBandwidth
            )]
        ));
        match out2.commands.as_slice() {
            [CoreCommand::UpdateClientSettings(settings)] => {
                assert_eq!(
                    settings.network_mode_pref,
                    NetworkModePreference::LowBandwidth
                );
                assert!(!settings.notifications_enabled);
            }
            other => panic!("expected UpdateClientSettings, got {other:?}"),
        }
    }

    #[test]
    fn test_rapid_cycle_audio_output_without_render_advances_selection() {
        let mut screen = MobileSettingsScreen::new();
        screen.cached_audio_outputs =
            vec!["out-1".to_owned(), "out-2".to_owned(), "out-3".to_owned()];
        screen.cached_settings.selected_audio_output = Some("out-1".to_owned());
        screen.hits.push((
            NODE_SETTINGS_AUDIO_OUTPUT,
            Rect::new(0.0, 0.0, 200.0, 54.0),
            SettingsHitAction::CycleAudioOutput,
        ));

        let out1 = screen.handle_tap(NODE_SETTINGS_AUDIO_OUTPUT, &HashMap::new());
        let out2 = screen.handle_tap(NODE_SETTINGS_AUDIO_OUTPUT, &HashMap::new());

        assert_eq!(out1.commands.len(), 1);
        match &out1.commands[0] {
            CoreCommand::SelectDevices { audio_out, .. } => {
                assert_eq!(audio_out.as_deref(), Some("out-2"));
            }
            other => panic!("expected SelectDevices, got {other:?}"),
        }

        assert_eq!(out2.commands.len(), 1);
        match &out2.commands[0] {
            CoreCommand::SelectDevices { audio_out, .. } => {
                assert_eq!(audio_out.as_deref(), Some("out-3"));
            }
            other => panic!("expected SelectDevices, got {other:?}"),
        }
    }
}
