//! Mobile `Call` screen (`ScreenId::Call`) for Stage 3 Android and headless tests.
//!
//! Layout follows `docs/superpowers/specs/assets/stage3-android/04-voice-video-call.png`:
//! - OLED dark background (`palette::CODE_BG` `#1F2129`).
//! - Header: `↓` minimize, chat title + `● MM:SS · N мс`, audio output picker, camera switch.
//! - Optional `● LIVE · Экран <Имя>` card with expand button and fullscreen `O2` landscape mode
//!   supporting pinch-to-zoom.
//! - 2-column participant grid rendering RGBA/I420 video frames via [`VideoTexturePool::draw_frame`]
//!   (including `LocalPreview` with `mirror`) or circular user avatars, plus route ping in `мс`.
//! - Bottom 6-button dock: Mic, Deafen, Camera (`ShellEffect::RequestCameraEnable` preflight),
//!   Chat (with unread badge), More (`⋯`), Hangup (`palette::ERROR`).

#[path = "call_sheet.rs"]
mod sheet;

use chrono::Utc;
use rudis_core::traits::{DeviceId, MediaDevice, UiVideoFrame, VideoSlot};
use rudis_core::ui_contract::{
    ActiveCallState, AppStateSnapshot, CoreCommand, SurvivalVideoStatus,
};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_proto::{EffectiveNetworkMode, NetworkModePreference};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use uuid::Uuid;

use crate::avatar_cache::{
    AvatarTextureCache, UserAvatarSpec, draw_user_avatar, resolve_user_avatar_hash,
};
use crate::call_context_menu::{local_rtt_ms, route_ping_color, route_ping_ms};
use crate::call_panel::VideoTexturePool;
use crate::widgets::{rect_contains, round_px, snap_rect};

use super::gesture::{
    GestureDrag, GestureNodeId, GestureTarget, PinchZoomState, safe_mobile_scale,
};
use super::icons::{draw_chat_bubble_icon, draw_expand_icon, draw_icon, draw_more_horiz_icon};
use super::stack::{BottomSheetKind, OverlayKind, ScreenId, ScreenStack};
use super::{MobileInsets, ShellEffect};

/// Reserved `GestureNodeId` range for `MobileCallScreen` and its bottom sheets.
pub(crate) const CALL_NODE_MIN: u64 = 50_000;
pub(crate) const CALL_NODE_MAX: u64 = 59_999;

const NODE_CALL_BACK: GestureNodeId = GestureNodeId(50_000);
const NODE_CALL_AUDIO_OUT: GestureNodeId = GestureNodeId(50_001);
const NODE_CALL_CAM_SWITCH: GestureNodeId = GestureNodeId(50_002);
const NODE_CALL_LIVE_EXPAND: GestureNodeId = GestureNodeId(50_003);
const NODE_CALL_FULLSCREEN_EXIT: GestureNodeId = GestureNodeId(50_004);
const NODE_CALL_SCREEN_AUDIO: GestureNodeId = GestureNodeId(50_005);
const NODE_CALL_DOCK_MIC: GestureNodeId = GestureNodeId(50_010);
const NODE_CALL_DOCK_DEAFEN: GestureNodeId = GestureNodeId(50_011);
const NODE_CALL_DOCK_CAMERA: GestureNodeId = GestureNodeId(50_012);
const NODE_CALL_DOCK_CHAT: GestureNodeId = GestureNodeId(50_013);
const NODE_CALL_DOCK_MORE: GestureNodeId = GestureNodeId(50_014);
const NODE_CALL_DOCK_HANGUP: GestureNodeId = GestureNodeId(50_015);
const NODE_CALL_TILE_BASE: u64 = 50_100;
const NODE_CALL_FULLSCREEN_PAN: GestureNodeId = GestureNodeId(50_090);

pub(super) const NODE_CALL_SHEET_SCRIM: GestureNodeId = GestureNodeId(51_000);
pub(super) const NODE_CALL_SHEET_SETTINGS: GestureNodeId = GestureNodeId(51_001);
pub(super) const NODE_CALL_SHEET_BODY: GestureNodeId = GestureNodeId(51_002);
pub(super) const NODE_CALL_SHEET_NET_AUTO: GestureNodeId = GestureNodeId(51_010);
pub(super) const NODE_CALL_SHEET_NET_NORMAL: GestureNodeId = GestureNodeId(51_011);
pub(super) const NODE_CALL_SHEET_NET_LOWBW: GestureNodeId = GestureNodeId(51_012);
pub(super) const NODE_CALL_SHEET_DYNAMIC_BASE: u64 = 51_100;
const CALL_SHEET_DRAG_ID: u8 = 4;

/// Target currently displayed in fullscreen `O2` landscape mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallFullscreenTarget {
    ScreenShare(Uuid),
    ParticipantVideo(Uuid),
    GenericLive,
}

/// Recorded geometry and labels for one rendered participant tile.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderedCallTile {
    pub user_id: Uuid,
    pub rect: Rect,
    pub has_video: bool,
    pub ping_label: Option<String>,
}

/// Recorded layout geometry from the last render of [`MobileCallScreen`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MobileCallLayout {
    pub back_rect: Rect,
    pub audio_output_rect: Rect,
    pub camera_switch_rect: Rect,
    pub header_subtitle: String,
    pub survival_badge_label: Option<String>,
    pub survival_video_status_label: Option<String>,
    pub live_label: Option<String>,
    pub live_card_rect: Option<Rect>,
    pub live_expand_rect: Option<Rect>,
    pub screen_audio_toggle_rect: Option<Rect>,
    pub fullscreen_exit_rect: Option<Rect>,
    pub participant_tiles: Vec<RenderedCallTile>,
    pub dock_mic_rect: Rect,
    pub dock_deafen_rect: Rect,
    pub dock_camera_rect: Rect,
    pub dock_chat_rect: Rect,
    pub dock_more_rect: Rect,
    pub dock_hangup_rect: Rect,
    pub more_sheet_route_lines: Vec<String>,
    pub sheet_rect: Option<Rect>,
    pub sheet_network_auto_rect: Option<Rect>,
    pub sheet_network_normal_rect: Option<Rect>,
    pub sheet_network_lowbw_rect: Option<Rect>,
}

