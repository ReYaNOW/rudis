//! Collapsible active call zone (adaptive webcam/avatar grid, speaking border,
//! 0–200% per-peer local volume popover, call controls), group call join banner,
//! and floating incoming DM call overlay (`01-main-chat-call.png`).

use std::collections::HashMap;

use rudis_core::traits::{UiVideoFrame, VideoSlot, VoiceMode};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, CallParticipantView, CoreCommand,
};
use rudis_draw::{DrawList, Rect, palette};
use rudis_proto::{CallKind, CallParticipantState, CallStatus, CallSummaryDto};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::call_context_menu::{
    CallContextMenuLayout, CallContextMenuState, compute_context_menu_layout,
    handle_context_menu_event, render_call_context_menu,
};
use crate::sidebar::{IconPillStyle, draw_icon_pill};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, draw_button, rect_contains, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiInputEvent, Viewport};

#[path = "call_panel_overlay.rs"]
mod overlay;

pub use overlay::VideoTexturePool;
use overlay::{
    RemoteOverrideBannerView, TileRenderInfo, VolumePopoverView, render_participant_tile,
    render_remote_override_banner, render_volume_popover,
};
pub(crate) use overlay::{call_panel_overlay_cursor, call_panel_top_cursor};

const CALL_HEADER_H: f32 = 38.0;
const OVERRIDE_BANNER_H: f32 = 28.0;
const CALL_CONTROLS_H: f32 = 46.0;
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
}

/// Shared rendering handles passed to call panel and settings video helpers.
pub struct CallRenderCtx<'a> {
    pub list: &'a mut DrawList,
    pub ts: &'a mut TextSystem,
    pub icons: &'a mut IconRasterizer,
    pub video_frames: &'a HashMap<VideoSlot, UiVideoFrame>,
    pub video_textures: &'a mut VideoTexturePool,
}

/// Active local volume popover state for a remote participant.
#[derive(Clone, Debug, PartialEq)]
pub struct VolumePopoverState {
    pub call_id: Uuid,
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
    pub remote_override_banner_rect: Option<Rect>,
    pub remote_override_reset_rect: Option<Rect>,
    pub grid_rect: Rect,
    pub tile_rects: Vec<(Uuid, Rect)>,
    pub volume_btn_rects: Vec<(Uuid, Rect)>,
    pub mute_btn_rect: Option<Rect>,
    pub deafen_btn_rect: Option<Rect>,
    pub camera_btn_rect: Option<Rect>,
    pub settings_btn_rect: Option<Rect>,
    pub leave_btn_rect: Option<Rect>,
    pub popover_rect: Option<Rect>,
    pub popover_slider_rect: Option<Rect>,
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
    ResetRemoteOverride,
    Mute,
    Deafen,
    Camera,
    Settings,
    Leave,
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
    hovered_button: Option<CallButton>,
    pressed_button: Option<CallButton>,
    hovered_volume_user: Option<Uuid>,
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

    pub fn set_collapsed(&mut self, collapsed: bool) {
        self.collapsed = collapsed;
        if collapsed {
            self.volume_popover = None;
            self.context_menu = None;
        }
    }

    pub fn open_volume_popover(&mut self, user_id: Uuid, display_name: String, anchor_rect: Rect) {
        self.context_menu = None;
        self.volume_popover = Some(VolumePopoverState {
            call_id: self.active_call_id.unwrap_or_else(Uuid::nil),
            user_id,
            display_name,
            anchor_rect,
            dragging: false,
        });
    }

    pub fn close_volume_popover(&mut self) {
        self.volume_popover = None;
    }

    pub fn open_context_menu(&mut self, user_id: Uuid, anchor_dp: (f32, f32)) {
        self.volume_popover = None;
        self.context_menu = Some(CallContextMenuState::new(
            self.active_call_id.unwrap_or_else(Uuid::nil),
            user_id,
            anchor_dp,
        ));
    }

