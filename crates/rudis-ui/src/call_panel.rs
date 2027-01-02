//! Collapsible active call zone (adaptive webcam/avatar grid, speaking border,
//! 0–200% per-peer local volume popover, call controls), group call join banner,
//! and floating incoming DM call overlay (`01-main-chat-call.png`).

use std::collections::HashMap;
use std::time::Duration;

use rudis_core::traits::{ScreenAudioMode, UiVideoFrame, VideoSlot};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, CallParticipantView, CoreCommand, SurvivalVideoStatus,
};
use rudis_draw::{DrawList, Rect, palette};
use rudis_proto::{
    CallKind, CallParticipantState, CallStatus, CallSummaryDto, EffectiveNetworkMode,
    NetworkModePreference,
};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::avatar_cache::{AvatarTextureCache, RenderCtx};
use crate::call_context_menu::{
    CallContextMenuLayout, CallContextMenuState, compute_context_menu_layout,
    handle_context_menu_event, render_call_context_menu,
};
use crate::call_panel_screen::{
    AUDIO_WARNING_BANNER_H, ActiveScreenMenuInfo, CallSplitterState, NetworkModeMenuInfo,
    build_call_tiles, clamp_call_panel_height_dp, compute_audio_warning_layout,
    compute_control_bar_layout, compute_focus_layout, compute_network_mode_menu_layout,
    compute_screen_menu_layout, format_screen_hud_stats, render_active_screen_menu,
    render_network_mode_menu, render_survival_header_badge, survival_header_badge_width,
};
pub use crate::call_panel_screen::{
    CallTile, CallViewMode, ControlBarDensity, FOCUS_LOST_DEBOUNCE, VolumeTarget,
};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, draw_button, rect_contains, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiInputEvent, Viewport};

#[path = "call_panel_overlay.rs"]
mod overlay;

pub use overlay::VideoTexturePool;
use overlay::{
    ActiveCallBodyInfo, GroupBannerRenderInfo, IncomingOverlayRenderInfo, ScreenMenuUiState,
    VolumePopoverView, handle_screen_menu_event, handle_volume_popover_event,
    render_active_call_body, render_group_banner, render_incoming_overlay, render_volume_popover,
};
pub(crate) use overlay::{
    call_panel_incoming_cursor, call_panel_overlay_cursor, call_panel_top_cursor,
};

const CALL_HEADER_H: f32 = 41.0;
const CALL_CONTROLS_H: f32 = 53.0;
const GROUP_BANNER_H: f32 = 48.0;
const INCOMING_CARD_W: f32 = 348.0;
const INCOMING_CARD_H: f32 = 114.0;
const POPOVER_W: f32 = 248.0;
const POPOVER_H: f32 = 88.0;

/// Side-effect outcome emitted by [`CallPanelState`] for [`crate::UiApp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallPanelOutcome {
    None,
    OpenAudioSettings,
    OpenScreenSharePickerStart,
    OpenScreenSharePickerUpdate,
}

/// Shared rendering handles passed to call panel and settings video helpers.
pub struct CallRenderCtx<'a> {
    pub list: &'a mut DrawList,
    pub ts: &'a mut TextSystem,
    pub icons: &'a mut IconRasterizer,
    pub video_frames: &'a HashMap<VideoSlot, UiVideoFrame>,
    pub video_textures: &'a mut VideoTexturePool,
    pub avatars: &'a mut AvatarTextureCache,
}

/// Active local volume popover state for a remote participant or screen share.
#[derive(Clone, Debug, PartialEq)]
pub struct VolumePopoverState {
    pub call_id: Uuid,
    pub target: VolumeTarget,
    pub user_id: Uuid,
    pub display_name: String,
    pub anchor_rect: Rect,
    pub dragging: bool,
}

/// Recorded hit-boxes for the collapsible active call panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CallPanelLayout {
    pub panel_rect: Rect,
    pub collapse_btn_rect: Rect,
    pub network_mode_btn_rect: Option<Rect>,
    pub screen_audio_override_btn_rect: Option<Rect>,
    pub survival_badge_rect: Option<Rect>,
    pub network_menu_rect: Option<Rect>,
    pub network_menu_auto_rect: Option<Rect>,
    pub network_menu_normal_rect: Option<Rect>,
    pub network_menu_lowbw_rect: Option<Rect>,
    pub grid_rect: Rect,
    pub focus_bar_rect: Option<Rect>,
    pub focus_grid_btn_rect: Option<Rect>,
    pub focus_fullscreen_btn_rect: Option<Rect>,
    pub focus_strip_toggle_btn_rect: Option<Rect>,
    pub focus_strip_rect: Option<Rect>,
    pub tile_rects: Vec<(Uuid, Rect)>,
    pub call_tile_rects: Vec<(CallTile, Rect)>,
    pub volume_btn_rects: Vec<(Uuid, Rect)>,
    pub target_volume_btn_rects: Vec<(VolumeTarget, Rect)>,
    pub audio_warning_rect: Option<Rect>,
    pub audio_warning_enable_btn_rect: Option<Rect>,
    pub audio_warning_dismiss_btn_rect: Option<Rect>,
    pub mute_btn_rect: Option<Rect>,
    pub deafen_btn_rect: Option<Rect>,
    pub camera_btn_rect: Option<Rect>,
    pub screen_share_btn_rect: Option<Rect>,
    pub settings_btn_rect: Option<Rect>,
    pub leave_btn_rect: Option<Rect>,
    pub control_bar_compact: bool,
    pub popover_rect: Option<Rect>,
    pub popover_slider_rect: Option<Rect>,
    pub screen_menu_rect: Option<Rect>,
    pub screen_menu_update_rect: Option<Rect>,
    pub screen_menu_stop_rect: Option<Rect>,
    pub context_menu_layout: Option<CallContextMenuLayout>,
}

/// Recorded hit-boxes for the group call banner.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GroupCallBannerLayout {
    pub banner_rect: Rect,
    pub join_audio_rect: Rect,
    pub join_video_rect: Rect,
}

/// Recorded hit-boxes for the floating incoming DM call card.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct IncomingCallLayout {
    pub card_rect: Rect,
    pub accept_audio_rect: Rect,
    pub accept_video_rect: Rect,
    pub decline_rect: Rect,
}

type CallBtnSpec<'a> = (Rect, CallButton, &'a str, Option<Icon>, ButtonStyle, bool);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallButton {
    Collapse,
    NetworkMode,
    ScreenAudioOverride,
    NetworkMenuAuto,
    NetworkMenuNormal,
    NetworkMenuLowBw,
    FocusGrid,
    FocusFullscreen,
    FocusStripToggle,
    AudioWarningEnable,
    AudioWarningDismiss,
    Mute,
    Deafen,
    Camera,
    ScreenShare,
    Settings,
    Leave,
    ScreenMenuUpdate,
    ScreenMenuStop,
    BannerJoinAudio,
    BannerJoinVideo,
    IncomingAcceptAudio,
    IncomingAcceptVideo,
    IncomingDecline,
}

impl CallButton {
    fn is_incoming(self) -> bool {
        matches!(
            self,
            Self::IncomingAcceptAudio | Self::IncomingAcceptVideo | Self::IncomingDecline
        )
    }
}

/// Local UI state for the call panel, group call banner, and incoming DM overlay.
#[derive(Clone, Debug, Default)]
pub struct CallPanelState {
    pub collapsed: bool,
    pub volume_popover: Option<VolumePopoverState>,
    pub context_menu: Option<CallContextMenuState>,
    active_call_id: Option<Uuid>,
    view_mode: CallViewMode,
    fullscreen: bool,
    strip_collapsed: bool,
    focus_lost_remaining: Option<Duration>,
    screen_menu_open: bool,
    network_menu_open: bool,
    control_bar_density: ControlBarDensity,
    splitter: CallSplitterState,
    hovered_button: Option<CallButton>,
    pressed_button: Option<CallButton>,
    pressed_tile: Option<CallTile>,
    hovered_volume_target: Option<VolumeTarget>,
    call_layout: CallPanelLayout,
    banner_layout: GroupCallBannerLayout,
    incoming_layout: IncomingCallLayout,
}