/// Outcome of handling a tap on [`MobileCallScreen`] or its sheets.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CallTapOutcome {
    pub commands: Vec<CoreCommand>,
    pub shell_effects: Vec<ShellEffect>,
    pub pop_call: bool,
    pub push_screen: Option<ScreenId>,
    pub open_sheet: Option<BottomSheetKind>,
    pub close_sheet: bool,
    pub dismiss_sheet_scrim: bool,
    pub reset_pinch: bool,
}

#[derive(Clone, Debug)]
enum CallHitAction {
    Back,
    OpenAudioOutput,
    SwitchCamera,
    EnterLiveFullscreen(Uuid),
    EnterVideoFullscreen(Uuid),
    ExitFullscreen,
    ToggleScreenShareAudio,
    ToggleMic,
    ToggleDeafen,
    ToggleCamera,
    OpenChat(Uuid),
    OpenMoreSheet,
    Hangup,
}

#[derive(Clone, Debug)]
pub(super) enum CallSheetHitAction {
    ScrimTap,
    ConsumeSheetTap,
    OpenSettings,
    AdjustPeerVolume { user_id: Uuid, gain: f32 },
    AdjustScreenVolume { user_id: Uuid, gain: f32 },
    SelectAudioOutput(DeviceId),
    SetNetworkMode(NetworkModePreference),
}

#[derive(Clone, Debug, Default)]
struct CachedCallContext {
    chat_id: Option<Uuid>,
    muted: bool,
    deafened: bool,
    camera_on: bool,
    screen_audio_override: bool,
    selected_audio_in: Option<DeviceId>,
    selected_audio_out: Option<DeviceId>,
    selected_camera: Option<DeviceId>,
    cameras: Vec<MediaDevice>,
}

/// Arguments for [`MobileCallScreen::render`].
pub(crate) struct CallRenderArgs<'a> {
    pub list: &'a mut DrawList,
    pub text: &'a mut TextSystem,
    pub icons: &'a mut IconRasterizer,
    pub avatars: &'a mut AvatarTextureCache,
    pub videos: &'a mut VideoTexturePool,
    pub snapshot: &'a AppStateSnapshot,
    pub video_frames: &'a [UiVideoFrame],
    pub stack: &'a ScreenStack,
    pub pinch_zoom: PinchZoomState,
    pub insets: MobileInsets,
    pub viewport_px: (u32, u32),
    pub scale: f32,
}

/// Stateful controller for the mobile `Call` screen.
#[derive(Clone, Debug, Default)]
pub struct MobileCallScreen {
    layout: MobileCallLayout,
    fullscreen: Option<CallFullscreenTarget>,
    hits: Vec<(GestureNodeId, Rect, CallHitAction)>,
    pub(super) sheet_hits: Vec<(GestureNodeId, Rect, CallSheetHitAction)>,
    cached: CachedCallContext,
}

impl MobileCallScreen {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn layout(&self) -> &MobileCallLayout {
        &self.layout
    }

    #[must_use]
    pub fn is_fullscreen(&self) -> bool {
        self.fullscreen.is_some()
    }

    pub fn set_fullscreen(&mut self, fullscreen: bool) {
        if fullscreen {
            if self.fullscreen.is_none() {
                self.fullscreen = Some(CallFullscreenTarget::GenericLive);
            }
        } else {
            self.fullscreen = None;
        }
    }

    pub fn reset(&mut self) {
        self.fullscreen = None;
        self.hits.clear();
        self.sheet_hits.clear();
        self.layout = MobileCallLayout::default();
        self.cached = CachedCallContext::default();
    }

    /// Hit-tests `(x_px, y_px)` against the active sheet or call screen controls.
    #[must_use]
    pub fn hit_test(&self, x_px: f32, y_px: f32, scale: f32, sheet_open: bool) -> GestureTarget {
        let s = safe_mobile_scale(scale);
        let (x, y) = (x_px / s, y_px / s);
        if sheet_open {
            for (node, rect, _) in self.sheet_hits.iter().rev() {
                if rect_contains(*rect, x, y) {
                    let drag = if self
                        .layout
                        .sheet_rect
                        .is_some_and(|sr| rect_contains(sr, x, y))
                    {
                        GestureDrag::Sheet(CALL_SHEET_DRAG_ID)
                    } else {
                        GestureDrag::None
                    };
                    return GestureTarget {
                        tap: Some(*node),
                        drag,
                        ..GestureTarget::default()
                    };
                }
            }
            return GestureTarget {
                drag: GestureDrag::Sheet(CALL_SHEET_DRAG_ID),
                ..GestureTarget::default()
            };
        }

        for (node, rect, _) in self.hits.iter().rev() {
            if rect_contains(*rect, x, y) {
                return GestureTarget {
                    tap: Some(*node),
                    ..GestureTarget::default()
                };
            }
        }
        if self.fullscreen.is_some() {
            return GestureTarget {
                drag: GestureDrag::Pan2D(NODE_CALL_FULLSCREEN_PAN),
                ..GestureTarget::default()
            };
        }
        GestureTarget::default()
    }

    /// Dispatches a recognized tap on the call screen or open call bottom sheet.
    pub fn handle_tap(&mut self, node_id: GestureNodeId, sheet_open: bool) -> CallTapOutcome {
        if sheet_open {
            return self.handle_sheet_tap(node_id);
        }
        let Some(action) = self
            .hits
            .iter()
            .rev()
            .find(|(id, _, _)| *id == node_id)
            .map(|(_, _, a)| a.clone())
        else {
            return CallTapOutcome::default();
        };

        let mut out = CallTapOutcome::default();
        match action {
            CallHitAction::Back => out.pop_call = true,
            CallHitAction::OpenAudioOutput => {
                out.open_sheet = Some(BottomSheetKind::AudioOutputPicker);
            }
            CallHitAction::SwitchCamera => {
                if let Some(next_cam) = self.next_camera_id() {
                    out.commands.push(CoreCommand::SelectDevices {
                        audio_in: self.cached.selected_audio_in.clone(),
                        audio_out: self.cached.selected_audio_out.clone(),
                        camera: Some(next_cam),
                    });
                }
            }
            CallHitAction::EnterLiveFullscreen(uid) => {
                self.fullscreen = Some(CallFullscreenTarget::ScreenShare(uid));
                out.reset_pinch = true;
            }
            CallHitAction::EnterVideoFullscreen(uid) => {
                self.fullscreen = Some(CallFullscreenTarget::ParticipantVideo(uid));
                out.reset_pinch = true;
            }
            CallHitAction::ExitFullscreen => {
                self.fullscreen = None;
                out.reset_pinch = true;
            }
            CallHitAction::ToggleScreenShareAudio => {
                out.commands.push(CoreCommand::SetScreenShareAudioOverride(
                    !self.cached.screen_audio_override,
                ));
            }
            CallHitAction::ToggleMic => {
                out.commands.push(CoreCommand::SetMuted(!self.cached.muted));
            }
            CallHitAction::ToggleDeafen => {
                out.commands
                    .push(CoreCommand::SetDeafened(!self.cached.deafened));
            }
            CallHitAction::ToggleCamera => {
                if self.cached.camera_on {
                    out.commands.push(CoreCommand::SetCameraEnabled(false));
                } else {
                    out.shell_effects.push(ShellEffect::RequestCameraEnable);
                }
            }
            CallHitAction::OpenChat(chat_id) => {
                out.commands.push(CoreCommand::SelectChat {
                    chat_id: Some(chat_id),
                });
                out.push_screen = Some(ScreenId::Chat(chat_id));
            }
            CallHitAction::OpenMoreSheet => {
                out.open_sheet = Some(BottomSheetKind::CallMore);
            }
            CallHitAction::Hangup => {
                out.commands.push(CoreCommand::LeaveCall);
                self.fullscreen = None;
                out.reset_pinch = true;
                out.pop_call = true;
            }
        }
        out
    }

