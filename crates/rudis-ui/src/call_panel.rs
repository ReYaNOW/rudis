//! Collapsible active call zone (adaptive webcam/avatar grid, speaking border,
//! 0–200% per-peer local volume popover, call controls), group call join banner,
//! and floating incoming DM call overlay (`01-main-chat-call.png`).

use std::collections::HashMap;

use rudis_core::traits::{UiVideoFrame, VideoSlot, VoiceMode};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, CallParticipantView, CoreCommand, IncomingCallState,
};
use rudis_draw::{Color, DrawList, Rect, TextureId, palette};
use rudis_proto::CallSummaryDto;
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::sidebar::{IconPillStyle, draw_avatar, draw_icon_pill};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, draw_button, draw_card, draw_card_with_fill, rect_contains,
    round_px, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiInputEvent, Viewport};

const CALL_VIDEO_TEX_BASE: u32 = 0x5000_0000;
const CALL_HEADER_H: f32 = 38.0;
const CALL_CONTROLS_H: f32 = 46.0;
const GROUP_BANNER_H: f32 = 48.0;
const INCOMING_CARD_W: f32 = 332.0;
const INCOMING_CARD_H: f32 = 114.0;
const POPOVER_W: f32 = 248.0;
const POPOVER_H: f32 = 88.0;

/// Side-effect outcome emitted by [`CallPanelState`] for [`crate::UiApp`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallPanelOutcome {
    None,
    OpenAudioSettings,
}

/// Reusable GPU texture pool for call video slots (zero per-frame allocations).
#[derive(Clone, Debug)]
pub struct VideoTexturePool {
    next_tex_id: u32,
    entries: HashMap<VideoSlot, (TextureId, u64)>,
}

impl Default for VideoTexturePool {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoTexturePool {
    pub fn new() -> Self {
        Self {
            next_tex_id: CALL_VIDEO_TEX_BASE,
            entries: HashMap::new(),
        }
    }

    /// Returns the stable [`TextureId`] for `frame.slot`, uploading pixels only
    /// when `frame.version` changes.
    pub fn bind_frame(&mut self, list: &mut DrawList, frame: &UiVideoFrame) -> TextureId {
        if let Some((tex_id, uploaded_ver)) = self.entries.get_mut(&frame.slot) {
            if *uploaded_ver != frame.version {
                list.upload_texture(*tex_id, frame.width, frame.height, &frame.premul_rgba);
                *uploaded_ver = frame.version;
            }
            return *tex_id;
        }
        let tex_id = TextureId(self.next_tex_id);
        self.next_tex_id = self.next_tex_id.saturating_add(1);
        list.upload_texture(tex_id, frame.width, frame.height, &frame.premul_rgba);
        self.entries.insert(frame.slot, (tex_id, frame.version));
        tex_id
    }

    /// Returns the assigned [`TextureId`] for `slot`, if any.
    pub fn texture_id(&self, slot: VideoSlot) -> Option<TextureId> {
        self.entries.get(&slot).map(|(tid, _)| *tid)
    }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallButton {
    Collapse,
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

/// Local UI state for the call panel, group call banner, and incoming DM overlay.
#[derive(Clone, Debug, Default)]
pub struct CallPanelState {
    pub collapsed: bool,
    pub volume_popover: Option<VolumePopoverState>,
    hovered_button: Option<CallButton>,
    pressed_button: Option<CallButton>,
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
        }
    }

    pub fn open_volume_popover(&mut self, user_id: Uuid, display_name: String, anchor_rect: Rect) {
        self.volume_popover = Some(VolumePopoverState {
            user_id,
            display_name,
            anchor_rect,
            dragging: false,
        });
    }

    pub fn close_volume_popover(&mut self) {
        self.volume_popover = None;
    }