impl CallPanelState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn call_layout(&self) -> &CallPanelLayout {
        &self.call_layout
    }

    pub fn banner_layout(&self) -> &GroupCallBannerLayout {
        &self.banner_layout
    }

    pub fn incoming_layout(&self) -> &IncomingCallLayout {
        &self.incoming_layout
    }

    pub fn splitter(&self) -> &CallSplitterState {
        &self.splitter
    }

    pub fn splitter_mut(&mut self) -> &mut CallSplitterState {
        &mut self.splitter
    }

    pub fn splitter_rect(&self) -> Rect {
        self.splitter.rect()
    }

    pub fn view_mode(&self) -> CallViewMode {
        self.view_mode
    }

    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen
    }

    pub fn exit_fullscreen(&mut self) -> bool {
        let was = self.fullscreen;
        self.fullscreen = false;
        was
    }

    pub fn set_view_mode(&mut self, mode: CallViewMode) {
        self.view_mode = mode;
        self.focus_lost_remaining = None;
        if matches!(mode, CallViewMode::Grid) {
            self.fullscreen = false;
        }
    }

    pub fn is_strip_collapsed(&self) -> bool {
        self.strip_collapsed
    }

    pub fn is_screen_menu_open(&self) -> bool {
        self.screen_menu_open
    }

    pub fn has_active_popover_or_menu(&self) -> bool {
        self.volume_popover.is_some() || self.screen_menu_open
    }

    pub fn set_collapsed(&mut self, collapsed: bool) {
        self.collapsed = collapsed;
        if collapsed {
            self.volume_popover = None;
            self.screen_menu_open = false;
            self.network_menu_open = false;
            self.context_menu = None;
            self.fullscreen = false;
            self.splitter.clear_hover();
        }
    }

    pub fn open_volume_popover(&mut self, user_id: Uuid, display_name: String, anchor_rect: Rect) {
        self.open_volume_popover_for(VolumeTarget::Voice(user_id), display_name, anchor_rect);
    }

    pub fn open_volume_popover_for(
        &mut self,
        target: VolumeTarget,
        display_name: String,
        anchor_rect: Rect,
    ) {
        self.screen_menu_open = false;
        self.context_menu = None;
        self.volume_popover = Some(VolumePopoverState {
            call_id: self.active_call_id.unwrap_or_else(Uuid::nil),
            target,
            user_id: target.user_id(),
            display_name,
            anchor_rect,
            dragging: false,
        });
    }

    pub fn close_volume_popover(&mut self) {
        self.volume_popover = None;
    }

    pub fn tick_focus_debounce(&mut self, dt_secs: f32) -> bool {
        if !dt_secs.is_finite() || dt_secs <= 0.0 {
            return false;
        }
        let Some(rem) = self.focus_lost_remaining.as_mut() else {
            return false;
        };
        let dt = Duration::from_secs_f32(dt_secs.min(60.0));
        *rem = rem.saturating_sub(dt);
        if rem.is_zero() {
            self.focus_lost_remaining = None;
            self.view_mode = CallViewMode::Grid;
            self.fullscreen = false;
            return true;
        }
        false
    }

    pub fn next_debounce_wake(&self) -> Option<Duration> {
        self.focus_lost_remaining
            .map(|rem| rem.min(Duration::from_millis(500)))
    }

    pub fn open_context_menu(&mut self, user_id: Uuid, anchor_dp: (f32, f32)) {
        self.volume_popover = None;
        self.screen_menu_open = false;
        self.network_menu_open = false;
        self.context_menu = Some(CallContextMenuState::new(
            self.active_call_id.unwrap_or_else(Uuid::nil),
            user_id,
            anchor_dp,
        ));
    }

    pub fn close_context_menu(&mut self) {
        self.context_menu = None;
    }

    pub fn dismiss_overlays(&mut self) {
        self.volume_popover = None;
        self.context_menu = None;
        self.screen_menu_open = false;
        self.network_menu_open = false;
    }

    pub fn has_open_overlay(&self) -> bool {
        self.volume_popover.is_some()
            || self.context_menu.is_some()
            || self.screen_menu_open
            || self.network_menu_open
    }

    pub fn is_dragging_overlay(&self) -> bool {
        self.volume_popover.as_ref().is_some_and(|p| p.dragging)
            || self
                .context_menu
                .as_ref()
                .is_some_and(|m| m.dragging.is_some())
    }

    pub fn sync_from_snapshot(&mut self, snapshot: &AppStateSnapshot) {
        self.splitter
            .sync_from_snapshot(snapshot.settings.call_panel_height_dp);
        let Some(call) = snapshot.active_call.as_ref() else {
            self.active_call_id = None;
            self.volume_popover = None;
            self.screen_menu_open = false;
            self.network_menu_open = false;
            self.context_menu = None;
            self.view_mode = CallViewMode::Grid;
            self.fullscreen = false;
            self.focus_lost_remaining = None;
            self.pressed_tile = None;
            self.splitter.reset_interaction();
            self.call_layout.popover_rect = None;
            self.call_layout.popover_slider_rect = None;
            self.call_layout.context_menu_layout = None;
            return;
        };
        self.active_call_id = Some(call.call_id);
        let me_id = snapshot.me.as_ref().map(|m| m.id);
        if call.local_screen_share.is_none() {
            self.screen_menu_open = false;
        }
        if let Some(pop) = self.volume_popover.as_ref() {
            let valid = pop.call_id == call.call_id
                && match pop.target {
                    VolumeTarget::Voice(uid) => call
                        .participants
                        .iter()
                        .any(|p| p.user_id == uid && is_visible_call_participant(p)),
                    VolumeTarget::Screen(uid) => {
                        me_id != Some(uid)
                            && call.participants.iter().any(|p| {
                                p.user_id == uid
                                    && p.state == CallParticipantState::Joined
                                    && p.screen_sharing
                                    && p.screen_audio_active
                            })
                    }
                };
            if !valid {
                self.volume_popover = None;
                self.call_layout.popover_rect = None;
                self.call_layout.popover_slider_rect = None;
            }
        }
        if let Some(menu) = self.context_menu.as_ref()
            && (menu.call_id != call.call_id
                || !call
                    .participants
                    .iter()
                    .any(|p| p.user_id == menu.user_id && is_visible_call_participant(p)))
        {
            self.context_menu = None;
            self.call_layout.context_menu_layout = None;
        }
        if let CallViewMode::Focus(focused) = self.view_mode {
            let tiles = call_tiles_for_layout(call, me_id);
            if tiles.contains(&focused) {
                self.focus_lost_remaining = None;
            } else if self.focus_lost_remaining.is_none() {
                self.focus_lost_remaining = Some(FOCUS_LOST_DEBOUNCE);
            }
        }
    }

    /// Computes vertical space needed by the active call zone or group banner.
    pub fn desired_top_height_dp(
        &self,
        snapshot: &AppStateSnapshot,
        center_w: f32,
        center_h: f32,
    ) -> f32 {
        if snapshot.active_call.is_some() {
            if self.collapsed {
                return CALL_HEADER_H;
            }
            if let Some(custom_h) = self
                .splitter
                .custom_height_dp()
                .or(snapshot.settings.call_panel_height_dp)
                .filter(|h| h.is_finite() && *h > 0.0)
            {
                return clamp_call_panel_height_dp(custom_h, center_h).round();
            }
            let max_h = (center_h * 0.44).clamp(180.0, 380.0);
            let preferred: f32 = if center_w >= 800.0 { 300.0 } else { 248.0 };
            return clamp_call_panel_height_dp(preferred.min(max_h), center_h).round();
        }
        if active_group_banner_summary(snapshot).is_some() {
            return GROUP_BANNER_H;
        }
        0.0
    }

    /// Handles events for the floating incoming DM call card.
    pub fn handle_incoming_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) -> (bool, Vec<UiAction>) {
        let Some(incoming) = snapshot.incoming_call.as_ref() else {
            return (false, Vec::new());
        };
        self.compute_incoming_layout(viewport);
        let bounds = self.incoming_layout.card_rect;
        let (consumed, clicked) = self.track_buttons(
            event,
            bounds,
            |s, x, y| {
                hit_rects(
                    &[
                        (
                            s.incoming_layout.accept_audio_rect,
                            CallButton::IncomingAcceptAudio,
                        ),
                        (
                            s.incoming_layout.accept_video_rect,
                            CallButton::IncomingAcceptVideo,
                        ),
                        (s.incoming_layout.decline_rect, CallButton::IncomingDecline),
                    ],
                    x,
                    y,
                )
            },
            CallButton::is_incoming,
        );
        let mut actions = Vec::new();
        let no_camera = snapshot.cameras.is_empty();
        if let Some(btn) = clicked {
            match btn {
                CallButton::IncomingAcceptAudio if !snapshot.livekit_degraded => {
                    actions.push(UiAction::Core(CoreCommand::AcceptCall {
                        call_id: incoming.call_id,
                        with_video: false,
                    }));
                }
                CallButton::IncomingAcceptVideo if !snapshot.livekit_degraded && !no_camera => {
                    actions.push(UiAction::Core(CoreCommand::AcceptCall {
                        call_id: incoming.call_id,
                        with_video: true,
                    }));
                }
                CallButton::IncomingDecline => {
                    actions.push(UiAction::Core(CoreCommand::DeclineCall {
                        call_id: incoming.call_id,
                    }));
                }
                _ => {}
            }
        }
        (consumed, actions)
    }

    fn track_buttons(
        &mut self,
        event: &UiInputEvent,
        bounds: Rect,
        hit_fn: impl Fn(&Self, f32, f32) -> Option<CallButton>,
        owns: impl Fn(CallButton) -> bool,
    ) -> (bool, Option<CallButton>) {
        match event {
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                if rect_contains(bounds, *x_dp, *y_dp) {
                    self.hovered_button = hit_fn(self, *x_dp, *y_dp);
                    return (true, None);
                }
                if self.hovered_button.is_some_and(&owns) {
                    self.hovered_button = None;
                }
                (false, None)
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } => {
                if !rect_contains(bounds, *x_dp, *y_dp) {
                    return (false, None);
                }
                self.pressed_button = hit_fn(self, *x_dp, *y_dp);
                (true, None)
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                x_dp,
                y_dp,
                ..
            } => {
                let was = self.pressed_button;
                if was.is_some_and(&owns) {
                    self.pressed_button = None;
                    let clicked = hit_fn(self, *x_dp, *y_dp).filter(|h| Some(*h) == was);
                    return (true, clicked);
                }
                (rect_contains(bounds, *x_dp, *y_dp), None)
            }
            _ => (false, None),
        }
    }

    /// Handles events for the context menu, volume popover, active screen menu, active call panel, or group banner.
    pub fn handle_panel_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        top_rect: Rect,
        viewport: Viewport,
    ) -> (bool, Vec<UiAction>, CallPanelOutcome) {
        let mut actions = Vec::new();
        let mut outcome = CallPanelOutcome::None;
        let s = safe_scale(viewport.scale);

        if self.context_menu.is_some()
            && let Some(call) = snapshot.active_call.as_ref()
        {
            self.compute_call_layout(snapshot, call, top_rect, viewport);
            if let Some(menu_layout) = self.call_layout.context_menu_layout.clone()
                && handle_context_menu_event(
                    &mut self.context_menu,
                    &menu_layout,
                    event,
                    snapshot,
                    call,
                    &mut actions,
                )
            {
                if matches!(event, UiInputEvent::MouseMove { .. }) {
                    self.hovered_button = None;
                    self.hovered_volume_target = None;
                }
                if self.context_menu.is_none() {
                    self.call_layout.context_menu_layout = None;
                }
                return (true, actions, outcome);
            }
            if self.context_menu.is_none() {
                self.call_layout.context_menu_layout = None;
            }
        }

        if self.volume_popover.is_some() {
            if matches!(
                event,
                UiInputEvent::KeyDown {
                    key: KeyCode::Escape,
                    ..
                }
            ) {
                self.volume_popover = None;
                self.call_layout.popover_rect = None;
                self.call_layout.popover_slider_rect = None;
                return (true, actions, outcome);
            }
            if let Some(call) = snapshot.active_call.as_ref() {
                if self
                    .volume_popover
                    .as_ref()
                    .is_some_and(|p| p.call_id != call.call_id)
                {
                    self.volume_popover = None;
                    self.call_layout.popover_rect = None;
                    self.call_layout.popover_slider_rect = None;
                } else {
                    self.compute_call_layout(snapshot, call, top_rect, viewport);
                    if handle_volume_popover_event(
                        &mut self.volume_popover,
                        &self.call_layout,
                        snapshot.me.as_ref().map(|m| m.id),
                        event,
                        &mut actions,
                    ) {
                        if matches!(event, UiInputEvent::MouseMove { .. }) {
                            self.hovered_button = None;
                            self.hovered_volume_target = None;
                        }
                        return (true, actions, outcome);
                    }
                }
            }
        }

        if self.screen_menu_open
            && let Some(call) = snapshot.active_call.as_ref()
        {
            self.compute_call_layout(snapshot, call, top_rect, viewport);
            let update_disabled = call
                .local_screen_share
                .as_ref()
                .is_none_or(|local| local.starting);
            if handle_screen_menu_event(
                ScreenMenuUiState {
                    open: &mut self.screen_menu_open,
                    hovered: &mut self.hovered_button,
                    pressed: &mut self.pressed_button,
                },
                &self.call_layout,
                update_disabled,
                event,
                &mut actions,
                &mut outcome,
            ) {
                return (true, actions, outcome);
            }
        }

        if self.network_menu_open
            && let Some(call) = snapshot.active_call.as_ref()
        {
            self.compute_call_layout(snapshot, call, top_rect, viewport);
            if self.handle_network_menu_event(event, &mut actions) {
                return (true, actions, outcome);
            }
        }

        if matches!(
            event,
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            }
        ) && self.fullscreen
        {
            self.fullscreen = false;
            actions.push(UiAction::SetWindowFullscreen(false));
            return (true, actions, outcome);
        }

        if top_rect.h <= 0.0 {
            return (false, actions, outcome);
        }

        if let Some(call) = snapshot.active_call.as_ref() {
            self.compute_call_layout(snapshot, call, top_rect, viewport);
            let consumed = self.handle_active_call_event(
                event,
                snapshot,
                call,
                (top_rect, viewport),
                &mut actions,
                &mut outcome,
            );
            return (consumed, actions, outcome);
        }

        if let Some(summary) = active_group_banner_summary(snapshot) {
            self.compute_banner_layout(top_rect, s);
            let consumed =
                self.handle_banner_event(event, snapshot, summary, top_rect, &mut actions);
            return (consumed, actions, outcome);
        }

        (false, actions, outcome)
    }

    fn handle_network_menu_event(
        &mut self,
        event: &UiInputEvent,
        actions: &mut Vec<UiAction>,
    ) -> bool {
        let Some(menu_r) = self.call_layout.network_menu_rect else {
            self.network_menu_open = false;
            return false;
        };
        let hit_item = |x: f32, y: f32| -> Option<(CallButton, NetworkModePreference)> {
            if self
                .call_layout
                .network_menu_auto_rect
                .is_some_and(|r| rect_contains(r, x, y))
            {
                Some((CallButton::NetworkMenuAuto, NetworkModePreference::Auto))
            } else if self
                .call_layout
                .network_menu_normal_rect
                .is_some_and(|r| rect_contains(r, x, y))
            {
                Some((CallButton::NetworkMenuNormal, NetworkModePreference::Normal))
            } else if self
                .call_layout
                .network_menu_lowbw_rect
                .is_some_and(|r| rect_contains(r, x, y))
            {
                Some((
                    CallButton::NetworkMenuLowBw,
                    NetworkModePreference::LowBandwidth,
                ))
            } else {
                None
            }
        };
        match event {
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } => {
                self.network_menu_open = false;
                self.pressed_button = None;
                true
            }
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                if rect_contains(menu_r, *x_dp, *y_dp) {
                    self.hovered_button = hit_item(*x_dp, *y_dp).map(|(b, _)| b);
                    true
                } else {
                    if matches!(
                        self.hovered_button,
                        Some(
                            CallButton::NetworkMenuAuto
                                | CallButton::NetworkMenuNormal
                                | CallButton::NetworkMenuLowBw
                        )
                    ) {
                        self.hovered_button = None;
                    }
                    false
                }
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } => {
                if rect_contains(menu_r, *x_dp, *y_dp) {
                    self.pressed_button = hit_item(*x_dp, *y_dp).map(|(b, _)| b);
                    true
                } else {
                    self.network_menu_open = false;
                    self.pressed_button = None;
                    self.call_layout
                        .network_mode_btn_rect
                        .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
                }
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                x_dp,
                y_dp,
                ..
            } => {
                let was = self.pressed_button;
                if matches!(
                    was,
                    Some(
                        CallButton::NetworkMenuAuto
                            | CallButton::NetworkMenuNormal
                            | CallButton::NetworkMenuLowBw
                    )
                ) {
                    self.pressed_button = None;
                    if let Some((btn, pref)) = hit_item(*x_dp, *y_dp)
                        && Some(btn) == was
                    {
                        actions.push(UiAction::Core(CoreCommand::SetNetworkModePreference(pref)));
                    }
                    self.network_menu_open = false;
                    true
                } else {
                    rect_contains(menu_r, *x_dp, *y_dp)
                }
            }
            _ => false,
        }
    }

    fn handle_active_call_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        call: &ActiveCallState,
        area: (Rect, Viewport),
        actions: &mut Vec<UiAction>,
        outcome: &mut CallPanelOutcome,
    ) -> bool {
        let (top_rect, viewport) = area;
        if let UiInputEvent::MouseMove { x_dp, y_dp } = event {
            self.hovered_volume_target = if rect_contains(top_rect, *x_dp, *y_dp) {
                self.call_layout
                    .target_volume_btn_rects
                    .iter()
                    .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
                    .map(|(target, _)| *target)
            } else {
                None
            };
        }
        if let UiInputEvent::MouseButton {
            button: MouseButtonKind::Right,
            state: ElementState::Pressed,
            x_dp,
            y_dp,
            ..
        } = event
            && rect_contains(top_rect, *x_dp, *y_dp)
            && let Some((uid, _)) = self
                .call_layout
                .tile_rects
                .iter()
                .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
                .copied()
            && call
                .participants
                .iter()
                .any(|p| p.user_id == uid && is_visible_call_participant(p))
        {
            self.active_call_id = Some(call.call_id);
            self.open_context_menu(uid, (*x_dp, *y_dp));
            self.compute_call_layout(snapshot, call, top_rect, viewport);
            return true;
        }
        if let UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Pressed,
            x_dp,
            y_dp,
            ..
        } = event
            && rect_contains(top_rect, *x_dp, *y_dp)
        {
            for (target, rect) in &self.call_layout.target_volume_btn_rects {
                if rect_contains(*rect, *x_dp, *y_dp) {
                    let uid = target.user_id();
                    let name = call
                        .participants
                        .iter()
                        .find(|p| p.user_id == uid && is_visible_call_participant(p))
                        .map(|p| p.display_name.clone())
                        .unwrap_or_else(|| "Участник".to_string());
                    if self
                        .volume_popover
                        .as_ref()
                        .is_some_and(|p| p.call_id == call.call_id && p.target == *target)
                    {
                        self.volume_popover = None;
                    } else {
                        self.active_call_id = Some(call.call_id);
                        self.open_volume_popover_for(*target, name, *rect);
                    }
                    return true;
                }
            }
            if self.hit_call_button(*x_dp, *y_dp).is_none()
                && let Some((tile, _)) = self
                    .call_layout
                    .call_tile_rects
                    .iter()
                    .rev()
                    .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
            {
                self.pressed_tile = Some(*tile);
                return true;
            }
        }
        if let UiInputEvent::MouseButton {
            button: MouseButtonKind::Left,
            state: ElementState::Released,
            x_dp,
            y_dp,
            ..
        } = event
            && let Some(pressed) = self.pressed_tile.take()
        {
            let hit = self
                .call_layout
                .call_tile_rects
                .iter()
                .rev()
                .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
                .map(|(t, _)| *t);
            if hit == Some(pressed) && self.view_mode != CallViewMode::Focus(pressed) {
                self.view_mode = CallViewMode::Focus(pressed);
                self.focus_lost_remaining = None;
            }
            return true;
        }
        let (consumed, clicked) =
            self.track_buttons(event, top_rect, |s, x, y| s.hit_call_button(x, y), |_| true);
        let no_camera = snapshot.cameras.is_empty();
        if let Some(btn) = clicked {
            match btn {
                CallButton::Collapse => {
                    let was_fs = self.fullscreen;
                    self.set_collapsed(!self.collapsed);
                    if was_fs && !self.fullscreen {
                        actions.push(UiAction::SetWindowFullscreen(false));
                    }
                }
                CallButton::NetworkMode => {
                    self.volume_popover = None;
                    self.context_menu = None;
                    self.screen_menu_open = false;
                    self.network_menu_open = !self.network_menu_open;
                }
                CallButton::ScreenAudioOverride => {
                    actions.push(UiAction::Core(CoreCommand::SetScreenShareAudioOverride(
                        !snapshot.screen_audio_override,
                    )));
                }
                CallButton::FocusGrid => {
                    self.view_mode = CallViewMode::Grid;
                    self.focus_lost_remaining = None;
                    if self.fullscreen {
                        self.fullscreen = false;
                        actions.push(UiAction::SetWindowFullscreen(false));
                    }
                }
                CallButton::FocusFullscreen => {
                    self.fullscreen = !self.fullscreen;
                    actions.push(UiAction::SetWindowFullscreen(self.fullscreen));
                }
                CallButton::FocusStripToggle => {
                    self.strip_collapsed = !self.strip_collapsed;
                }
                CallButton::AudioWarningEnable => {
                    if let Some(local) = call.local_screen_share.as_ref()
                        && !local.starting
                    {
                        actions.push(UiAction::Core(CoreCommand::UpdateScreenShare {
                            resolution: local.config.resolution,
                            fps: local.config.fps,
                            content_type: local.config.content_type,
                            audio_mode: ScreenAudioMode::System,
                        }));
                    }
                }
                CallButton::AudioWarningDismiss => {
                    actions.push(UiAction::Core(CoreCommand::DismissScreenAudioWarning));
                }
                CallButton::Mute => {
                    actions.push(UiAction::Core(CoreCommand::SetMuted(!call.muted)));
                }
                CallButton::Deafen => {
                    actions.push(UiAction::Core(CoreCommand::SetDeafened(!call.deafened)));
                }
                CallButton::Camera if !no_camera || call.camera_on => {
                    actions.push(UiAction::Core(CoreCommand::SetCameraEnabled(
                        !call.camera_on,
                    )));
                }
                CallButton::ScreenShare => {
                    if call.local_screen_share.is_some() {
                        self.volume_popover = None;
                        self.context_menu = None;
                        self.network_menu_open = false;
                        self.screen_menu_open = !self.screen_menu_open;
                    } else {
                        *outcome = CallPanelOutcome::OpenScreenSharePickerStart;
                        actions.push(UiAction::Core(CoreCommand::RefreshScreenSources));
                    }
                }
                CallButton::Settings => *outcome = CallPanelOutcome::OpenAudioSettings,
                CallButton::Leave => {
                    self.volume_popover = None;
                    self.screen_menu_open = false;
                    self.network_menu_open = false;
                    self.context_menu = None;
                    if self.fullscreen {
                        self.fullscreen = false;
                        actions.push(UiAction::SetWindowFullscreen(false));
                    }
                    actions.push(UiAction::Core(CoreCommand::LeaveCall));
                }
                _ => {}
            }
        }
        consumed
    }

    fn handle_banner_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        summary: &CallSummaryDto,
        top_rect: Rect,
        actions: &mut Vec<UiAction>,
    ) -> bool {
        let (consumed, clicked) = self.track_buttons(
            event,
            top_rect,
            |s, x, y| {
                hit_rects(
                    &[
                        (s.banner_layout.join_audio_rect, CallButton::BannerJoinAudio),
                        (s.banner_layout.join_video_rect, CallButton::BannerJoinVideo),
                    ],
                    x,
                    y,
                )
            },
            |_| true,
        );
        let no_camera = snapshot.cameras.is_empty();
        if let Some(btn) = clicked {
            match btn {
                CallButton::BannerJoinAudio if !snapshot.livekit_degraded => {
                    actions.push(UiAction::Core(CoreCommand::JoinCall {
                        call_id: summary.id,
                        with_video: false,
                    }));
                }
                CallButton::BannerJoinVideo if !snapshot.livekit_degraded && !no_camera => {
                    actions.push(UiAction::Core(CoreCommand::JoinCall {
                        call_id: summary.id,
                        with_video: true,
                    }));
                }
                _ => {}
            }
        }
        consumed
    }

    /// Renders the active call zone or group call banner in `top_rect`.
    pub fn render_top_zone(
        &mut self,
        ctx: &mut CallRenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        top_rect: Rect,
        viewport: Viewport,
    ) {
        if top_rect.h <= 0.0 || top_rect.w <= 0.0 {
            return;
        }
        let s = safe_scale(viewport.scale);
        if let Some(call) = snapshot.active_call.as_ref() {
            self.compute_call_layout(snapshot, call, top_rect, viewport);
            self.render_active_call(ctx, snapshot, call, s);
        } else if let Some(summary) = active_group_banner_summary(snapshot) {
            self.compute_banner_layout(top_rect, s);
            let btn_state = |id, disabled| ButtonState {
                hovered: self.hovered_button == Some(id),
                pressed: self.pressed_button == Some(id),
                disabled,
            };
            render_group_banner(
                ctx.list,
                ctx.ts,
                ctx.icons,
                GroupBannerRenderInfo {
                    layout: &self.banner_layout,
                    snapshot,
                    summary,
                    audio_state: btn_state(CallButton::BannerJoinAudio, snapshot.livekit_degraded),
                    video_state: btn_state(
                        CallButton::BannerJoinVideo,
                        snapshot.livekit_degraded || snapshot.cameras.is_empty(),
                    ),
                    scale: s,
                },
            );
        }
    }

    /// Renders floating call overlays (volume popover, active screen menu, and participant context menu).
    /// Call [`Self::render_incoming_overlay`] separately above regular modals so the incoming DM call
    /// card stays visible and aligned with its hit-test priority.
    pub fn render_overlays(
        &mut self,
        ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) {
        let s = safe_scale(viewport.scale);
        if let (Some(call), Some(pop)) =
            (snapshot.active_call.as_ref(), self.volume_popover.clone())
            && pop.call_id == call.call_id
            && let (Some(pop_rect), Some(slider_rect)) = (
                self.call_layout.popover_rect,
                self.call_layout.popover_slider_rect,
            )
            && let Some(p) = call.participants.iter().find(|p| {
                p.user_id == pop.user_id
                    && match pop.target {
                        VolumeTarget::Voice(_) => is_visible_call_participant(p),
                        VolumeTarget::Screen(_) => {
                            p.state == CallParticipantState::Joined
                                && p.screen_sharing
                                && p.screen_audio_active
                        }
                    }
            })
        {
            let is_self = snapshot.me.as_ref().is_some_and(|m| m.id == pop.user_id);
            let (title, gain) = match pop.target {
                VolumeTarget::Voice(_) if is_self => (
                    "Громкость микрофона".to_string(),
                    effective_mic_gain(snapshot),
                ),
                VolumeTarget::Voice(_) => (
                    format!("Громкость: {}", pop.display_name),
                    p.local_volume.clamp(0.0, 2.0),
                ),
                VolumeTarget::Screen(_) => (
                    format!("Звук экрана: {}", pop.display_name),
                    p.screen_local_volume.clamp(0.0, 2.0),
                ),
            };
            render_volume_popover(
                ctx.list,
                ctx.ts,
                VolumePopoverView {
                    pop_rect,
                    slider_rect,
                    title: &title,
                    gain,
                    scale: s,
                },
            );
        }

        if self.screen_menu_open
            && snapshot
                .active_call
                .as_ref()
                .is_some_and(|c| c.local_screen_share.is_some())
            && let (Some(menu_rect), Some(update_rect), Some(stop_rect)) = (
                self.call_layout.screen_menu_rect,
                self.call_layout.screen_menu_update_rect,
                self.call_layout.screen_menu_stop_rect,
            )
        {
            render_active_screen_menu(
                ctx.list,
                ctx.ts,
                ActiveScreenMenuInfo {
                    menu_rect,
                    update_rect,
                    stop_rect,
                    hovered_update: self.hovered_button == Some(CallButton::ScreenMenuUpdate),
                    hovered_stop: self.hovered_button == Some(CallButton::ScreenMenuStop),
                    scale: s,
                },
            );
        }

        if self.network_menu_open
            && snapshot.active_call.is_some()
            && let (Some(menu_rect), Some(auto_rect), Some(normal_rect), Some(lowbw_rect)) = (
                self.call_layout.network_menu_rect,
                self.call_layout.network_menu_auto_rect,
                self.call_layout.network_menu_normal_rect,
                self.call_layout.network_menu_lowbw_rect,
            )
        {
            render_network_mode_menu(
                ctx.list,
                ctx.ts,
                NetworkModeMenuInfo {
                    menu_rect,
                    auto_rect,
                    normal_rect,
                    lowbw_rect,
                    current_pref: snapshot.network_mode_pref,
                    hovered_auto: self.hovered_button == Some(CallButton::NetworkMenuAuto),
                    hovered_normal: self.hovered_button == Some(CallButton::NetworkMenuNormal),
                    hovered_lowbw: self.hovered_button == Some(CallButton::NetworkMenuLowBw),
                    scale: s,
                },
            );
        }

        if let (Some(call), Some(menu), Some(menu_layout)) = (
            snapshot.active_call.as_ref(),
            self.context_menu.as_ref(),
            self.call_layout.context_menu_layout.as_ref(),
        ) && menu.call_id == call.call_id
            && let Some(participant) = call
                .participants
                .iter()
                .find(|p| p.user_id == menu.user_id && is_visible_call_participant(p))
        {
            render_call_context_menu(
                ctx.list,
                ctx.ts,
                menu,
                menu_layout,
                snapshot,
                participant,
                s,
            );
        }
    }

    /// Renders the floating incoming DM call card above regular modals (such as members/search).
    pub fn render_incoming_overlay(
        &mut self,
        ctx: &mut RenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        viewport: Viewport,
    ) {
        let s = safe_scale(viewport.scale);
        if let Some(incoming) = snapshot.incoming_call.as_ref() {
            self.compute_incoming_layout(viewport);
            let btn_state = |id, disabled| ButtonState {
                hovered: self.hovered_button == Some(id),
                pressed: self.pressed_button == Some(id),
                disabled,
            };
            render_incoming_overlay(
                ctx,
                IncomingOverlayRenderInfo {
                    layout: &self.incoming_layout,
                    snapshot,
                    incoming,
                    audio_state: btn_state(
                        CallButton::IncomingAcceptAudio,
                        snapshot.livekit_degraded,
                    ),
                    video_state: btn_state(
                        CallButton::IncomingAcceptVideo,
                        snapshot.livekit_degraded || snapshot.cameras.is_empty(),
                    ),
                    decline_state: btn_state(CallButton::IncomingDecline, false),
                    scale: s,
                },
            );
        }
    }

    fn compute_call_layout(
        &mut self,
        snapshot: &AppStateSnapshot,
        call: &ActiveCallState,
        rect: Rect,
        viewport: Viewport,
    ) {
        let s = safe_scale(viewport.scale);
        let snapped = snap_rect(rect, s);
        let usable_header_h = CALL_HEADER_H - 1.0;
        let collapse_btn_h = 26.0;
        let collapse_btn_y = snap_dp(snapped.y + (usable_header_h - collapse_btn_h) * 0.5, s);
        let mut layout = CallPanelLayout {
            panel_rect: snapped,
            collapse_btn_rect: srect(
                snapped.right() - 126.0,
                collapse_btn_y,
                112.0,
                collapse_btn_h,
                s,
            ),
            ..CallPanelLayout::default()
        };

        if snapped.w >= 380.0 {
            let net_w = 68.0;
            layout.network_mode_btn_rect = Some(srect(
                layout.collapse_btn_rect.x - 8.0 - net_w,
                collapse_btn_y,
                net_w,
                collapse_btn_h,
                s,
            ));
        }

        let mut header_right_edge = layout
            .network_mode_btn_rect
            .map_or(layout.collapse_btn_rect.x, |r| r.x);

        if snapshot.effective_network_mode == EffectiveNetworkMode::Survival {
            let me_id = snapshot.me.as_ref().map(|m| m.id);
            let has_remote_screen = snapshot.survival_video_status
                == SurvivalVideoStatus::TileScreen
                || call.participants.iter().any(|p| {
                    me_id != Some(p.user_id)
                        && p.state == CallParticipantState::Joined
                        && p.screen_sharing
                });
            if has_remote_screen && header_right_edge - snapped.x >= 260.0 {
                let audio_w = 108.0;
                let audio_r = srect(
                    header_right_edge - 8.0 - audio_w,
                    collapse_btn_y,
                    audio_w,
                    collapse_btn_h,
                    s,
                );
                header_right_edge = audio_r.x;
                layout.screen_audio_override_btn_rect = Some(audio_r);
            }
            if header_right_edge - snapped.x >= 180.0 {
                let wanted_w = survival_header_badge_width(snapshot.survival_video_status);
                let max_w = (header_right_edge - snapped.x - 160.0).max(88.0);
                let badge_w = wanted_w.min(max_w);
                layout.survival_badge_rect = Some(srect(
                    header_right_edge - 8.0 - badge_w,
                    collapse_btn_y,
                    badge_w,
                    collapse_btn_h,
                    s,
                ));
            }
        }

        if self.network_menu_open
            && let Some(anchor) = layout.network_mode_btn_rect
        {
            let (menu_r, auto_r, normal_r, lowbw_r) =
                compute_network_mode_menu_layout(anchor, viewport);
            layout.network_menu_rect = Some(menu_r);
            layout.network_menu_auto_rect = Some(auto_r);
            layout.network_menu_normal_rect = Some(normal_r);
            layout.network_menu_lowbw_rect = Some(lowbw_r);
        }

        let visible: Vec<&CallParticipantView> = call
            .participants
            .iter()
            .filter(|p| is_visible_call_participant(p))
            .collect();

        if !self.collapsed {
            let has_warning = call
                .local_screen_share
                .as_ref()
                .and_then(|st| st.audio_warning.as_deref())
                .is_some_and(|w| !w.is_empty());

            let controls_top = snapped.bottom() - CALL_CONTROLS_H;
            let usable_ctrl_h = CALL_CONTROLS_H - 1.0;
            let ctrl_y = snap_dp(controls_top + (usable_ctrl_h - 34.0) * 0.5, s);
            let warn_y = controls_top - AUDIO_WARNING_BANNER_H - 2.0;
            let grid_bottom_limit = if has_warning {
                warn_y - 4.0
            } else {
                controls_top
            };

            let grid_y = snapped.y + CALL_HEADER_H + 4.0;
            let grid_h = (grid_bottom_limit - grid_y).max(0.0);
            let grid_rect = srect(
                snapped.x + 14.0,
                grid_y,
                (snapped.w - 28.0).max(120.0),
                grid_h,
                s,
            );
            layout.grid_rect = grid_rect;

            let me_id = snapshot.me.as_ref().map(|m| m.id);
            let tiles = call_tiles_for_layout(call, me_id);
            let record_tile = |layout: &mut CallPanelLayout,
                               tile_id: CallTile,
                               tile: Rect,
                               compact: bool| {
                if tile.w <= 0.0 || tile.h <= 0.0 {
                    return;
                }
                layout.call_tile_rects.push((tile_id, tile));
                match tile_id {
                    CallTile::Participant(uid) => {
                        layout.tile_rects.push((uid, tile));
                        if !compact && tile.h >= 32.0 && tile.w >= 76.0 {
                            let vol_r =
                                srect(tile.right() - 76.0, tile.bottom() - 32.0, 68.0, 24.0, s);
                            layout.volume_btn_rects.push((uid, vol_r));
                            layout
                                .target_volume_btn_rects
                                .push((VolumeTarget::Voice(uid), vol_r));
                        }
                    }
                    CallTile::ScreenShare { user_id, is_local } => {
                        if !compact && !is_local && tile.h >= 32.0 && tile.w >= 76.0 {
                            let has_audio = call.participants.iter().any(|p| {
                                p.user_id == user_id
                                    && p.state == CallParticipantState::Joined
                                    && p.screen_sharing
                                    && p.screen_audio_active
                            });
                            if has_audio {
                                let vol_r =
                                    srect(tile.right() - 76.0, tile.bottom() - 32.0, 68.0, 24.0, s);
                                layout
                                    .target_volume_btn_rects
                                    .push((VolumeTarget::Screen(user_id), vol_r));
                            }
                        }
                    }
                }
            };

            match self.view_mode {
                CallViewMode::Grid => {
                    if grid_rect.h > 0.0 {
                        let (cols, rows) = adaptive_grid_dims(tiles.len().max(1), grid_rect.w);
                        let gap = 10.0;
                        let tile_w = ((grid_rect.w - gap * (cols.saturating_sub(1) as f32))
                            / cols as f32)
                            .max(84.0);
                        let row_gap = if rows > 1 {
                            ((grid_rect.h - rows as f32) / (rows - 1) as f32).clamp(0.0, gap)
                        } else {
                            0.0
                        };
                        let tile_h = ((grid_rect.h - row_gap * (rows.saturating_sub(1) as f32))
                            / rows as f32)
                            .max(0.0);
                        for (idx, tile_id) in tiles.iter().copied().enumerate() {
                            let (col, row) = (idx % cols, idx / cols);
                            if row >= rows {
                                break;
                            }
                            let tx = grid_rect.x + col as f32 * (tile_w + gap);
                            let ty = snap_dp(grid_rect.y + row as f32 * (tile_h + row_gap), s);
                            let max_h = (grid_rect.bottom() - ty).max(0.0);
                            let mut tile_r = srect(tx, ty, tile_w, tile_h.min(max_h), s);
                            if tile_r.bottom() > grid_rect.bottom() {
                                tile_r.h = (grid_rect.bottom() - tile_r.y).max(0.0);
                            }
                            record_tile(&mut layout, tile_id, tile_r, false);
                        }
                    }
                }
                CallViewMode::Focus(focused) => {
                    let fl =
                        compute_focus_layout(grid_rect, focused, &tiles, self.strip_collapsed, s);
                    layout.focus_bar_rect = Some(fl.bar_rect);
                    layout.focus_grid_btn_rect = Some(fl.grid_btn_rect);
                    layout.focus_fullscreen_btn_rect = Some(fl.fullscreen_btn_rect);
                    layout.focus_strip_toggle_btn_rect = fl.strip_toggle_btn_rect;
                    layout.focus_strip_rect = fl.strip_rect;
                    record_tile(&mut layout, focused, fl.stage_rect, false);
                    for (thumb_id, thumb_rect) in fl.strip_tiles {
                        record_tile(&mut layout, thumb_id, thumb_rect, true);
                    }
                }
            }

            if has_warning {
                let (banner_r, enable_r, dismiss_r) =
                    compute_audio_warning_layout(snapped, warn_y, s);
                layout.audio_warning_rect = Some(banner_r);
                layout.audio_warning_enable_btn_rect = Some(enable_r);
                layout.audio_warning_dismiss_btn_rect = Some(dismiss_r);
            }

            let bar = compute_control_bar_layout(
                snapped,
                ctrl_y,
                snapshot.cameras.is_empty(),
                call.camera_on,
                call.local_screen_share.is_some(),
                s,
            );
            layout.mute_btn_rect = Some(bar.mute);
            layout.deafen_btn_rect = Some(bar.deafen);
            layout.camera_btn_rect = Some(bar.camera);
            layout.screen_share_btn_rect = Some(bar.screen_share);
            layout.settings_btn_rect = Some(bar.settings);
            layout.leave_btn_rect = Some(bar.leave);
            layout.control_bar_compact = bar.density.is_compact();
            self.control_bar_density = bar.density;

            if let Some(pop) = self.volume_popover.as_ref()
                && pop.call_id == call.call_id
            {
                let (vw, vh) = (viewport.width_dp(), viewport.height_dp());
                let px = (pop.anchor_rect.right() - POPOVER_W)
                    .clamp(12.0, (vw - POPOVER_W - 12.0).max(12.0));
                let py = (pop.anchor_rect.y - POPOVER_H - 8.0)
                    .clamp(12.0, (vh - POPOVER_H - 12.0).max(12.0));
                let pop_rect = srect(px, py, POPOVER_W, POPOVER_H, s);
                layout.popover_rect = Some(pop_rect);
                layout.popover_slider_rect = Some(srect(
                    pop_rect.x + 14.0,
                    pop_rect.y + 42.0,
                    pop_rect.w - 28.0,
                    8.0,
                    s,
                ));
            }

            if self.screen_menu_open
                && let Some(anchor) = layout.screen_share_btn_rect
            {
                let (menu_r, update_r, stop_r) = compute_screen_menu_layout(anchor, viewport);
                layout.screen_menu_rect = Some(menu_r);
                layout.screen_menu_update_rect = Some(update_r);
                layout.screen_menu_stop_rect = Some(stop_r);
            }

            if let Some(menu) = self.context_menu.as_ref()
                && menu.call_id == call.call_id
                && let Some(participant) =
                    visible.iter().copied().find(|p| p.user_id == menu.user_id)
            {
                layout.context_menu_layout = Some(compute_context_menu_layout(
                    menu,
                    snapshot,
                    participant,
                    snapped,
                    viewport,
                ));
            }
        }
        self.call_layout = layout;
    }

    fn compute_banner_layout(&mut self, rect: Rect, scale: f32) {
        let s = safe_scale(scale);
        let snapped = snap_rect(rect, s);
        let btn_y = snapped.y + (snapped.h - 30.0) * 0.5;
        let join_cam = srect(snapped.right() - 146.0, btn_y, 132.0, 30.0, s);
        let join_audio = srect(join_cam.x - 194.0, btn_y, 184.0, 30.0, s);
        self.banner_layout = GroupCallBannerLayout {
            banner_rect: snapped,
            join_audio_rect: join_audio,
            join_video_rect: join_cam,
        };
    }

    fn compute_incoming_layout(&mut self, viewport: Viewport) {
        let s = safe_scale(viewport.scale);
        let (vw, vh) = (viewport.width_dp(), viewport.height_dp());
        let card_w = INCOMING_CARD_W.min((vw - 24.0).max(240.0));
        let card = srect(
            (vw - card_w - 20.0).max(12.0),
            (vh - INCOMING_CARD_H - 82.0).max(12.0),
            card_w,
            INCOMING_CARD_H,
            s,
        );
        let btn_y = card.bottom() - 48.0;
        let accept_w = (card.w - 28.0 - 40.0 - 130.0 - 16.0).max(90.0);
        let accept_audio = srect(card.x + 14.0, btn_y, accept_w, 34.0, s);
        let accept_video = srect(accept_audio.right() + 8.0, btn_y, 130.0, 34.0, s);
        let decline = srect(accept_video.right() + 8.0, btn_y, 40.0, 34.0, s);
        self.incoming_layout = IncomingCallLayout {
            card_rect: card,
            accept_audio_rect: accept_audio,
            accept_video_rect: accept_video,
            decline_rect: decline,
        };
    }

    fn draw_buttons(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        specs: &[CallBtnSpec<'_>],
        scale: f32,
    ) {
        for &(rect, id, label, icon, style, disabled) in specs {
            let btn = Button {
                label,
                icon,
                style,
                state: ButtonState {
                    hovered: self.hovered_button == Some(id),
                    pressed: self.pressed_button == Some(id),
                    disabled,
                },
            };
            draw_button(list, ts, icons, rect, btn, scale);
        }
    }

    fn hit_call_button(&self, x: f32, y: f32) -> Option<CallButton> {
        let checks = [
            (
                Some(self.call_layout.collapse_btn_rect),
                CallButton::Collapse,
            ),
            (
                self.call_layout.network_mode_btn_rect,
                CallButton::NetworkMode,
            ),
            (
                self.call_layout.screen_audio_override_btn_rect,
                CallButton::ScreenAudioOverride,
            ),
            (self.call_layout.focus_grid_btn_rect, CallButton::FocusGrid),
            (
                self.call_layout.focus_fullscreen_btn_rect,
                CallButton::FocusFullscreen,
            ),
            (
                self.call_layout.focus_strip_toggle_btn_rect,
                CallButton::FocusStripToggle,
            ),
            (
                self.call_layout.audio_warning_enable_btn_rect,
                CallButton::AudioWarningEnable,
            ),
            (
                self.call_layout.audio_warning_dismiss_btn_rect,
                CallButton::AudioWarningDismiss,
            ),
            (self.call_layout.mute_btn_rect, CallButton::Mute),
            (self.call_layout.deafen_btn_rect, CallButton::Deafen),
            (self.call_layout.camera_btn_rect, CallButton::Camera),
            (
                self.call_layout.screen_share_btn_rect,
                CallButton::ScreenShare,
            ),
            (self.call_layout.settings_btn_rect, CallButton::Settings),
            (self.call_layout.leave_btn_rect, CallButton::Leave),
        ];
        checks
            .into_iter()
            .find_map(|(r, btn)| r.filter(|rect| rect_contains(*rect, x, y)).map(|_| btn))
    }

    fn render_active_call(
        &self,
        ctx: &mut CallRenderCtx<'_>,
        snapshot: &AppStateSnapshot,
        call: &ActiveCallState,
        scale: f32,
    ) {
        let list = &mut *ctx.list;
        let ts = &mut *ctx.ts;
        let icons = &mut *ctx.icons;
        let s = safe_scale(scale);
        let rect = self.call_layout.panel_rect;
        list.rect(rect, palette::BG);
        list.rect(
            snap_rect(Rect::new(rect.x, rect.bottom() - 1.0, rect.w, 1.0), s),
            palette::BORDER,
        );

        let count = call
            .participants
            .iter()
            .filter(|p| is_visible_call_participant(p))
            .count();
        let prefix = if call.reconnecting {
            "Переподключение"
        } else if !call.connected {
            "Подключение"
        } else {
            "Активный звонок"
        };
        let mut header_p = Paragraph::new(Wrap::Words);
        header_p.push(
            &format!("{prefix} · {count} {}", plural_participants(count)),
            TextStyle::sans_bold(13.0, palette::TEXT),
        );
        let q = &snapshot.connection_quality;
        if let Some(rtt) = q.rtt_ms {
            let transport = if q.transport.is_empty() {
                "WebRTC"
            } else {
                &q.transport
            };
            let color = if q.loss_pct > 3.0 || rtt > 180 {
                palette::WARNING
            } else {
                palette::SUCCESS
            };
            header_p.push(
                &format!("   {rtt} ms · {:.0}% потерь · {transport}", q.loss_pct),
                TextStyle::sans(12.0, color),
            );
        }
        let screen_active = call.local_screen_share.is_some()
            || call
                .participants
                .iter()
                .any(|p| p.state == CallParticipantState::Joined && p.screen_sharing);
        if screen_active && let Some(screen_hud) = format_screen_hud_stats(q) {
            header_p.push(
                &format!("   {screen_hud}"),
                TextStyle::sans(12.0, palette::ACCENT),
            );
        }
        if snapshot.livekit_degraded {
            header_p.push(
                "   LiveKit: ограничен (degraded)",
                TextStyle::sans_bold(12.0, palette::WARNING),
            );
        }
        let header_right_limit = self
            .call_layout
            .survival_badge_rect
            .or(self.call_layout.screen_audio_override_btn_rect)
            .or(self.call_layout.network_mode_btn_rect)
            .map_or(self.call_layout.collapse_btn_rect.x, |r| r.x);
        header_p.layout(ts, (header_right_limit - rect.x - 24.0).max(80.0), s);
        let usable_header_h = CALL_HEADER_H - 1.0;
        let hy = snap_dp(
            rect.y + ((usable_header_h - header_p.height_px() as f32 / s) * 0.5).max(2.0),
            s,
        );
        ts.draw_paragraph(list, &header_p, snap_dp(rect.x + 14.0, s), hy);

        if snapshot.effective_network_mode == EffectiveNetworkMode::Survival
            && let Some(badge_r) = self.call_layout.survival_badge_rect
        {
            render_survival_header_badge(list, ts, badge_r, snapshot.survival_video_status, s);
        }

        let collapse_lbl = if self.collapsed {
            "Развернуть"
        } else {
            "Свернуть"
        };
        let mut header_btns: Vec<CallBtnSpec<'_>> = Vec::with_capacity(3);
        if let Some(audio_r) = self.call_layout.screen_audio_override_btn_rect {
            let style = if snapshot.screen_audio_override {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            };
            header_btns.push((
                audio_r,
                CallButton::ScreenAudioOverride,
                "Звук демки",
                None,
                style,
                false,
            ));
        }
        if let Some(net_r) = self.call_layout.network_mode_btn_rect {
            let style = if self.network_menu_open {
                ButtonStyle::Primary
            } else {
                ButtonStyle::Secondary
            };
            header_btns.push((net_r, CallButton::NetworkMode, "Сеть", None, style, false));
        }
        header_btns.push((
            self.call_layout.collapse_btn_rect,
            CallButton::Collapse,
            collapse_lbl,
            None,
            ButtonStyle::Secondary,
            false,
        ));
        self.draw_buttons(list, ts, icons, &header_btns, s);

        if self.collapsed {
            return;
        }

        render_active_call_body(
            ctx,
            ActiveCallBodyInfo {
                layout: &self.call_layout,
                snapshot,
                call,
                view_mode: self.view_mode,
                fullscreen: self.fullscreen,
                strip_collapsed: self.strip_collapsed,
                density: self.control_bar_density,
                hovered_button: self.hovered_button,
                pressed_button: self.pressed_button,
                hovered_volume_target: self.hovered_volume_target,
                active_popover_target: self.volume_popover.as_ref().map(|p| p.target),
                scale: s,
            },
        );
    }
}