    fn next_camera_id(&self) -> Option<DeviceId> {
        if !self.cached.camera_on || self.cached.cameras.len() < 2 {
            return None;
        }
        let cur_idx = self
            .cached
            .selected_camera
            .as_deref()
            .and_then(|cur| self.cached.cameras.iter().position(|c| c.id == cur))
            .unwrap_or(0);
        let next_idx = (cur_idx + 1) % self.cached.cameras.len();
        self.cached.cameras.get(next_idx).map(|c| c.id.clone())
    }

    /// Renders the call screen (portrait grid or fullscreen `LIVE`/video) plus
    /// any open call bottom sheet (`CallMore` / `AudioOutputPicker`).
    pub(crate) fn render(&mut self, mut args: CallRenderArgs<'_>) {
        self.hits.clear();
        self.sheet_hits.clear();
        self.layout = MobileCallLayout::default();

        if args.viewport_px.0 == 0 || args.viewport_px.1 == 0 {
            return;
        }
        let s = safe_mobile_scale(args.scale);
        let vw = (args.viewport_px.0 as f32 / s).round();
        let vh = (args.viewport_px.1 as f32 / s).round();
        if vw <= 0.0 || vh <= 0.0 {
            return;
        }

        self.update_cached_context(args.snapshot);
        let full = Rect::new(0.0, 0.0, vw, vh);
        args.list.rounded_rect(full, [0.0; 4], palette::CODE_BG);

        let top_dp = (args.insets.top_px.max(0) as f32 / s).round();
        let bot_dp = (args.insets.bottom_px.max(0) as f32 / s).round();
        let left_dp = (args.insets.left_px.max(0) as f32 / s).round();
        let right_dp = (args.insets.right_px.max(0) as f32 / s).round();

        if let Some(target) = self.fullscreen {
            self.render_fullscreen(
                &mut args,
                target,
                vw,
                vh,
                (top_dp, bot_dp, left_dp, right_dp),
                s,
            );
        } else {
            self.render_portrait(&mut args, vw, vh, top_dp, bot_dp, s);
        }

        if let Some(layer) = args.stack.top_interactive_overlay()
            && let OverlayKind::BottomSheet {
                kind,
                drag_offset_px,
                ..
            } = &layer.kind
        {
            let drag_dp = (*drag_offset_px / s).round();
            let sheet_args = sheet::CallSheetRenderArgs {
                list: args.list,
                text: args.text,
                snapshot: args.snapshot,
                vp: (vw, vh),
                bot_dp,
                drag_dp,
                s,
            };
            match kind {
                BottomSheetKind::CallMore => self.render_more_sheet(sheet_args),
                BottomSheetKind::AudioOutputPicker => self.render_audio_output_sheet(sheet_args),
                _ => {}
            }
        }
    }

    fn update_cached_context(&mut self, snapshot: &AppStateSnapshot) {
        self.cached = CachedCallContext {
            chat_id: snapshot.active_call.as_ref().map(|c| c.chat_id),
            muted: snapshot
                .active_call
                .as_ref()
                .map_or(snapshot.local_muted, |c| c.muted),
            deafened: snapshot
                .active_call
                .as_ref()
                .map_or(snapshot.local_deafened, |c| c.deafened),
            camera_on: snapshot.active_call.as_ref().is_some_and(|c| c.camera_on),
            screen_audio_override: snapshot.screen_audio_override,
            selected_audio_in: snapshot.settings.selected_audio_input.clone(),
            selected_audio_out: snapshot.settings.selected_audio_output.clone(),
            selected_camera: snapshot.settings.selected_camera.clone(),
            cameras: snapshot.cameras.clone(),
        };
    }