    pub fn close_context_menu(&mut self) {
        self.context_menu = None;
    }

    pub fn has_open_overlay(&self) -> bool {
        self.volume_popover.is_some() || self.context_menu.is_some()
    }

    pub fn is_dragging_overlay(&self) -> bool {
        self.volume_popover.as_ref().is_some_and(|p| p.dragging)
            || self
                .context_menu
                .as_ref()
                .is_some_and(|m| m.dragging.is_some())
    }

    pub fn sync_from_snapshot(&mut self, snapshot: &AppStateSnapshot) {
        let Some(call) = snapshot.active_call.as_ref() else {
            self.active_call_id = None;
            self.volume_popover = None;
            self.context_menu = None;
            self.call_layout.popover_rect = None;
            self.call_layout.popover_slider_rect = None;
            self.call_layout.context_menu_layout = None;
            return;
        };
        self.active_call_id = Some(call.call_id);
        if let Some(pop) = self.volume_popover.as_ref()
            && (pop.call_id != call.call_id
                || !call
                    .participants
                    .iter()
                    .any(|p| p.user_id == pop.user_id && is_visible_call_participant(p)))
        {
            self.volume_popover = None;
            self.call_layout.popover_rect = None;
            self.call_layout.popover_slider_rect = None;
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
            let max_h = (center_h * 0.44).clamp(180.0, 380.0);
            let mut preferred: f32 = if center_w >= 800.0 { 300.0 } else { 248.0 };
            if snapshot.remote_audio_override.is_some() {
                preferred += OVERRIDE_BANNER_H + 6.0;
            }
            return preferred.min(max_h);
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

    /// Handles events for the context menu, volume popover, active call panel, or group banner.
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
                    self.hovered_volume_user = None;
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

        if self.volume_popover.is_some()
            && let Some(call) = snapshot.active_call.as_ref()
        {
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
                if self.handle_popover_event(event, snapshot, &mut actions) {
                    if matches!(event, UiInputEvent::MouseMove { .. }) {
                        self.hovered_button = None;
                        self.hovered_volume_user = None;
                    }
                    return (true, actions, outcome);
                }
            }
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

    fn handle_popover_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) -> bool {
        let me_id = snapshot.me.as_ref().map(|m| m.id);
        match event {
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } => {
                self.volume_popover = None;
                true
            }
            UiInputEvent::FocusChanged(false) => {
                if let Some(pop) = self.volume_popover.as_mut() {
                    pop.dragging = false;
                }
                false
            }
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                let dragging = self.volume_popover.as_ref().is_some_and(|p| p.dragging);
                if dragging
                    && let (Some(slider), Some(pop)) = (
                        self.call_layout.popover_slider_rect,
                        self.volume_popover.as_ref(),
                    )
                {
                    let gain = slider_x_to_gain(*x_dp, slider);
                    if me_id == Some(pop.user_id) {
                        actions.push(UiAction::Core(CoreCommand::SetMicGain(gain)));
                    } else {
                        actions.push(UiAction::Core(CoreCommand::SetPeerVolume {
                            user_id: pop.user_id,
                            gain,
                        }));
                    }
                    return true;
                }
                self.call_layout
                    .popover_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
            }
            UiInputEvent::Scroll { x_dp, y_dp, .. } => {
                self.volume_popover.as_ref().is_some_and(|p| p.dragging)
                    || self
                        .call_layout
                        .popover_rect
                        .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } => {
                let Some(pop_rect) = self.call_layout.popover_rect else {
                    return false;
                };
                if rect_contains(pop_rect, *x_dp, *y_dp) {
                    if let Some(slider) = self.call_layout.popover_slider_rect {
                        let hit = Rect::new(
                            slider.x - 6.0,
                            slider.y - 10.0,
                            slider.w + 12.0,
                            slider.h + 20.0,
                        );
                        if rect_contains(hit, *x_dp, *y_dp)
                            && let Some(pop) = self.volume_popover.as_mut()
                        {
                            pop.dragging = true;
                            let gain = slider_x_to_gain(*x_dp, slider);
                            if me_id == Some(pop.user_id) {
                                actions.push(UiAction::Core(CoreCommand::SetMicGain(gain)));
                            } else {
                                actions.push(UiAction::Core(CoreCommand::SetPeerVolume {
                                    user_id: pop.user_id,
                                    gain,
                                }));
                            }
                        }
                    }
                    return true;
                }
                self.volume_popover = None;
                true
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                x_dp,
                y_dp,
                ..
            } => {
                if let Some(pop) = self.volume_popover.as_mut()
                    && pop.dragging
                {
                    pop.dragging = false;
                    return true;
                }
                self.call_layout
                    .popover_rect
                    .is_some_and(|r| rect_contains(r, *x_dp, *y_dp))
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
            self.hovered_volume_user = if rect_contains(top_rect, *x_dp, *y_dp) {
                self.call_layout
                    .volume_btn_rects
                    .iter()
                    .find(|(_, r)| rect_contains(*r, *x_dp, *y_dp))
                    .map(|(uid, _)| *uid)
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
            for (uid, rect) in &self.call_layout.volume_btn_rects {
                if rect_contains(*rect, *x_dp, *y_dp) {
                    let name = call
                        .participants
                        .iter()
                        .find(|p| p.user_id == *uid && is_visible_call_participant(p))
                        .map(|p| p.display_name.clone())
                        .unwrap_or_else(|| "Участник".to_string());
                    if self
                        .volume_popover
                        .as_ref()
                        .is_some_and(|p| p.call_id == call.call_id && p.user_id == *uid)
                    {
                        self.volume_popover = None;
                    } else {
                        self.active_call_id = Some(call.call_id);
                        self.open_volume_popover(*uid, name, *rect);
                    }
                    return true;
                }
            }
        }
        let (consumed, clicked) =
            self.track_buttons(event, top_rect, |s, x, y| s.hit_call_button(x, y), |_| true);
        let no_camera = snapshot.cameras.is_empty();
        if let Some(btn) = clicked {
            match btn {
                CallButton::Collapse => self.set_collapsed(!self.collapsed),
                CallButton::ResetRemoteOverride => {
                    actions.push(UiAction::Core(CoreCommand::ClearRemoteAudioOverride));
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
                CallButton::Settings => *outcome = CallPanelOutcome::OpenAudioSettings,
                CallButton::Leave => {
                    self.volume_popover = None;
                    self.context_menu = None;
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
            self.render_group_banner(ctx.list, ctx.ts, ctx.icons, snapshot, summary, s);
        }
    }

    /// Renders floating call overlays (volume popover, participant context menu, and incoming DM card).
    pub fn render_overlays(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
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
            && let Some(p) = call
                .participants
                .iter()
                .find(|p| p.user_id == pop.user_id && is_visible_call_participant(p))
        {
            let is_self = snapshot.me.as_ref().is_some_and(|m| m.id == pop.user_id);
            let gain = if is_self {
                effective_mic_gain(snapshot)
            } else {
                p.local_volume.clamp(0.0, 2.0)
            };
            render_volume_popover(
                list,
                ts,
                VolumePopoverView {
                    pop_rect,
                    slider_rect,
                    display_name: &pop.display_name,
                    is_self,
                    gain,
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
            render_call_context_menu(list, ts, menu, menu_layout, snapshot, participant, s);
        }

        if let Some(incoming) = snapshot.incoming_call.as_ref() {
            self.compute_incoming_layout(viewport);
            self.render_incoming_overlay(list, ts, icons, snapshot, incoming, s);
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
        let no_camera = snapshot.cameras.is_empty();
        let snapped = snap_rect(rect, s);
        let mut layout = CallPanelLayout {
            panel_rect: snapped,
            collapse_btn_rect: srect(snapped.right() - 126.0, snapped.y + 6.0, 112.0, 26.0, s),
            ..CallPanelLayout::default()
        };

        let visible: Vec<&CallParticipantView> = call
            .participants
            .iter()
            .filter(|p| is_visible_call_participant(p))
            .collect();

        if !self.collapsed {
            let grid_y = if snapshot.remote_audio_override.is_some() {
                let banner_rect = srect(
                    snapped.x + 14.0,
                    snapped.y + CALL_HEADER_H + 2.0,
                    (snapped.w - 28.0).max(120.0),
                    OVERRIDE_BANNER_H,
                    s,
                );
                let reset_w = 100.0;
                let reset_rect = srect(
                    banner_rect.right() - (reset_w + 6.0),
                    banner_rect.y + 3.0,
                    reset_w,
                    22.0,
                    s,
                );
                layout.remote_override_banner_rect = Some(banner_rect);
                layout.remote_override_reset_rect = Some(reset_rect);
                banner_rect.bottom() + 6.0
            } else {
                snapped.y + CALL_HEADER_H + 4.0
            };
            let grid_h = (snapped.bottom() - CALL_CONTROLS_H - 4.0 - grid_y).max(72.0);
            let grid_rect = srect(
                snapped.x + 14.0,
                grid_y,
                (snapped.w - 28.0).max(120.0),
                grid_h,
                s,
            );
            layout.grid_rect = grid_rect;

            let (cols, rows) = adaptive_grid_dims(visible.len().max(1), grid_rect.w);
            let gap = 10.0;
            let tile_w =
                ((grid_rect.w - gap * (cols.saturating_sub(1) as f32)) / cols as f32).max(100.0);
            let tile_h =
                ((grid_rect.h - gap * (rows.saturating_sub(1) as f32)) / rows as f32).max(72.0);

            for (idx, p) in visible.iter().enumerate() {
                let (col, row) = (idx % cols, idx / cols);
                if row >= rows {
                    break;
                }
                let tx = grid_rect.x + col as f32 * (tile_w + gap);
                let ty = grid_rect.y + row as f32 * (tile_h + gap);
                let tile = srect(tx, ty, tile_w, tile_h, s);
                layout.tile_rects.push((p.user_id, tile));
                let vol_r = srect(tile.right() - 76.0, tile.bottom() - 32.0, 68.0, 24.0, s);
                layout.volume_btn_rects.push((p.user_id, vol_r));
            }

            let ctrl_y = snapped.bottom() - CALL_CONTROLS_H + 6.0;
            let (btn_h, gap_b) = (34.0, 8.0);
            let cam_w = if no_camera && !call.camera_on {
                134.0
            } else {
                112.0
            };
            let widths = [124.0, 92.0, cam_w, 36.0, 100.0];
            let total_w: f32 = widths.iter().sum::<f32>() + gap_b * 4.0;
            let mut x = snap_dp(snapped.x + ((snapped.w - total_w) * 0.5).max(12.0), s);
            let slots = [
                &mut layout.mute_btn_rect,
                &mut layout.deafen_btn_rect,
                &mut layout.camera_btn_rect,
                &mut layout.settings_btn_rect,
                &mut layout.leave_btn_rect,
            ];
            for (slot, w) in slots.into_iter().zip(widths) {
                *slot = Some(srect(x, ctrl_y, w, btn_h, s));
                x += w + gap_b;
            }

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
                self.call_layout.remote_override_reset_rect,
                CallButton::ResetRemoteOverride,
            ),
            (self.call_layout.mute_btn_rect, CallButton::Mute),
            (self.call_layout.deafen_btn_rect, CallButton::Deafen),
            (self.call_layout.camera_btn_rect, CallButton::Camera),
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
        if snapshot.livekit_degraded {
            header_p.push(
                "   LiveKit: ограничен (degraded)",
                TextStyle::sans_bold(12.0, palette::WARNING),
            );
        }
        if self.collapsed && snapshot.remote_audio_override.is_some() {
            header_p.push(
                "   · микрофон админа",
                TextStyle::sans_bold(12.0, palette::WARNING),
            );
        }
        header_p.layout(
            ts,
            (self.call_layout.collapse_btn_rect.x - rect.x - 24.0).max(80.0),
            s,
        );
        let hy = snap_dp(
            rect.y + ((CALL_HEADER_H - header_p.height_dp()) * 0.5).max(4.0),
            s,
        );
        ts.draw_paragraph(list, &header_p, snap_dp(rect.x + 14.0, s), hy);

        let collapse_lbl = if self.collapsed {
            "Развернуть"
        } else {
            "Свернуть"
        };
        self.draw_buttons(
            list,
            ts,
            icons,
            &[(
                self.call_layout.collapse_btn_rect,
                CallButton::Collapse,
                collapse_lbl,
                None,
                ButtonStyle::Secondary,
                false,
            )],
            s,
        );

        if self.collapsed {
            return;
        }

        if let (Some(ov), Some(banner_rect), Some(reset_rect)) = (
            snapshot.remote_audio_override.as_ref(),
            self.call_layout.remote_override_banner_rect,
            self.call_layout.remote_override_reset_rect,
        ) {
            render_remote_override_banner(
                list,
                ts,
                icons,
                RemoteOverrideBannerView {
                    banner_rect,
                    reset_rect,
                    override_view: ov,
                    hovered: self.hovered_button == Some(CallButton::ResetRemoteOverride),
                    pressed: self.pressed_button == Some(CallButton::ResetRemoteOverride),
                    scale: s,
                },
            );
        }

        let me_id = snapshot.me.as_ref().map(|m| m.id);
        let self_mic_gain = effective_mic_gain(snapshot);
        let voice_tag = match snapshot.settings.voice_mode {
            VoiceMode::Vad { .. } => "VAD",
            VoiceMode::PushToTalk { active: true } => "PTT · в эфире",
            VoiceMode::PushToTalk { active: false } => "PTT",
        };
        for (idx, (uid, tile)) in self.call_layout.tile_rects.iter().enumerate() {
            let Some(p) = call
                .participants
                .iter()
                .find(|p| p.user_id == *uid && is_visible_call_participant(p))
            else {
                continue;
            };
            let is_self = me_id == Some(p.user_id);
            let slot = if is_self {
                VideoSlot::LocalPreview
            } else {
                VideoSlot::Remote(p.user_id)
            };
            let vol_hovered = self.hovered_volume_user == Some(p.user_id)
                || self
                    .volume_popover
                    .as_ref()
                    .is_some_and(|pop| pop.user_id == p.user_id);
            let info = TileRenderInfo {
                tile: *tile,
                participant: p,
                is_self,
                effective_mic_gain: self_mic_gain,
                voice_tag,
                frame: ctx.video_frames.get(&slot),
                vol_rect: self.call_layout.volume_btn_rects.get(idx).map(|(_, r)| *r),
                vol_hovered,
                scale: s,
            };
            render_participant_tile(list, ts, icons, ctx.video_textures, info);
        }

        let no_camera = snapshot.cameras.is_empty();
        let toggle_style = |active, on_style| {
            if active {
                on_style
            } else {
                ButtonStyle::Secondary
            }
        };
        let controls = [
            (
                self.call_layout.mute_btn_rect,
                CallButton::Mute,
                "Микрофон",
                if call.muted { Icon::MicOff } else { Icon::Mic },
                toggle_style(call.muted, ButtonStyle::Danger),
                false,
            ),
            (
                self.call_layout.deafen_btn_rect,
                CallButton::Deafen,
                "Звук",
                if call.deafened {
                    Icon::HeadphonesOff
                } else {
                    Icon::Headphones
                },
                toggle_style(call.deafened, ButtonStyle::Danger),
                false,
            ),
            (
                self.call_layout.camera_btn_rect,
                CallButton::Camera,
                if no_camera && !call.camera_on {
                    "Нет камеры"
                } else {
                    "Камера"
                },
                if call.camera_on {
                    Icon::Video
                } else {
                    Icon::VideoOff
                },
                toggle_style(call.camera_on, ButtonStyle::Primary),
                no_camera && !call.camera_on,
            ),
            (
                self.call_layout.leave_btn_rect,
                CallButton::Leave,
                "Выйти",
                Icon::PhoneOff,
                ButtonStyle::Danger,
                false,
            ),
        ];
        for (rect_opt, id, label, icon, style, disabled) in controls {
            if let Some(r) = rect_opt {
                self.draw_buttons(
                    list,
                    ts,
                    icons,
                    &[(r, id, label, Some(icon), style, disabled)],
                    s,
                );
            }
        }
        if let Some(r) = self.call_layout.settings_btn_rect {
            let style = IconPillStyle {
                hovered: self.hovered_button == Some(CallButton::Settings),
                pressed: self.pressed_button == Some(CallButton::Settings),
                color: palette::TEXT_SECONDARY,
            };
            draw_icon_pill(list, ts, icons, r, Icon::Settings, style);
        }
    }

    fn render_group_banner(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        summary: &CallSummaryDto,
        scale: f32,
    ) {
        let s = safe_scale(scale);
        let rect = self.banner_layout.banner_rect;
        list.rect(rect, palette::SURFACE);
        list.rect(
            snap_rect(Rect::new(rect.x, rect.bottom() - 1.0, rect.w, 1.0), s),
            palette::BORDER,
        );

        let dot = snap_rect(
            Rect::new(rect.x + 16.0, rect.y + (rect.h - 10.0) * 0.5, 10.0, 10.0),
            s,
        );
        list.rounded_rect(dot, [5.0; 4], palette::SUCCESS);

        let label = group_banner_label(summary);
        let tx = snap_dp(dot.right() + 10.0, s);
        let text_w = (self.banner_layout.join_audio_rect.x - 10.0 - tx).max(0.0);
        if text_w >= 8.0 {
            let mut p = Paragraph::new(Wrap::Words);
            p.push(&label, TextStyle::sans_bold(13.5, palette::TEXT).ellipsis());
            if snapshot.livekit_degraded {
                p.push(
                    " · LiveKit ограничен",
                    TextStyle::sans(12.5, palette::WARNING).ellipsis(),
                );
            }
            p.layout(ts, text_w, s);
            ts.draw_paragraph(
                list,
                &p,
                tx,
                snap_dp(rect.y + ((rect.h - p.height_dp()) * 0.5).max(4.0), s),
            );
        }

        self.draw_buttons(
            list,
            ts,
            icons,
            &[
                (
                    self.banner_layout.join_audio_rect,
                    CallButton::BannerJoinAudio,
                    "Присоединиться",
                    Some(Icon::Phone),
                    ButtonStyle::Success,
                    snapshot.livekit_degraded,
                ),
                (
                    self.banner_layout.join_video_rect,
                    CallButton::BannerJoinVideo,
                    "С камерой",
                    Some(Icon::Video),
                    ButtonStyle::Secondary,
                    snapshot.livekit_degraded || snapshot.cameras.is_empty(),
                ),
            ],
            s,
        );
    }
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

/// Returns the effective local microphone gain (`0.0..=2.0`), accounting for an active admin override.
pub fn effective_mic_gain(snapshot: &AppStateSnapshot) -> f32 {
    snapshot
        .remote_audio_override
        .as_ref()
        .and_then(|ov| ov.mic_gain)
        .unwrap_or(snapshot.settings.mic_gain)
        .clamp(0.0, 2.0)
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