fn call_tiles_for_layout(call: &ActiveCallState, me_id: Option<Uuid>) -> Vec<CallTile> {
    let mut tiles = build_call_tiles(call, me_id);
    for p in &call.participants {
        if is_visible_call_participant(p) && !tiles.contains(&CallTile::Participant(p.user_id)) {
            tiles.push(CallTile::Participant(p.user_id));
        }
    }
    tiles
}

fn srect(x: f32, y: f32, w: f32, h: f32, s: f32) -> Rect {
    snap_rect(Rect::new(x, y, w, h), s)
}

fn layout_para(
    ts: &mut TextSystem,
    text: &str,
    style: TextStyle,
    max_w: f32,
    scale: f32,
) -> Paragraph {
    let mut p = Paragraph::new(Wrap::Words);
    p.push(text, style);
    p.layout(ts, max_w.max(16.0), scale);
    p
}

pub(crate) fn draw_text(
    list: &mut DrawList,
    ts: &mut TextSystem,
    pos: (f32, f32),
    max_w: f32,
    text: &str,
    style: TextStyle,
    scale: f32,
) {
    let p = layout_para(ts, text, style, max_w, scale);
    ts.draw_paragraph(list, &p, snap_dp(pos.0, scale), snap_dp(pos.1, scale));
}