    fn render_fullscreen(
        &mut self,
        args: &mut CallRenderArgs<'_>,
        target: CallFullscreenTarget,
        vw: f32,
        vh: f32,
        insets_dp: (f32, f32, f32, f32),
        s: f32,
    ) {
        let (top_dp, bot_dp, left_dp, right_dp) = insets_dp;
        let me_id = args.snapshot.me.as_ref().map(|u| u.id);
        let (frame, title) =
            resolve_fullscreen_media(args.snapshot, args.video_frames, target, me_id);
        let zoom = args.pinch_zoom.scale.clamp(1.0, 4.0);
        let pan_x = (args.pinch_zoom.pan_x_px / s).round();
        let pan_y = (args.pinch_zoom.pan_y_px / s).round();
        let media_w = (vw * zoom).round();
        let media_h = (vh * zoom).round();
        let media_rect = snap_rect(
            Rect::new(
                ((vw - media_w) * 0.5 + pan_x).round(),
                ((vh - media_h) * 0.5 + pan_y).round(),
                media_w,
                media_h,
            ),
            s,
        );
        let safe_left = (left_dp + 16.0).round();
        let safe_right = (vw - right_dp - 16.0).max(safe_left + 40.0).round();
        let safe_w = (safe_right - safe_left).max(60.0);
        if let Some(f) = frame {
            let fitted = fit_video_rect(media_rect, f.width, f.height, f.rotation_deg, s);
            args.videos
                .draw_frame(args.list, fitted, f, false, 0.0, 1.0);
        } else {
            let placeholder_rect = snap_rect(
                Rect::new(
                    safe_left,
                    top_dp + 64.0,
                    safe_w,
                    (vh - top_dp - bot_dp - 88.0).max(60.0),
                ),
                s,
            );
            args.list
                .rounded_rect(placeholder_rect, [12.0; 4], palette::BG_PANEL);
            draw_centered_text(
                args.list,
                args.text,
                placeholder_rect,
                "Ожидание видеопотока...",
                14.0,
                palette::TEXT_SECONDARY,
                s,
            );
        }

        let bar_y = (top_dp + 10.0).round();
        let exit_size = 40.0;
        let exit_x = (safe_right - exit_size).max(safe_left).round();
        let show_screen_audio = match target {
            CallFullscreenTarget::ScreenShare(sharer_id) => {
                args.snapshot.effective_network_mode == EffectiveNetworkMode::Survival
                    && sharer_has_screen_audio(args.snapshot, sharer_id)
            }
            _ => false,
        };
        let pill_right_limit = if show_screen_audio {
            (exit_x - 116.0).max(safe_left + 88.0)
        } else {
            exit_x - 12.0
        };
        let max_pill_w = (pill_right_limit - safe_left).max(88.0);
        let mut pill_para = Paragraph::new(Wrap::Words);
        pill_para.push(&title, TextStyle::sans_bold(13.5, palette::TEXT).ellipsis());
        pill_para.layout(args.text, (max_pill_w - 28.0).max(40.0), s);
        let pill_w = (pill_para.max_line_width_px() / s + 28.0)
            .clamp(88.0, max_pill_w)
            .round();
        let pill_rect = snap_rect(Rect::new(safe_left, bar_y, pill_w, 36.0), s);
        args.list
            .rounded_rect(pill_rect, [18.0; 4], palette::BG_PANEL.with_alpha(0.88));
        let ptx = round_px(pill_rect.x + 14.0, s) / s;
        let pty = round_px(
            pill_rect.y + ((pill_rect.h - pill_para.height_px() as f32 / s) * 0.5).max(0.0),
            s,
        ) / s;
        args.text.draw_paragraph(args.list, &pill_para, ptx, pty);

        if show_screen_audio {
            let btn_w = 104.0;
            let audio_btn = snap_rect(
                Rect::new(
                    (exit_x - btn_w - 8.0).max(safe_left),
                    bar_y + 2.0,
                    btn_w,
                    36.0,
                ),
                s,
            );
            let bg = if args.snapshot.screen_audio_override {
                palette::ACCENT
            } else {
                palette::BG_PANEL.with_alpha(0.88)
            };
            args.list.rounded_rect(audio_btn, [18.0; 4], bg);
            args.list.rounded_rect_border(
                audio_btn,
                [18.0; 4],
                1.0,
                if args.snapshot.screen_audio_override {
                    palette::ACCENT_FOCUS
                } else {
                    palette::BORDER
                },
            );
            draw_centered_text(
                args.list,
                args.text,
                audio_btn,
                "Звук демки",
                12.0,
                palette::TEXT,
                s,
            );
            self.layout.screen_audio_toggle_rect = Some(audio_btn);
            self.hits.push((
                NODE_CALL_SCREEN_AUDIO,
                audio_btn,
                CallHitAction::ToggleScreenShareAudio,
            ));
        }

        let exit_rect = snap_rect(Rect::new(exit_x, bar_y, exit_size, exit_size), s);
        args.list
            .rounded_rect(exit_rect, [20.0; 4], palette::BTN_NEUTRAL);
        draw_icon(
            args.list,
            args.text,
            args.icons,
            Icon::Close,
            exit_rect,
            18.0,
            palette::TEXT,
        );
        self.layout.fullscreen_exit_rect = Some(exit_rect);
        self.hits.push((
            NODE_CALL_FULLSCREEN_EXIT,
            exit_rect,
            CallHitAction::ExitFullscreen,
        ));
    }

    fn render_portrait(
        &mut self,
        args: &mut CallRenderArgs<'_>,
        vw: f32,
        vh: f32,
        top_dp: f32,
        bot_dp: f32,
        s: f32,
    ) {
        let header_bottom = self.render_header(args, vw, top_dp, s);
        let dock_h = 72.0;
        let dock_y = (vh - bot_dp - dock_h).max(header_bottom + 40.0).round();
        let content_top = (header_bottom + 10.0).round();
        let content_h = (dock_y - content_top - 10.0).max(0.0).round();

        if let Some(call) = args.snapshot.active_call.as_ref() {
            let mut cy = content_top;
            if let Some((sharer_id, sharer_name)) = find_screen_sharer(call, args.video_frames) {
                let card_h = (content_h * 0.34).clamp(130.0, 210.0).round();
                let card_rect = snap_rect(Rect::new(14.0, cy, (vw - 28.0).max(80.0), card_h), s);
                self.render_live_card(args, card_rect, sharer_id, &sharer_name, s);
                cy = (card_rect.bottom() + 12.0).round();
            }
            let grid_rect = Rect::new(
                14.0,
                cy,
                (vw - 28.0).max(80.0),
                (dock_y - 10.0 - cy).max(0.0),
            );
            self.render_participant_grid(args, call, grid_rect, s);
        } else {
            let empty_rect = Rect::new(16.0, content_top, (vw - 32.0).max(80.0), content_h);
            draw_centered_text(
                args.list,
                args.text,
                empty_rect,
                "Нет активного звонка",
                15.0,
                palette::TEXT_SECONDARY,
                s,
            );
        }

        self.render_dock(args, vw, dock_y, s);
    }