    pub fn sync_from_snapshot(&mut self, snapshot: &AppStateSnapshot) {
        let Some(call) = snapshot.active_call.as_ref() else {
            self.volume_popover = None;
            return;
        };
        if let Some(pop) = self.volume_popover.as_ref()
            && !call.participants.iter().any(|p| p.user_id == pop.user_id)
        {
            self.volume_popover = None;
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
            let max_h = (center_h * 0.44).clamp(180.0, 360.0);
            let preferred: f32 = if center_w >= 800.0 { 300.0 } else { 248.0 };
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
        let mut actions = Vec::new();
        let no_camera = snapshot.cameras.is_empty();

        match event {
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                if rect_contains(self.incoming_layout.card_rect, *x_dp, *y_dp) {
                    self.hovered_button = self.hit_incoming_button(*x_dp, *y_dp);
                    return (true, actions);
                }
                if matches!(
                    self.hovered_button,
                    Some(
                        CallButton::IncomingAcceptAudio
                            | CallButton::IncomingAcceptVideo
                            | CallButton::IncomingDecline
                    )
                ) {
                    self.hovered_button = None;
                }
                (false, actions)
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } => {
                if !rect_contains(self.incoming_layout.card_rect, *x_dp, *y_dp) {
                    return (false, actions);
                }
                self.pressed_button = self.hit_incoming_button(*x_dp, *y_dp);
                (true, actions)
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
                        CallButton::IncomingAcceptAudio
                            | CallButton::IncomingAcceptVideo
                            | CallButton::IncomingDecline
                    )
                ) {
                    self.pressed_button = None;
                    if let Some(hit) = self.hit_incoming_button(*x_dp, *y_dp)
                        && Some(hit) == was
                    {
                        match hit {
                            CallButton::IncomingAcceptAudio if !snapshot.livekit_degraded => {
                                actions.push(UiAction::Core(CoreCommand::AcceptCall {
                                    call_id: incoming.call_id,
                                    with_video: false,
                                }));
                            }
                            CallButton::IncomingAcceptVideo
                                if !snapshot.livekit_degraded && !no_camera =>
                            {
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
                    return (true, actions);
                }
                (
                    rect_contains(self.incoming_layout.card_rect, *x_dp, *y_dp),
                    actions,
                )
            }
            _ => (false, actions),
        }
    }

    /// Handles events for the volume popover, active call panel, or group banner.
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

        if self.volume_popover.is_some()
            && let Some(call) = snapshot.active_call.as_ref()
        {
            self.compute_call_layout(call, top_rect, viewport);
            if self.handle_popover_event(event, &mut actions) {
                return (true, actions, outcome);
            }
        }

        if top_rect.h <= 0.0 {
            return (false, actions, outcome);
        }

        if let Some(call) = snapshot.active_call.as_ref() {
            self.compute_call_layout(call, top_rect, viewport);
            let consumed = self.handle_active_call_event(
                event,
                snapshot,
                call,
                top_rect,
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

    fn handle_popover_event(&mut self, event: &UiInputEvent, actions: &mut Vec<UiAction>) -> bool {
        match event {
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } => {
                self.volume_popover = None;
                true
            }
            UiInputEvent::MouseMove { x_dp, .. } => {
                let dragging = self.volume_popover.as_ref().is_some_and(|p| p.dragging);
                if dragging
                    && let (Some(slider), Some(pop)) = (
                        self.call_layout.popover_slider_rect,
                        self.volume_popover.as_ref(),
                    )
                {
                    actions.push(UiAction::Core(CoreCommand::SetPeerVolume {
                        user_id: pop.user_id,
                        gain: slider_x_to_gain(*x_dp, slider),
                    }));
                    return true;
                }
                false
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
                            actions.push(UiAction::Core(CoreCommand::SetPeerVolume {
                                user_id: pop.user_id,
                                gain: slider_x_to_gain(*x_dp, slider),
                            }));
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
                ..
            } => {
                if let Some(pop) = self.volume_popover.as_mut()
                    && pop.dragging
                {
                    pop.dragging = false;
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    fn handle_active_call_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        call: &ActiveCallState,
        top_rect: Rect,
        actions: &mut Vec<UiAction>,
        outcome: &mut CallPanelOutcome,
    ) -> bool {
        let no_camera = snapshot.cameras.is_empty();
        match event {
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                if rect_contains(top_rect, *x_dp, *y_dp) {
                    self.hovered_button = self.hit_call_button(*x_dp, *y_dp);
                    true
                } else {
                    self.hovered_button = None;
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
                if !rect_contains(top_rect, *x_dp, *y_dp) {
                    return false;
                }
                for (uid, rect) in &self.call_layout.volume_btn_rects {
                    if rect_contains(*rect, *x_dp, *y_dp) {
                        let name = call
                            .participants
                            .iter()
                            .find(|p| p.user_id == *uid)
                            .map(|p| p.display_name.clone())
                            .unwrap_or_else(|| "Участник".to_string());
                        if self
                            .volume_popover
                            .as_ref()
                            .is_some_and(|p| p.user_id == *uid)
                        {
                            self.volume_popover = None;
                        } else {
                            self.open_volume_popover(*uid, name, *rect);
                        }
                        return true;
                    }
                }
                self.pressed_button = self.hit_call_button(*x_dp, *y_dp);
                true
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                x_dp,
                y_dp,
                ..
            } => {
                let was = self.pressed_button.take();
                if let Some(btn) = was
                    && self.hit_call_button(*x_dp, *y_dp) == Some(btn)
                {
                    match btn {
                        CallButton::Collapse => self.set_collapsed(!self.collapsed),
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
                            actions.push(UiAction::Core(CoreCommand::LeaveCall));
                        }
                        _ => {}
                    }
                    return true;
                }
                rect_contains(top_rect, *x_dp, *y_dp)
            }
            _ => false,
        }
    }

    fn handle_banner_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        summary: &CallSummaryDto,
        top_rect: Rect,
        actions: &mut Vec<UiAction>,
    ) -> bool {
        let no_camera = snapshot.cameras.is_empty();
        match event {
            UiInputEvent::MouseMove { x_dp, y_dp } => {
                if rect_contains(top_rect, *x_dp, *y_dp) {
                    self.hovered_button = self.hit_banner_button(*x_dp, *y_dp);
                    true
                } else {
                    self.hovered_button = None;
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
                if !rect_contains(top_rect, *x_dp, *y_dp) {
                    return false;
                }
                self.pressed_button = self.hit_banner_button(*x_dp, *y_dp);
                true
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                x_dp,
                y_dp,
                ..
            } => {
                let was = self.pressed_button.take();
                if let Some(btn) = was
                    && self.hit_banner_button(*x_dp, *y_dp) == Some(btn)
                {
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
                    return true;
                }
                rect_contains(top_rect, *x_dp, *y_dp)
            }
            _ => false,
        }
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
            self.compute_call_layout(call, top_rect, viewport);
            self.render_active_call(ctx, snapshot, call, s);
        } else if let Some(summary) = active_group_banner_summary(snapshot) {
            self.compute_banner_layout(top_rect, s);
            self.render_group_banner(ctx.list, ctx.ts, ctx.icons, snapshot, summary, s);
        }
    }

    /// Renders floating call overlays (volume popover and incoming DM card).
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
            && let (Some(pop_rect), Some(slider_rect)) = (
                self.call_layout.popover_rect,
                self.call_layout.popover_slider_rect,
            )
        {
            let gain = call
                .participants
                .iter()
                .find(|p| p.user_id == pop.user_id)
                .map(|p| p.local_volume)
                .unwrap_or(1.0)
                .clamp(0.0, 2.0);
            render_volume_popover(list, ts, pop_rect, slider_rect, &pop.display_name, gain, s);
        }

        if let Some(incoming) = snapshot.incoming_call.as_ref() {
            self.compute_incoming_layout(viewport);
            self.render_incoming_overlay(list, ts, icons, snapshot, incoming, s);
        }
    }

    fn compute_call_layout(&mut self, call: &ActiveCallState, rect: Rect, viewport: Viewport) {
        let s = safe_scale(viewport.scale);
        let snapped = snap_rect(rect, s);
        let mut layout = CallPanelLayout {
            panel_rect: snapped,
            collapse_btn_rect: snap_rect(
                Rect::new(snapped.right() - 110.0, snapped.y + 6.0, 96.0, 26.0),
                s,
            ),
            ..CallPanelLayout::default()
        };

        if !self.collapsed {
            let grid_y = snapped.y + CALL_HEADER_H + 4.0;
            let grid_h = (snapped.h - CALL_HEADER_H - CALL_CONTROLS_H - 8.0).max(80.0);
            let grid_rect = snap_rect(
                Rect::new(
                    snapped.x + 14.0,
                    grid_y,
                    (snapped.w - 28.0).max(120.0),
                    grid_h,
                ),
                s,
            );
            layout.grid_rect = grid_rect;

            let (cols, rows) = adaptive_grid_dims(call.participants.len().max(1), grid_rect.w);
            let gap = 10.0;
            let tile_w =
                ((grid_rect.w - gap * (cols.saturating_sub(1) as f32)) / cols as f32).max(100.0);
            let tile_h =
                ((grid_rect.h - gap * (rows.saturating_sub(1) as f32)) / rows as f32).max(72.0);

            for (idx, p) in call.participants.iter().enumerate() {
                let (col, row) = (idx % cols, idx / cols);
                if row >= rows {
                    break;
                }
                let tile = snap_rect(
                    Rect::new(
                        grid_rect.x + col as f32 * (tile_w + gap),
                        grid_rect.y + row as f32 * (tile_h + gap),
                        tile_w,
                        tile_h,
                    ),
                    s,
                );
                layout.tile_rects.push((p.user_id, tile));
                let vol_r = snap_rect(
                    Rect::new(tile.right() - 76.0, tile.bottom() - 32.0, 68.0, 24.0),
                    s,
                );
                layout.volume_btn_rects.push((p.user_id, vol_r));
            }

            let ctrl_y = snapped.bottom() - CALL_CONTROLS_H + 6.0;
            let (btn_h, gap_b) = (34.0, 8.0);
            let widths = [112.0, 88.0, 104.0, 36.0, 94.0];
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
                *slot = Some(snap_rect(Rect::new(x, ctrl_y, w, btn_h), s));
                x += w + gap_b;
            }

            if let Some(pop) = self.volume_popover.as_ref() {
                let (vw, vh) = (viewport.width_dp(), viewport.height_dp());
                let px = (pop.anchor_rect.right() - POPOVER_W)
                    .clamp(12.0, (vw - POPOVER_W - 12.0).max(12.0));
                let py = (pop.anchor_rect.y - POPOVER_H - 8.0)
                    .clamp(12.0, (vh - POPOVER_H - 12.0).max(12.0));
                let pop_rect = snap_rect(Rect::new(px, py, POPOVER_W, POPOVER_H), s);
                layout.popover_rect = Some(pop_rect);
                layout.popover_slider_rect = Some(snap_rect(
                    Rect::new(pop_rect.x + 14.0, pop_rect.y + 42.0, pop_rect.w - 28.0, 8.0),
                    s,
                ));
            }
        }
        self.call_layout = layout;
    }

    fn compute_banner_layout(&mut self, rect: Rect, scale: f32) {
        let s = safe_scale(scale);
        let snapped = snap_rect(rect, s);
        let btn_y = snapped.y + (snapped.h - 30.0) * 0.5;
        let join_cam = snap_rect(Rect::new(snapped.right() - 124.0, btn_y, 110.0, 30.0), s);
        let join_audio = snap_rect(Rect::new(join_cam.x - 146.0, btn_y, 138.0, 30.0), s);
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
        let card = snap_rect(
            Rect::new(
                (vw - card_w - 20.0).max(12.0),
                (vh - INCOMING_CARD_H - 20.0).max(12.0),
                card_w,
                INCOMING_CARD_H,
            ),
            s,
        );
        let btn_y = card.bottom() - 48.0;
        let accept_w = (card.w - 28.0 - 40.0 - 118.0 - 16.0).max(86.0);
        let accept_audio = snap_rect(Rect::new(card.x + 14.0, btn_y, accept_w, 34.0), s);
        let accept_video = snap_rect(Rect::new(accept_audio.right() + 8.0, btn_y, 118.0, 34.0), s);
        let decline = snap_rect(Rect::new(accept_video.right() + 8.0, btn_y, 40.0, 34.0), s);
        self.incoming_layout = IncomingCallLayout {
            card_rect: card,
            accept_audio_rect: accept_audio,
            accept_video_rect: accept_video,
            decline_rect: decline,
        };
    }

    fn btn_state(&self, btn: CallButton, disabled: bool) -> ButtonState {
        ButtonState {
            hovered: self.hovered_button == Some(btn),
            pressed: self.pressed_button == Some(btn),
            disabled,
        }
    }

    fn hit_call_button(&self, x: f32, y: f32) -> Option<CallButton> {
        let checks = [
            (
                Some(self.call_layout.collapse_btn_rect),
                CallButton::Collapse,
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

    fn hit_banner_button(&self, x: f32, y: f32) -> Option<CallButton> {
        if rect_contains(self.banner_layout.join_audio_rect, x, y) {
            Some(CallButton::BannerJoinAudio)
        } else if rect_contains(self.banner_layout.join_video_rect, x, y) {
            Some(CallButton::BannerJoinVideo)
        } else {
            None
        }
    }

    fn hit_incoming_button(&self, x: f32, y: f32) -> Option<CallButton> {
        if rect_contains(self.incoming_layout.accept_audio_rect, x, y) {
            Some(CallButton::IncomingAcceptAudio)
        } else if rect_contains(self.incoming_layout.accept_video_rect, x, y) {
            Some(CallButton::IncomingAcceptVideo)
        } else if rect_contains(self.incoming_layout.decline_rect, x, y) {
            Some(CallButton::IncomingDecline)
        } else {
            None
        }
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

        let count = call.participants.len();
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

        draw_button(
            list,
            ts,
            icons,
            self.call_layout.collapse_btn_rect,
            Button {
                label: if self.collapsed {
                    "Развернуть"
                } else {
                    "Свернуть"
                },
                icon: None,
                style: ButtonStyle::Secondary,
                state: self.btn_state(CallButton::Collapse, false),
            },
            s,
        );

        if self.collapsed {
            return;
        }

        let me_id = snapshot.me.as_ref().map(|m| m.id);
        let voice_tag = match snapshot.settings.voice_mode {
            VoiceMode::Vad { .. } => "VAD",
            VoiceMode::PushToTalk { active: true } => "PTT · в эфире",
            VoiceMode::PushToTalk { active: false } => "PTT",
        };
        for (idx, (uid, tile)) in self.call_layout.tile_rects.iter().enumerate() {
            let Some(p) = call.participants.iter().find(|p| p.user_id == *uid) else {
                continue;
            };
            let is_self = me_id == Some(p.user_id);
            let slot = if is_self {
                VideoSlot::LocalPreview
            } else {
                VideoSlot::Remote(p.user_id)
            };
            let info = TileRenderInfo {
                tile: *tile,
                participant: p,
                is_self,
                voice_tag,
                frame: ctx.video_frames.get(&slot),
                vol_rect: self.call_layout.volume_btn_rects.get(idx).map(|(_, r)| *r),
                scale: s,
            };
            render_participant_tile(list, ts, icons, ctx.video_textures, info);
        }

        let no_camera = snapshot.cameras.is_empty();
        if let Some(r) = self.call_layout.mute_btn_rect {
            let btn = Button {
                label: "Микрофон",
                icon: Some(if call.muted { Icon::MicOff } else { Icon::Mic }),
                style: if call.muted {
                    ButtonStyle::Danger
                } else {
                    ButtonStyle::Secondary
                },
                state: self.btn_state(CallButton::Mute, false),
            };
            draw_button(list, ts, icons, r, btn, s);
        }
        if let Some(r) = self.call_layout.deafen_btn_rect {
            let btn = Button {
                label: "Звук",
                icon: Some(if call.deafened {
                    Icon::HeadphonesOff
                } else {
                    Icon::Headphones
                }),
                style: if call.deafened {
                    ButtonStyle::Danger
                } else {
                    ButtonStyle::Secondary
                },
                state: self.btn_state(CallButton::Deafen, false),
            };
            draw_button(list, ts, icons, r, btn, s);
        }
        if let Some(r) = self.call_layout.camera_btn_rect {
            let btn = Button {
                label: if no_camera && !call.camera_on {
                    "Нет камеры"
                } else {
                    "Камера"
                },
                icon: Some(if call.camera_on {
                    Icon::Video
                } else {
                    Icon::VideoOff
                }),
                style: if call.camera_on {
                    ButtonStyle::Primary
                } else {
                    ButtonStyle::Secondary
                },
                state: self.btn_state(CallButton::Camera, no_camera && !call.camera_on),
            };
            draw_button(list, ts, icons, r, btn, s);
        }
        if let Some(r) = self.call_layout.settings_btn_rect {
            draw_icon_pill(
                list,
                ts,
                icons,
                r,
                Icon::Settings,
                IconPillStyle {
                    hovered: self.hovered_button == Some(CallButton::Settings),
                    pressed: self.pressed_button == Some(CallButton::Settings),
                    color: palette::TEXT_SECONDARY,
                },
            );
        }
        if let Some(r) = self.call_layout.leave_btn_rect {
            let btn = Button {
                label: "Выйти",
                icon: Some(Icon::PhoneOff),
                style: ButtonStyle::Danger,
                state: self.btn_state(CallButton::Leave, false),
            };
            draw_button(list, ts, icons, r, btn, s);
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

        let count = summary.participants.len().max(1);
        let mut p = Paragraph::new(Wrap::Words);
        p.push(
            &format!(
                "Идёт групповой звонок · {count} {}",
                plural_participants(count)
            ),
            TextStyle::sans_bold(13.5, palette::TEXT),
        );
        if snapshot.livekit_degraded {
            p.push(
                " · LiveKit ограничен",
                TextStyle::sans(12.5, palette::WARNING),
            );
        }
        let tx = snap_dp(dot.right() + 10.0, s);
        p.layout(
            ts,
            (self.banner_layout.join_audio_rect.x - tx - 12.0).max(80.0),
            s,
        );
        ts.draw_paragraph(
            list,
            &p,
            tx,
            snap_dp(rect.y + ((rect.h - p.height_dp()) * 0.5).max(4.0), s),
        );

        draw_button(
            list,
            ts,
            icons,
            self.banner_layout.join_audio_rect,
            Button {
                label: "Присоединиться",
                icon: Some(Icon::Phone),
                style: ButtonStyle::Success,
                state: self.btn_state(CallButton::BannerJoinAudio, snapshot.livekit_degraded),
            },
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            self.banner_layout.join_video_rect,
            Button {
                label: "С камерой",
                icon: Some(Icon::Video),
                style: ButtonStyle::Secondary,
                state: self.btn_state(
                    CallButton::BannerJoinVideo,
                    snapshot.livekit_degraded || snapshot.cameras.is_empty(),
                ),
            },
            s,
        );
    }

    fn render_incoming_overlay(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        incoming: &IncomingCallState,
        scale: f32,
    ) {
        let s = safe_scale(scale);
        let card = self.incoming_layout.card_rect;
        draw_card(list, card, 12.0, s);

        let av = snap_rect(Rect::new(card.x + 14.0, card.y + 14.0, 38.0, 38.0), s);
        draw_avatar(
            list,
            ts,
            av,
            &incoming.caller_name,
            incoming.caller_id,
            true,
            s,
        );

        let tx = snap_dp(av.right() + 12.0, s);
        let tw = (card.right() - 14.0 - tx).max(80.0);
        draw_text(
            list,
            ts,
            (tx, snap_dp(card.y + 14.0, s)),
            tw,
            &format!("Входящий звонок · {}", incoming.caller_name),
            TextStyle::sans_bold(13.5, palette::TEXT).ellipsis(),
            s,
        );
        let (sub_text, sub_col) = if snapshot.livekit_degraded {
            ("LiveKit недоступен", palette::WARNING)
        } else if incoming.with_video {
            ("Личный видеозвонок", palette::TEXT_SECONDARY)
        } else {
            ("Личный звонок", palette::TEXT_SECONDARY)
        };
        draw_text(
            list,
            ts,
            (tx, snap_dp(card.y + 34.0, s)),
            tw,
            sub_text,
            TextStyle::sans(12.0, sub_col),
            s,
        );

        draw_button(
            list,
            ts,
            icons,
            self.incoming_layout.accept_audio_rect,
            Button {
                label: "Принять",
                icon: Some(Icon::Phone),
                style: ButtonStyle::Success,
                state: self.btn_state(CallButton::IncomingAcceptAudio, snapshot.livekit_degraded),
            },
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            self.incoming_layout.accept_video_rect,
            Button {
                label: "С камерой",
                icon: Some(Icon::Video),
                style: ButtonStyle::Secondary,
                state: self.btn_state(
                    CallButton::IncomingAcceptVideo,
                    snapshot.livekit_degraded || snapshot.cameras.is_empty(),
                ),
            },
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            self.incoming_layout.decline_rect,
            Button {
                label: "",
                icon: Some(Icon::Close),
                style: ButtonStyle::Danger,
                state: self.btn_state(CallButton::IncomingDecline, false),
            },
            s,
        );
    }
}

struct TileRenderInfo<'a> {
    tile: Rect,
    participant: &'a CallParticipantView,
    is_self: bool,
    voice_tag: &'a str,
    frame: Option<&'a UiVideoFrame>,
    vol_rect: Option<Rect>,
    scale: f32,
}

fn render_participant_tile(
    list: &mut DrawList,
    ts: &mut TextSystem,
    icons: &mut IconRasterizer,
    video_textures: &mut VideoTexturePool,
    info: TileRenderInfo<'_>,
) {
    let TileRenderInfo {
        tile,
        participant,
        is_self,
        voice_tag,
        frame,
        vol_rect,
        scale,
    } = info;
    let s = safe_scale(scale);
    let speaking = participant.speaking && !participant.muted;

    list.rounded_rect(tile, [10.0; 4], palette::CODE_BG);
    if participant.camera_on
        && let Some(frame) = frame
        && frame.width > 0
        && frame.height > 0
    {
        let tex_id = video_textures.bind_frame(list, frame);
        let uv = cover_uv(tile.w, tile.h, frame.width as f32, frame.height as f32);
        list.image(tile, tex_id, uv, 10.0, 1.0);
        let tag_r = snap_rect(Rect::new(tile.x + 8.0, tile.y + 8.0, 96.0, 20.0), s);
        list.rounded_rect(tag_r, [6.0; 4], Color::hex(0x161820).with_alpha(0.75));
        draw_text(
            list,
            ts,
            (snap_dp(tag_r.x + 6.0, s), snap_dp(tag_r.y + 3.0, s)),
            tag_r.w - 8.0,
            &format!("{}x{}", frame.width, frame.height),
            TextStyle::mono(10.5, palette::TEXT_SECONDARY),
            s,
        );
    } else {
        let av_sz = (tile.h * 0.36).clamp(40.0, 64.0);
        let av = snap_rect(
            Rect::new(
                tile.x + (tile.w - av_sz) * 0.5,
                tile.y + (tile.h - av_sz) * 0.46,
                av_sz,
                av_sz,
            ),
            s,
        );
        draw_avatar(
            list,
            ts,
            av,
            &participant.display_name,
            participant.user_id,
            true,
            s,
        );
        if is_self {
            draw_text(
                list,
                ts,
                (snap_dp(tile.x + 10.0, s), snap_dp(tile.y + 8.0, s)),
                tile.w - 16.0,
                "Вы · превью",
                TextStyle::sans(11.0, palette::TEXT_MUTED),
                s,
            );
        }
    }

    let label = if is_self {
        format!("{} (Вы)", participant.display_name)
    } else {
        participant.display_name.clone()
    };
    let mut name_p = Paragraph::new(Wrap::Words);
    name_p.push(&label, TextStyle::sans(12.0, palette::TEXT).ellipsis());
    name_p.layout(ts, (tile.w - 104.0).max(52.0), s);
    let extra_w = if speaking { 12.0 } else { 0.0 }
        + if participant.muted || participant.deafened {
            18.0
        } else {
            0.0
        };
    let pill_w =
        (name_p.max_line_width_px() / s + 16.0 + extra_w).clamp(44.0, (tile.w - 92.0).max(44.0));
    let name_pill = snap_rect(
        Rect::new(tile.x + 8.0, tile.bottom() - 32.0, pill_w, 24.0),
        s,
    );
    list.rounded_rect(name_pill, [6.0; 4], Color::hex(0x161820).with_alpha(0.78));

    let mut cx = name_pill.x + 8.0;
    if speaking {
        list.rounded_rect(
            snap_rect(Rect::new(cx, name_pill.y + 9.0, 6.0, 6.0), s),
            [3.0; 4],
            palette::SUCCESS,
        );
        cx += 10.0;
    }
    ts.draw_paragraph(
        list,
        &name_p,
        snap_dp(cx, s),
        snap_dp(
            name_pill.y + ((name_pill.h - name_p.height_dp()) * 0.5).max(2.0),
            s,
        ),
    );
    if participant.muted || participant.deafened {
        let ic = if participant.deafened {
            Icon::HeadphonesOff
        } else {
            Icon::MicOff
        };
        ts.draw_icon(
            list,
            icons,
            ic,
            snap_rect(
                Rect::new(name_pill.right() - 18.0, name_pill.y + 5.0, 14.0, 14.0),
                s,
            ),
            palette::ERROR,
        );
    }

    if let Some(vr) = vol_rect {
        list.rounded_rect(vr, [6.0; 4], Color::hex(0x161820).with_alpha(0.78));
        if is_self {
            let mut vp = Paragraph::new(Wrap::Words);
            vp.push(voice_tag, TextStyle::sans(11.0, palette::TEXT_SECONDARY));
            vp.layout(ts, vr.w - 8.0, s);
            ts.draw_paragraph(
                list,
                &vp,
                snap_dp(
                    vr.x + ((vr.w - vp.max_line_width_px() / s) * 0.5).max(4.0),
                    s,
                ),
                snap_dp(vr.y + ((vr.h - vp.height_dp()) * 0.5).max(2.0), s),
            );
        } else {
            ts.draw_icon(
                list,
                icons,
                Icon::Volume,
                snap_rect(Rect::new(vr.x + 6.0, vr.y + 5.0, 14.0, 14.0), s),
                palette::TEXT_SECONDARY,
            );
            let pct = (participant.local_volume.clamp(0.0, 2.0) * 100.0).round() as u32;
            draw_text(
                list,
                ts,
                (snap_dp(vr.x + 24.0, s), snap_dp(vr.y + 5.0, s)),
                vr.w - 24.0,
                &format!("{pct}%"),
                TextStyle::sans(11.5, palette::TEXT_SECONDARY),
                s,
            );
        }
    }

    let (bw, bc) = if speaking {
        (2.0, palette::SUCCESS)
    } else {
        (1.0, palette::BORDER)
    };
    list.rounded_rect_border(tile, [10.0; 4], bw, bc);
}

fn render_volume_popover(
    list: &mut DrawList,
    ts: &mut TextSystem,
    pop_rect: Rect,
    slider_rect: Rect,
    display_name: &str,
    gain: f32,
    scale: f32,
) {
    let s = safe_scale(scale);
    draw_card_with_fill(list, pop_rect, 10.0, palette::SURFACE, palette::BORDER, s);

    let pct = (gain.clamp(0.0, 2.0) * 100.0).round() as u32;
    draw_text(
        list,
        ts,
        (snap_dp(pop_rect.x + 14.0, s), snap_dp(pop_rect.y + 12.0, s)),
        (pop_rect.w - 72.0).max(60.0),
        &format!("Громкость: {display_name}"),
        TextStyle::sans_bold(12.5, palette::TEXT).ellipsis(),
        s,
    );
    let mut pct_p = Paragraph::new(Wrap::Words);
    pct_p.push(
        &format!("{pct}%"),
        TextStyle::sans_bold(12.5, palette::TEXT),
    );
    pct_p.layout(ts, 52.0, s);
    ts.draw_paragraph(
        list,
        &pct_p,
        snap_dp(pop_rect.right() - 14.0 - pct_p.max_line_width_px() / s, s),
        snap_dp(pop_rect.y + 12.0, s),
    );

    list.rounded_rect(slider_rect, [4.0; 4], palette::CODE_BG);
    let fill_w = (slider_rect.w * (gain / 2.0).clamp(0.0, 1.0)).max(0.0);
    if fill_w > 0.0 {
        list.rounded_rect(
            snap_rect(
                Rect::new(slider_rect.x, slider_rect.y, fill_w, slider_rect.h),
                s,
            ),
            [4.0; 4],
            palette::ACCENT,
        );
    }
    let kx = round_px(slider_rect.x + fill_w - 7.0, s) / s;
    let ky = round_px(slider_rect.y + (slider_rect.h - 14.0) * 0.5, s) / s;
    list.rounded_rect(
        snap_rect(Rect::new(kx, ky, 14.0, 14.0), s),
        [7.0; 4],
        palette::TEXT,
    );

    let ly = snap_dp(slider_rect.bottom() + 10.0, s);
    for (text, frac_x) in [("0%", 0.0f32), ("100%", 0.5f32), ("200%", 1.0f32)] {
        let mut lp = Paragraph::new(Wrap::Words);
        lp.push(text, TextStyle::sans(10.5, palette::TEXT_MUTED));
        lp.layout(ts, 40.0, s);
        let lx = snap_dp(
            slider_rect.x + slider_rect.w * frac_x - (lp.max_line_width_px() / s) * frac_x,
            s,
        );
        ts.draw_paragraph(list, &lp, lx, ly);
    }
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
    let mut p = Paragraph::new(Wrap::Words);
    p.push(text, style);
    p.layout(ts, max_w.max(16.0), scale);
    ts.draw_paragraph(list, &p, pos.0, pos.1);
}

/// Returns the active group call summary for the currently selected chat, if any.
pub fn active_group_banner_summary(snapshot: &AppStateSnapshot) -> Option<&CallSummaryDto> {
    if snapshot.active_call.is_some() {
        return None;
    }
    let chat_id = snapshot.selected_chat_id?;
    snapshot.active_calls_by_chat.get(&chat_id)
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

fn slider_x_to_gain(x_dp: f32, slider: Rect) -> f32 {
    if slider.w <= 0.0 || !x_dp.is_finite() {
        return 1.0;
    }
    (((x_dp - slider.x) / slider.w).clamp(0.0, 1.0) * 200.0).round() / 100.0
}

fn cover_uv(dst_w: f32, dst_h: f32, src_w: f32, src_h: f32) -> [f32; 4] {
    if dst_w <= 0.0 || dst_h <= 0.0 || src_w <= 0.0 || src_h <= 0.0 {
        return [0.0, 0.0, 1.0, 1.0];
    }
    let (dst_ar, src_ar) = (dst_w / dst_h, src_w / src_h);
    if src_ar > dst_ar {
        let pad = (1.0 - (dst_ar / src_ar).clamp(0.01, 1.0)) * 0.5;
        [pad, 0.0, 1.0 - pad, 1.0]
    } else {
        let pad = (1.0 - (src_ar / dst_ar).clamp(0.01, 1.0)) * 0.5;
        [0.0, pad, 1.0, 1.0 - pad]
    }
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