fn hit_rects(checks: &[(Rect, CallButton)], x: f32, y: f32) -> Option<CallButton> {
    checks
        .iter()
        .find_map(|&(r, btn)| rect_contains(r, x, y).then_some(btn))
}

/// Returns `true` iff `p` should be displayed in the active call grid and count.
pub fn is_visible_call_participant(p: &CallParticipantView) -> bool {
    matches!(
        p.state,
        CallParticipantState::Joined | CallParticipantState::Ringing
    )
}

/// Returns the effective local microphone gain (`0.0..=2.0`).
pub fn effective_mic_gain(snapshot: &AppStateSnapshot) -> f32 {
    snapshot.settings.mic_gain.clamp(0.0, 2.0)
}

/// Formats the group call banner title using only currently joined participants.
pub fn group_banner_label(summary: &CallSummaryDto) -> String {
    let count = crate::sidebar_voice::joined_participant_count(summary).max(1);
    format!(
        "Идёт групповой звонок · {count} {}",
        plural_participants(count)
    )
}

/// Returns the active group call summary for the currently selected chat, if any.
pub fn active_group_banner_summary(snapshot: &AppStateSnapshot) -> Option<&CallSummaryDto> {
    if snapshot.active_call.is_some() {
        return None;
    }
    let chat_id = snapshot.selected_chat_id?;
    let summary = snapshot.active_calls_by_chat.get(&chat_id)?;
    if summary.kind == CallKind::Group
        && summary.status == CallStatus::Active
        && crate::sidebar_voice::joined_participant_count(summary) > 0
    {
        Some(summary)
    } else {
        None
    }
}

fn adaptive_grid_dims(count: usize, width_dp: f32) -> (usize, usize) {
    match count {
        0 | 1 => (1, 1),
        2 => (2, 1),
        3 if width_dp >= 640.0 => (3, 1),
        3 | 4 => (2, 2),
        5..=6 => (3, 2),
        _ => (4, 2),
    }
}

pub(crate) fn slider_x_to_gain(x_dp: f32, slider: Rect) -> f32 {
    if slider.w <= 0.0 || !x_dp.is_finite() {
        return 1.0;
    }
    (((x_dp - slider.x) / slider.w).clamp(0.0, 1.0) * 200.0).round() / 100.0
}

fn plural_participants(n: usize) -> &'static str {
    let (m100, m10) = (n % 100, n % 10);
    if (11..=14).contains(&m100) {
        "участников"
    } else if m10 == 1 {
        "участник"
    } else if (2..=4).contains(&m10) {
        "участника"
    } else {
        "участников"
    }
}