    fn render_header(
        &mut self,
        args: &mut CallRenderArgs<'_>,
        vw: f32,
        top_dp: f32,
        s: f32,
    ) -> f32 {
        let y = (top_dp + 8.0).round();
        let h = 48.0;
        let back_rect = snap_rect(Rect::new(12.0, y + 4.0, 40.0, 40.0), s);
        draw_icon(
            args.list,
            args.text,
            args.icons,
            Icon::Chevd,
            back_rect,
            20.0,
            palette::TEXT,
        );
        self.layout.back_rect = back_rect;
        self.hits
            .push((NODE_CALL_BACK, back_rect, CallHitAction::Back));

        let cam_rect = snap_rect(Rect::new((vw - 52.0).max(110.0), y + 4.0, 40.0, 40.0), s);
        let cam_bg = if self.cached.camera_on && self.cached.cameras.len() >= 2 {
            palette::BTN_NEUTRAL
        } else {
            palette::BG_PANEL
        };
        args.list.rounded_rect(cam_rect, [12.0; 4], cam_bg);
        draw_icon(
            args.list,
            args.text,
            args.icons,
            Icon::Refresh,
            cam_rect,
            18.0,
            if self.cached.camera_on {
                palette::TEXT
            } else {
                palette::TEXT_MUTED
            },
        );
        self.layout.camera_switch_rect = cam_rect;
        self.hits
            .push((NODE_CALL_CAM_SWITCH, cam_rect, CallHitAction::SwitchCamera));

        let audio_rect = snap_rect(
            Rect::new((cam_rect.x - 48.0).max(60.0), y + 4.0, 40.0, 40.0),
            s,
        );
        args.list
            .rounded_rect(audio_rect, [12.0; 4], palette::BTN_NEUTRAL);
        draw_icon(
            args.list,
            args.text,
            args.icons,
            Icon::Volume,
            audio_rect,
            18.0,
            palette::TEXT,
        );
        self.layout.audio_output_rect = audio_rect;
        self.hits.push((
            NODE_CALL_AUDIO_OUT,
            audio_rect,
            CallHitAction::OpenAudioOutput,
        ));

        let title = args
            .snapshot
            .active_call
            .as_ref()
            .and_then(|c| args.snapshot.chats.iter().find(|ch| ch.id == c.chat_id))
            .map(|ch| ch.title.as_str())
            .unwrap_or("Звонок");
        let title_x = (back_rect.right() + 6.0).round();
        let title_w = (audio_rect.x - title_x - 8.0).max(60.0);
        draw_left_text(
            args.list,
            args.text,
            Rect::new(title_x, y, title_w, 22.0),
            title,
            TextStyle::sans_bold(16.0, palette::TEXT),
            s,
        );

        let subtitle = format_call_header_subtitle(args.snapshot);
        let dot_col = match args.snapshot.active_call.as_ref() {
            Some(c) if c.reconnecting => palette::WARNING,
            Some(c) if c.connected => palette::SUCCESS,
            _ => palette::TEXT_MUTED,
        };
        let dot = snap_rect(Rect::new(title_x, y + 29.0, 7.0, 7.0), s);
        args.list.rounded_rect(dot, [3.5; 4], dot_col);
        draw_left_text(
            args.list,
            args.text,
            Rect::new(title_x + 12.0, y + 22.0, (title_w - 12.0).max(40.0), 20.0),
            &subtitle,
            TextStyle::sans(12.5, palette::TEXT_SECONDARY),
            s,
        );
        self.layout.header_subtitle = subtitle;
        let base_bottom = (y + h).round();
        if args.snapshot.effective_network_mode != EffectiveNetworkMode::Survival {
            return base_bottom;
        }

        let strip_y = (base_bottom + 4.0).round();
        let badge_label = "12–15 КБ/с";
        let badge_rect = snap_rect(Rect::new(14.0, strip_y, 88.0, 22.0), s);
        args.list
            .rounded_rect(badge_rect, [11.0; 4], palette::WARNING.with_alpha(0.18));
        args.list.rounded_rect_border(
            badge_rect,
            [11.0; 4],
            1.0,
            palette::WARNING.with_alpha(0.75),
        );
        draw_centered_text(
            args.list,
            args.text,
            badge_rect,
            badge_label,
            11.5,
            palette::WARNING,
            s,
        );
        self.layout.survival_badge_label = Some(badge_label.to_owned());

        let status_label = match args.snapshot.survival_video_status {
            SurvivalVideoStatus::TileScreen => Some("Тайловая демка"),
            SurvivalVideoStatus::SingleWebcam(_) => Some("1 вебка"),
            SurvivalVideoStatus::SuspendedForVoice => Some("Видео на паузе ради голоса"),
            SurvivalVideoStatus::Inactive => None,
        };
        if let Some(status_text) = status_label {
            let sx = (badge_rect.right() + 8.0).round();
            let sw = (vw - sx - 14.0).max(60.0);
            draw_left_text(
                args.list,
                args.text,
                Rect::new(sx, strip_y, sw, 22.0),
                status_text,
                TextStyle::sans(12.0, palette::TEXT_SECONDARY),
                s,
            );
            self.layout.survival_video_status_label = Some(status_text.to_owned());
        }

        (strip_y + 24.0).round()
    }

    fn render_live_card(
        &mut self,
        args: &mut CallRenderArgs<'_>,
        rect: Rect,
        sharer_id: Uuid,
        sharer_name: &str,
        s: f32,
    ) {
        args.list.rounded_rect(rect, [14.0; 4], palette::BG_PANEL);
        args.list
            .rounded_rect_border(rect, [14.0; 4], 1.0, palette::BORDER);

        if let Some(frame) = args
            .video_frames
            .iter()
            .find(|f| f.slot == VideoSlot::RemoteScreen(sharer_id))
        {
            let fitted = fit_video_rect(rect, frame.width, frame.height, frame.rotation_deg, s);
            args.videos
                .draw_frame(args.list, fitted, frame, false, 14.0, 1.0);
        }

        let label = format!("LIVE · Экран {sharer_name}");
        let pill_w = ((label.chars().count() as f32 * 7.2) + 34.0)
            .clamp(120.0, (rect.w - 64.0).max(120.0))
            .round();
        let pill = snap_rect(Rect::new(rect.x + 10.0, rect.y + 10.0, pill_w, 26.0), s);
        args.list
            .rounded_rect(pill, [13.0; 4], palette::CODE_BG.with_alpha(0.86));
        args.list
            .rounded_rect_border(pill, [13.0; 4], 1.0, palette::ERROR.with_alpha(0.75));
        let dot = snap_rect(Rect::new(pill.x + 9.0, pill.y + 9.5, 7.0, 7.0), s);
        args.list.rounded_rect(dot, [3.5; 4], palette::ERROR);
        draw_left_text(
            args.list,
            args.text,
            Rect::new(pill.x + 21.0, pill.y, (pill.w - 28.0).max(40.0), pill.h),
            &label,
            TextStyle::sans_bold(12.0, palette::TEXT),
            s,
        );

        let expand = snap_rect(Rect::new(rect.right() - 42.0, rect.y + 10.0, 32.0, 32.0), s);
        args.list
            .rounded_rect(expand, [8.0; 4], palette::CODE_BG.with_alpha(0.82));
        draw_expand_icon(args.list, expand, 15.0, palette::TEXT, s);

        self.layout.live_label = Some(label);
        self.layout.live_card_rect = Some(rect);
        self.layout.live_expand_rect = Some(expand);
        self.hits.push((
            NODE_CALL_LIVE_EXPAND,
            rect,
            CallHitAction::EnterLiveFullscreen(sharer_id),
        ));

        if args.snapshot.effective_network_mode == EffectiveNetworkMode::Survival
            && sharer_has_screen_audio(args.snapshot, sharer_id)
        {
            let btn_w = 104.0;
            let btn_h = 28.0;
            let audio_btn = snap_rect(
                Rect::new(
                    (rect.right() - btn_w - 10.0).max(rect.x + 10.0),
                    (rect.bottom() - btn_h - 10.0).max(rect.y + 42.0),
                    btn_w,
                    btn_h,
                ),
                s,
            );
            let bg = if args.snapshot.screen_audio_override {
                palette::ACCENT
            } else {
                palette::CODE_BG.with_alpha(0.86)
            };
            args.list.rounded_rect(audio_btn, [14.0; 4], bg);
            args.list.rounded_rect_border(
                audio_btn,
                [14.0; 4],
                1.0,
                if args.snapshot.screen_audio_override {
                    palette::ACCENT_FOCUS
                } else {
                    palette::BORDER
                },
            );
            draw_centered_text(
                args.list,
                args.text,
                audio_btn,
                "Звук демки",
                11.5,
                palette::TEXT,
                s,
            );
            self.layout.screen_audio_toggle_rect = Some(audio_btn);
            self.hits.push((
                NODE_CALL_SCREEN_AUDIO,
                audio_btn,
                CallHitAction::ToggleScreenShareAudio,
            ));
        }
    }

    fn render_participant_grid(
        &mut self,
        args: &mut CallRenderArgs<'_>,
        call: &ActiveCallState,
        area: Rect,
        s: f32,
    ) {
        if area.w <= 0.0 || area.h <= 0.0 || call.participants.is_empty() {
            return;
        }
        let gap = 10.0;
        let cols = if call.participants.len() == 1 { 1 } else { 2 };
        let rows = call.participants.len().div_ceil(cols).max(1);
        let tile_w = ((area.w - gap * (cols.saturating_sub(1)) as f32) / cols as f32)
            .max(60.0)
            .round();
        let tile_h = ((area.h - gap * (rows.saturating_sub(1)) as f32) / rows as f32)
            .clamp(96.0, 260.0)
            .round();

        let me_id = args.snapshot.me.as_ref().map(|u| u.id);
        let my_rtt = local_rtt_ms(args.snapshot);

        for (idx, p) in call.participants.iter().enumerate() {
            let col = idx % cols;
            let row = idx / cols;
            let tx = (area.x + col as f32 * (tile_w + gap)).round();
            let ty = (area.y + row as f32 * (tile_h + gap)).round();
            if ty + 48.0 > area.bottom() {
                break;
            }
            let rect = snap_rect(Rect::new(tx, ty, tile_w, tile_h.min(area.bottom() - ty)), s);
            let is_self = Some(p.user_id) == me_id;
            let frame = find_participant_frame(args.video_frames, p.user_id, is_self);
            let has_video = frame.is_some() || p.camera_on;

            args.list.rounded_rect(rect, [14.0; 4], palette::BG_PANEL);
            if let Some(f) = frame {
                args.videos.draw_frame(args.list, rect, f, true, 14.0, 1.0);
            } else {
                let av_d = (rect.w.min(rect.h) * 0.34).clamp(44.0, 68.0).round();
                let av_r = snap_rect(
                    Rect::new(
                        rect.x + (rect.w - av_d) * 0.5,
                        rect.y + (rect.h - av_d) * 0.44,
                        av_d,
                        av_d,
                    ),
                    s,
                );
                let hash = resolve_user_avatar_hash(args.snapshot, Some(call.chat_id), p.user_id);
                draw_user_avatar(
                    args.list,
                    args.text,
                    args.avatars,
                    args.snapshot,
                    UserAvatarSpec {
                        rect: av_r,
                        user_id: p.user_id,
                        display_name: &p.display_name,
                        avatar_hash: hash,
                        is_group: false,
                        scale: s,
                    },
                );
            }

            let border_col = if p.speaking {
                palette::SUCCESS
            } else {
                palette::BORDER
            };
            args.list.rounded_rect_border(
                rect,
                [14.0; 4],
                if p.speaking { 2.0 } else { 1.0 },
                border_col,
            );

            if p.speaking {
                let sp = snap_rect(Rect::new(rect.x + 10.0, rect.y + 10.0, 68.0, 22.0), s);
                args.list
                    .rounded_rect(sp, [6.0; 4], palette::CODE_BG.with_alpha(0.78));
                draw_centered_text(
                    args.list,
                    args.text,
                    sp,
                    "Говорит",
                    11.0,
                    palette::SUCCESS,
                    s,
                );
            } else if has_video {
                let hd = snap_rect(Rect::new(rect.x + 10.0, rect.y + 10.0, 34.0, 22.0), s);
                args.list
                    .rounded_rect(hd, [6.0; 4], palette::CODE_BG.with_alpha(0.78));
                draw_centered_text(args.list, args.text, hd, "HD", 11.0, palette::TEXT, s);
            }

            let ping_val = if is_self {
                my_rtt
            } else {
                route_ping_ms(my_rtt, p.rtt_ms)
            };
            let ping_label = ping_val.map(|ms| format!("{ms} мс"));
            let name = if is_self {
                "Вы"
            } else {
                p.display_name.as_str()
            };
            draw_tile_footer(
                args.list,
                args.text,
                args.icons,
                TileFooterSpec {
                    tile: rect,
                    name,
                    ping_label: ping_label.as_deref(),
                    ping_val,
                    muted: p.muted,
                    s,
                },
            );

            self.layout.participant_tiles.push(RenderedCallTile {
                user_id: p.user_id,
                rect,
                has_video,
                ping_label,
            });
            if has_video {
                let node = GestureNodeId(NODE_CALL_TILE_BASE.saturating_add(idx as u64));
                self.hits
                    .push((node, rect, CallHitAction::EnterVideoFullscreen(p.user_id)));
            }
        }
    }

    fn render_dock(&mut self, args: &mut CallRenderArgs<'_>, vw: f32, dock_y: f32, s: f32) {
        let count = 6_usize;
        let gap = 10.0;
        let pad = 14.0;
        let btn_w = ((vw - pad * 2.0 - gap * (count - 1) as f32) / count as f32)
            .clamp(42.0, 62.0)
            .round();
        let btn_h = 48.0;
        let total_w = btn_w * count as f32 + gap * (count - 1) as f32;
        let start_x = ((vw - total_w) * 0.5).max(pad).round();
        let by = (dock_y + 12.0).round();

        let unread = self
            .cached
            .chat_id
            .and_then(|cid| args.snapshot.chats.iter().find(|c| c.id == cid))
            .map_or(0, |c| c.unread_count);

        enum DockIcon {
            Shared(Icon),
            ChatBubble,
            MoreHoriz,
        }

        let has_chat = self.cached.chat_id.is_some();
        let buttons = [
            (
                NODE_CALL_DOCK_MIC,
                DockIcon::Shared(if self.cached.muted {
                    Icon::MicOff
                } else {
                    Icon::Mic
                }),
                if self.cached.muted {
                    palette::ERROR.with_alpha(0.25)
                } else {
                    palette::BTN_NEUTRAL
                },
                if self.cached.muted {
                    palette::ERROR
                } else {
                    palette::TEXT
                },
                Some(CallHitAction::ToggleMic),
            ),
            (
                NODE_CALL_DOCK_DEAFEN,
                DockIcon::Shared(if self.cached.deafened {
                    Icon::HeadphonesOff
                } else {
                    Icon::Headphones
                }),
                if self.cached.deafened {
                    palette::ERROR.with_alpha(0.25)
                } else {
                    palette::BTN_NEUTRAL
                },
                if self.cached.deafened {
                    palette::ERROR
                } else {
                    palette::TEXT
                },
                Some(CallHitAction::ToggleDeafen),
            ),
            (
                NODE_CALL_DOCK_CAMERA,
                DockIcon::Shared(if self.cached.camera_on {
                    Icon::Video
                } else {
                    Icon::VideoOff
                }),
                if self.cached.camera_on {
                    palette::ACCENT
                } else {
                    palette::BTN_NEUTRAL
                },
                palette::TEXT,
                Some(CallHitAction::ToggleCamera),
            ),
            (
                NODE_CALL_DOCK_CHAT,
                DockIcon::ChatBubble,
                if has_chat {
                    palette::BTN_NEUTRAL
                } else {
                    palette::BG_PANEL
                },
                if has_chat {
                    palette::TEXT
                } else {
                    palette::TEXT_MUTED
                },
                self.cached.chat_id.map(CallHitAction::OpenChat),
            ),
            (
                NODE_CALL_DOCK_MORE,
                DockIcon::MoreHoriz,
                palette::BTN_NEUTRAL,
                palette::TEXT,
                Some(CallHitAction::OpenMoreSheet),
            ),
            (
                NODE_CALL_DOCK_HANGUP,
                DockIcon::Shared(Icon::PhoneOff),
                palette::ERROR,
                palette::TEXT,
                Some(CallHitAction::Hangup),
            ),
        ];

        for (i, (node, icon, bg, fg, action)) in buttons.into_iter().enumerate() {
            let r = snap_rect(
                Rect::new(
                    (start_x + i as f32 * (btn_w + gap)).round(),
                    by,
                    btn_w,
                    btn_h,
                ),
                s,
            );
            args.list.rounded_rect(r, [14.0; 4], bg);
            match icon {
                DockIcon::Shared(ic) => {
                    draw_icon(args.list, args.text, args.icons, ic, r, 20.0, fg)
                }
                DockIcon::ChatBubble => draw_chat_bubble_icon(args.list, r, 20.0, fg, s),
                DockIcon::MoreHoriz => draw_more_horiz_icon(args.list, r, 20.0, fg, s),
            }

            if i == 3 && unread > 0 {
                let badge = snap_rect(Rect::new(r.right() - 16.0, r.y - 4.0, 20.0, 20.0), s);
                args.list.rounded_rect(badge, [10.0; 4], palette::ACCENT);
                let u_txt = if unread > 99 {
                    "99+".to_owned()
                } else {
                    unread.to_string()
                };
                draw_centered_text(args.list, args.text, badge, &u_txt, 10.5, palette::TEXT, s);
            }

            match i {
                0 => self.layout.dock_mic_rect = r,
                1 => self.layout.dock_deafen_rect = r,
                2 => self.layout.dock_camera_rect = r,
                3 => self.layout.dock_chat_rect = r,
                4 => self.layout.dock_more_rect = r,
                5 => self.layout.dock_hangup_rect = r,
                _ => {}
            }
            if let Some(action) = action {
                self.hits.push((node, r, action));
            }
        }
    }
}

fn find_screen_sharer(call: &ActiveCallState, frames: &[UiVideoFrame]) -> Option<(Uuid, String)> {
    if let Some(p) = call.participants.iter().find(|p| p.screen_sharing) {
        return Some((p.user_id, p.display_name.clone()));
    }
    for f in frames {
        if let VideoSlot::RemoteScreen(uid) = f.slot {
            let name = call
                .participants
                .iter()
                .find(|p| p.user_id == uid)
                .map_or_else(|| "участника".to_owned(), |p| p.display_name.clone());
            return Some((uid, name));
        }
    }
    None
}

fn find_participant_frame(
    frames: &[UiVideoFrame],
    user_id: Uuid,
    is_self: bool,
) -> Option<&UiVideoFrame> {
    if is_self {
        frames.iter().find(|f| f.slot == VideoSlot::LocalPreview)
    } else {
        frames.iter().find(|f| f.slot == VideoSlot::Remote(user_id))
    }
}

fn sharer_has_screen_audio(snapshot: &AppStateSnapshot, sharer_id: Uuid) -> bool {
    snapshot.active_call.as_ref().is_some_and(|call| {
        call.participants
            .iter()
            .any(|p| p.user_id == sharer_id && p.screen_audio_active)
    })
}

fn resolve_fullscreen_media<'a>(
    snapshot: &'a AppStateSnapshot,
    frames: &'a [UiVideoFrame],
    target: CallFullscreenTarget,
    me_id: Option<Uuid>,
) -> (Option<&'a UiVideoFrame>, String) {
    let call = snapshot.active_call.as_ref();
    match target {
        CallFullscreenTarget::ScreenShare(uid) => {
            let name = call
                .and_then(|c| c.participants.iter().find(|p| p.user_id == uid))
                .map_or("участника", |p| p.display_name.as_str());
            let frame = frames
                .iter()
                .find(|f| f.slot == VideoSlot::RemoteScreen(uid));
            (frame, format!("● LIVE · Экран {name}"))
        }
        CallFullscreenTarget::ParticipantVideo(uid) => {
            let is_self = Some(uid) == me_id;
            let name = if is_self {
                "Вы"
            } else {
                call.and_then(|c| c.participants.iter().find(|p| p.user_id == uid))
                    .map_or("Участник", |p| p.display_name.as_str())
            };
            let frame = find_participant_frame(frames, uid, is_self);
            (frame, name.to_owned())
        }
        CallFullscreenTarget::GenericLive => {
            if let Some(c) = call
                && let Some((uid, name)) = find_screen_sharer(c, frames)
            {
                let frame = frames
                    .iter()
                    .find(|f| f.slot == VideoSlot::RemoteScreen(uid));
                return (frame, format!("● LIVE · Экран {name}"));
            }
            (frames.first(), "● LIVE".to_owned())
        }
    }
}

fn format_call_header_subtitle(snapshot: &AppStateSnapshot) -> String {
    let elapsed = snapshot.active_call.as_ref().map_or_else(
        || "00:00".to_owned(),
        |c| {
            let secs = Utc::now()
                .signed_duration_since(c.started_at)
                .num_seconds()
                .max(0);
            format!("{:02}:{:02}", secs / 60, secs % 60)
        },
    );
    match local_rtt_ms(snapshot) {
        Some(ms) => format!("{elapsed} · {ms} мс"),
        None => elapsed,
    }
}

struct TileFooterSpec<'a> {
    tile: Rect,
    name: &'a str,
    ping_label: Option<&'a str>,
    ping_val: Option<u32>,
    muted: bool,
    s: f32,
}

fn draw_tile_footer(
    list: &mut DrawList,
    text: &mut TextSystem,
    icons: &mut IconRasterizer,
    spec: TileFooterSpec<'_>,
) {
    let TileFooterSpec {
        tile,
        name,
        ping_label,
        ping_val,
        muted,
        s,
    } = spec;
    let fy = (tile.bottom() - 32.0).round();
    let mic_r = snap_rect(Rect::new(tile.right() - 30.0, fy, 22.0, 22.0), s);
    let mic_bg = if muted {
        palette::ERROR.with_alpha(0.25)
    } else {
        palette::CODE_BG.with_alpha(0.75)
    };
    list.rounded_rect(mic_r, [6.0; 4], mic_bg);
    draw_icon(
        list,
        text,
        icons,
        if muted { Icon::MicOff } else { Icon::Mic },
        mic_r,
        13.0,
        if muted {
            palette::ERROR
        } else {
            palette::TEXT_SECONDARY
        },
    );

    let mut right_edge = mic_r.x - 4.0;
    if let Some(ping_txt) = ping_label {
        let pw = 48.0;
        let pr = snap_rect(
            Rect::new((right_edge - pw).max(tile.x + 60.0), fy, pw, 22.0),
            s,
        );
        list.rounded_rect(pr, [6.0; 4], palette::CODE_BG.with_alpha(0.78));
        let col = ping_val.map_or(palette::TEXT_SECONDARY, route_ping_color);
        draw_centered_text(list, text, pr, ping_txt, 10.5, col, s);
        right_edge = pr.x - 4.0;
    }

    let nw = (right_edge - tile.x - 8.0).max(36.0);
    let nr = snap_rect(Rect::new(tile.x + 8.0, fy, nw, 22.0), s);
    list.rounded_rect(nr, [6.0; 4], palette::CODE_BG.with_alpha(0.78));
    draw_left_text(
        list,
        text,
        Rect::new(nr.x + 6.0, nr.y, (nr.w - 12.0).max(20.0), nr.h),
        name,
        TextStyle::sans_bold(11.5, palette::TEXT),
        s,
    );
}

pub(super) fn draw_centered_text(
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

pub(super) fn draw_left_text(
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

pub(crate) fn fit_video_rect(
    bounds: Rect,
    frame_w: u32,
    frame_h: u32,
    rotation_deg: u16,
    scale: f32,
) -> Rect {
    if frame_w == 0 || frame_h == 0 || bounds.w <= 0.0 || bounds.h <= 0.0 {
        return bounds;
    }
    let quarter = matches!(rotation_deg % 360, 90 | 270);
    let (src_w, src_h) = if quarter {
        (frame_h as f32, frame_w as f32)
    } else {
        (frame_w as f32, frame_h as f32)
    };
    let ratio = (bounds.w / src_w).min(bounds.h / src_h);
    let fit_w = (src_w * ratio).min(bounds.w);
    let fit_h = (src_h * ratio).min(bounds.h);
    let fit_x = bounds.x + (bounds.w - fit_w) * 0.5;
    let fit_y = bounds.y + (bounds.h - fit_h) * 0.5;
    snap_rect(Rect::new(fit_x, fit_y, fit_w, fit_h), scale)
}

#[cfg(test)]
#[path = "call_tests.rs"]
mod tests;

#[cfg(test)]
mod wave7_tests {
    use super::*;

    #[test]
    fn test_call_open_chat_emits_select_chat_and_pushes_screen() {
        let mut screen = MobileCallScreen::new();
        let chat_id = Uuid::new_v4();
        let node = GestureNodeId(9001);
        screen.hits.push((
            node,
            Rect::new(0.0, 0.0, 48.0, 48.0),
            CallHitAction::OpenChat(chat_id),
        ));

        let out = screen.handle_tap(node, false);
        assert_eq!(out.push_screen, Some(ScreenId::Chat(chat_id)));
        assert!(out.commands.iter().any(|cmd| matches!(
            cmd,
            CoreCommand::SelectChat { chat_id: Some(id) } if *id == chat_id
        )));
    }
}
