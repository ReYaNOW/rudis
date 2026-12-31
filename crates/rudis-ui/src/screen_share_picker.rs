//! Vesktop-style screen-share picker modal (`Start` and live `Update` modes).

use rudis_core::traits::{
    ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution, ScreenShareConfig,
    ScreenSourceInfo, ScreenSourceKind,
};
use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::{Color, DrawList, Rect, palette};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};

use crate::scroll::ScrollState;
use crate::sidebar::{IconPillStyle, draw_icon_pill};
use crate::widgets::{
    Button, ButtonState, ButtonStyle, apply_pointer_cursor, draw_button, draw_card_with_fill,
    rect_contains, safe_scale, snap_dp, snap_rect,
};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiCursor, UiInputEvent, Viewport};

const MODAL_MAX_W: f32 = 560.0;
const MODAL_MIN_W: f32 = 340.0;
const MODAL_PAD_X: f32 = 20.0;
const HEADER_H: f32 = 50.0;
const FOOTER_H: f32 = 60.0;
const SECTION_GAP: f32 = 14.0;
const LABEL_H: f32 = 18.0;
const SEGMENT_H: f32 = 34.0;
const TAB_ROW_H: f32 = 32.0;
const SOURCE_LIST_H: f32 = 168.0;
const SOURCE_ROW_H: f32 = 42.0;
const SOURCE_ROW_GAP: f32 = 4.0;
const PORTAL_CARD_H: f32 = 82.0;
const HINT_H: f32 = 18.0;
const DROPDOWN_H: f32 = 36.0;
const DROPDOWN_ITEM_H: f32 = 34.0;
const ECHO_BANNER_H: f32 = 40.0;

/// Operating mode of `ScreenSharePickerModal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenSharePickerMode {
    Start,
    Update,
}

/// Active source-kind tab in `Start` mode (when not using Wayland portal).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScreenSourceTab {
    #[default]
    Windows,
    Monitors,
}

/// Selectable item inside the audio-source dropdown menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioMenuOption {
    WindowApp,
    System,
    None,
    AppStream(usize),
}

/// Hit-box for a single entry inside the audio-source dropdown menu.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioMenuItemLayout {
    pub kind: AudioMenuOption,
    pub rect: Rect,
    pub disabled: bool,
}

/// Recorded hit-boxes for the screen-share picker modal (used by input handling and headless tests).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScreenSharePickerLayout {
    pub card_rect: Rect,
    pub close_rect: Rect,
    pub tab_windows_rect: Rect,
    pub tab_monitors_rect: Rect,
    pub refresh_sources_rect: Rect,
    pub source_list_rect: Rect,
    pub source_rows: Vec<(String, Rect)>,
    pub portal_card_rect: Rect,
    pub res_720_rect: Rect,
    pub res_1080_rect: Rect,
    pub fps_30_rect: Rect,
    pub fps_60_rect: Rect,
    pub content_smooth_rect: Rect,
    pub content_clarity_rect: Rect,
    pub audio_dropdown_rect: Rect,
    pub audio_refresh_rect: Rect,
    pub audio_menu_rect: Rect,
    pub audio_menu_items: Vec<AudioMenuItemLayout>,
    pub echo_warning_rect: Rect,
    pub cancel_rect: Rect,
    pub submit_rect: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PickerTarget {
    Close,
    TabWindows,
    TabMonitors,
    RefreshSources,
    SourceRow(usize),
    Res720,
    Res1080,
    Fps30,
    Fps60,
    ContentSmooth,
    ContentClarity,
    AudioDropdown,
    AudioRefresh,
    AudioMenuItem(usize),
    Cancel,
    Submit,
}

/// Vesktop-style modal for starting or updating a screen share.
#[derive(Clone, Debug)]
pub struct ScreenSharePickerModal {
    mode: Option<ScreenSharePickerMode>,
    active_tab: ScreenSourceTab,
    selected_source_id: Option<String>,
    selected_source_kind: Option<ScreenSourceKind>,
    resolution: ScreenResolution,
    fps: ScreenFrameRate,
    content_type: ScreenContentType,
    audio_mode: ScreenAudioMode,
    audio_dropdown_open: bool,
    system_audio_excludes_self: bool,
    source_scroll: ScrollState,
    source_max_scroll: f32,
    hovered: Option<PickerTarget>,
    pressed: Option<PickerTarget>,
    pointer_pos: Option<(f32, f32)>,
    layout: ScreenSharePickerLayout,
}

impl Default for ScreenSharePickerModal {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenSharePickerModal {
    pub fn new() -> Self {
        Self {
            mode: None,
            active_tab: ScreenSourceTab::Windows,
            selected_source_id: None,
            selected_source_kind: None,
            resolution: ScreenResolution::default(),
            fps: ScreenFrameRate::default(),
            content_type: ScreenContentType::default(),
            audio_mode: ScreenAudioMode::None,
            audio_dropdown_open: false,
            system_audio_excludes_self: default_system_audio_excludes_self(),
            source_scroll: ScrollState::default(),
            source_max_scroll: 0.0,
            hovered: None,
            pressed: None,
            pointer_pos: None,
            layout: ScreenSharePickerLayout::default(),
        }
    }

    pub fn set_system_audio_excludes_self(&mut self, excludes_self: bool) {
        self.system_audio_excludes_self = excludes_self;
    }

    pub fn is_open(&self) -> bool {
        self.mode.is_some()
    }

    pub fn mode(&self) -> Option<ScreenSharePickerMode> {
        self.mode
    }

    pub fn active_tab(&self) -> ScreenSourceTab {
        self.active_tab
    }

    pub fn selected_source_id(&self) -> Option<&str> {
        self.selected_source_id.as_deref()
    }

    pub fn resolution(&self) -> ScreenResolution {
        self.resolution
    }

    pub fn fps(&self) -> ScreenFrameRate {
        self.fps
    }

    pub fn content_type(&self) -> ScreenContentType {
        self.content_type
    }

    pub fn audio_mode(&self) -> &ScreenAudioMode {
        &self.audio_mode
    }

    pub fn layout(&self) -> &ScreenSharePickerLayout {
        &self.layout
    }

    pub fn is_wayland_portal_mode(&self, snapshot: &AppStateSnapshot) -> bool {
        self.mode == Some(ScreenSharePickerMode::Start) && find_portal_source(snapshot).is_some()
    }

    pub fn echo_warning_visible(&self) -> bool {
        self.mode.is_some()
            && !self.system_audio_excludes_self
            && matches!(self.audio_mode, ScreenAudioMode::System)
    }

    pub fn is_app_audio_option_disabled(&self, snapshot: &AppStateSnapshot) -> bool {
        self.effective_source_kind(snapshot) != Some(ScreenSourceKind::Window)
    }

    pub fn can_submit(&self, snapshot: &AppStateSnapshot) -> bool {
        match self.mode {
            None => false,
            Some(ScreenSharePickerMode::Update) => snapshot
                .active_call
                .as_ref()
                .is_some_and(|c| c.local_screen_share.is_some()),
            Some(ScreenSharePickerMode::Start) => {
                if find_portal_source(snapshot).is_some() {
                    return true;
                }
                self.selected_source_id.as_deref().is_some_and(|id| {
                    snapshot
                        .screen_sources
                        .iter()
                        .any(|s| s.id == id && s.kind != ScreenSourceKind::Portal)
                })
            }
        }
    }

    pub fn open_start(&mut self, snapshot: &AppStateSnapshot) {
        let defaults = &snapshot.settings.screen_share_defaults;
        self.mode = Some(ScreenSharePickerMode::Start);
        self.active_tab = ScreenSourceTab::Windows;
        self.selected_source_id = None;
        self.selected_source_kind = None;
        self.resolution = defaults.resolution;
        self.fps = defaults.fps;
        self.content_type = defaults.content_type;
        self.audio_mode =
            if find_portal_source(snapshot).is_some() && self.system_audio_excludes_self {
                ScreenAudioMode::System
            } else {
                ScreenAudioMode::None
            };
        self.audio_dropdown_open = false;
        self.reset_scroll();
        self.hovered = None;
        self.pressed = None;
    }

    pub fn open_update(&mut self, snapshot: &AppStateSnapshot) {
        let Some(local) = snapshot
            .active_call
            .as_ref()
            .and_then(|c| c.local_screen_share.as_ref())
        else {
            return;
        };
        self.mode = Some(ScreenSharePickerMode::Update);
        self.selected_source_id = Some(local.config.source_id.clone());
        self.selected_source_kind = Some(local.config.source_kind);
        self.resolution = local.config.resolution;
        self.fps = local.config.fps;
        self.content_type = local.config.content_type;
        self.audio_mode = local.config.audio_mode.clone();
        self.audio_dropdown_open = false;
        self.hovered = None;
        self.pressed = None;
    }

    pub fn close(&mut self) {
        self.mode = None;
        self.audio_dropdown_open = false;
        self.hovered = None;
        self.pressed = None;
        self.layout = ScreenSharePickerLayout::default();
    }

    pub fn sync_from_snapshot(&mut self, snapshot: &AppStateSnapshot) {
        let Some(mode) = self.mode else {
            return;
        };
        let Some(call) = snapshot.active_call.as_ref() else {
            self.close();
            return;
        };
        if (mode == ScreenSharePickerMode::Start && call.local_screen_share.is_some())
            || (mode == ScreenSharePickerMode::Update && call.local_screen_share.is_none())
        {
            self.close();
            return;
        }
        if mode == ScreenSharePickerMode::Start
            && let Some(selected_id) = self.selected_source_id.as_deref()
            && !snapshot.screen_sources.iter().any(|s| s.id == selected_id)
        {
            self.selected_source_id = None;
            self.selected_source_kind = None;
        }
    }

    pub fn tick_animations(&mut self, dt_secs: f32) -> bool {
        self.is_open() && self.source_scroll.update(dt_secs)
    }

    pub fn has_active_animations(&self) -> bool {
        self.is_open() && !self.source_scroll.is_settled()
    }

    pub fn settle_animations(&mut self) {
        self.source_scroll.current = self.source_scroll.target;
        self.source_scroll.velocity = 0.0;
    }

    pub fn desired_cursor(&self, pointer: Option<(f32, f32)>) -> UiCursor {
        let mut cursor = UiCursor::Default;
        if let Some((x, y)) = pointer
            && self.is_open()
            && let Some(target) = self.hit_test(x, y)
        {
            let disabled = matches!(target, PickerTarget::AudioMenuItem(idx) if self
                .layout
                .audio_menu_items
                .get(idx)
                .is_some_and(|i| i.disabled));
            apply_pointer_cursor(
                Rect::new(x - 1.0, y - 1.0, 2.0, 2.0),
                Some((x, y)),
                !disabled,
                &mut cursor,
            );
        }
        cursor
    }

    pub fn handle_event(
        &mut self,
        event: &UiInputEvent,
        snapshot: &AppStateSnapshot,
        vp: Viewport,
    ) -> Vec<UiAction> {
        if !self.is_open() {
            return Vec::new();
        }
        let mut actions = Vec::new();
        self.compute_layout(snapshot, vp);

        match event {
            UiInputEvent::KeyDown {
                key: KeyCode::Escape,
                ..
            } => {
                if self.audio_dropdown_open {
                    self.audio_dropdown_open = false;
                } else {
                    self.close();
                }
            }
            UiInputEvent::MouseMove { x_dp, y_dp } if x_dp.is_finite() && y_dp.is_finite() => {
                self.pointer_pos = Some((*x_dp, *y_dp));
                self.hovered = self.hit_test(*x_dp, *y_dp);
            }
            UiInputEvent::Scroll {
                delta_y_dp,
                x_dp,
                y_dp,
                ..
            } if delta_y_dp.is_finite()
                && !self.audio_dropdown_open
                && rect_contains(self.layout.source_list_rect, *x_dp, *y_dp) =>
            {
                self.source_scroll.target -= *delta_y_dp;
                self.source_scroll.clamp_target(0.0, self.source_max_scroll);
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Pressed,
                x_dp,
                y_dp,
                ..
            } if x_dp.is_finite() && y_dp.is_finite() => {
                self.pointer_pos = Some((*x_dp, *y_dp));
                let hit = self.hit_test(*x_dp, *y_dp);
                if self.audio_dropdown_open {
                    if !rect_contains(self.layout.audio_menu_rect, *x_dp, *y_dp)
                        && !rect_contains(self.layout.audio_dropdown_rect, *x_dp, *y_dp)
                    {
                        self.audio_dropdown_open = false;
                        self.pressed = None;
                        return actions;
                    }
                } else if !rect_contains(self.layout.card_rect, *x_dp, *y_dp) {
                    self.close();
                    return actions;
                }
                self.pressed = hit;
            }
            UiInputEvent::MouseButton {
                button: MouseButtonKind::Left,
                state: ElementState::Released,
                x_dp,
                y_dp,
                ..
            } if x_dp.is_finite() && y_dp.is_finite() => {
                self.pointer_pos = Some((*x_dp, *y_dp));
                let was_pressed = self.pressed.take();
                let hit = self.hit_test(*x_dp, *y_dp);
                self.hovered = hit;
                if let (Some(p), Some(h)) = (was_pressed, hit)
                    && p == h
                {
                    self.activate_target(h, snapshot, &mut actions);
                }
            }
            _ => {}
        }
        actions
    }

    pub fn render(
        &mut self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        vp: Viewport,
    ) {
        if !self.is_open() {
            return;
        }
        let scale = safe_scale(vp.scale);
        self.compute_layout(snapshot, vp);
        let layout = self.layout.clone();

        list.rect(
            Rect::new(0.0, 0.0, vp.width_dp(), vp.height_dp()),
            Color::hex(0x0B0C10).with_alpha(0.62),
        );
        draw_card_with_fill(
            list,
            layout.card_rect,
            12.0,
            palette::BG,
            palette::BORDER,
            scale,
        );

        self.render_header(list, ts, icons, &layout, scale);
        if self.mode == Some(ScreenSharePickerMode::Start) {
            if let Some(portal) = find_portal_source(snapshot) {
                self.render_portal_card(list, ts, icons, portal, &layout, scale);
            } else {
                self.render_source_picker(list, ts, icons, snapshot, &layout, scale);
            }
        }
        self.render_quality_section(list, ts, &layout, scale);
        self.render_audio_section(list, ts, icons, snapshot, &layout, scale);
        self.render_footer(list, ts, icons, snapshot, &layout, scale);
        if self.audio_dropdown_open {
            self.render_audio_dropdown_menu(list, ts, icons, snapshot, &layout, scale);
        }
    }

    fn reset_scroll(&mut self) {
        self.source_scroll.current = 0.0;
        self.source_scroll.target = 0.0;
        self.source_scroll.velocity = 0.0;
    }

    fn effective_source_kind(&self, snapshot: &AppStateSnapshot) -> Option<ScreenSourceKind> {
        match self.mode {
            None => None,
            Some(ScreenSharePickerMode::Update) => self.selected_source_kind.or_else(|| {
                snapshot
                    .active_call
                    .as_ref()
                    .and_then(|c| c.local_screen_share.as_ref())
                    .map(|l| l.config.source_kind)
            }),
            Some(ScreenSharePickerMode::Start) => {
                if find_portal_source(snapshot).is_some() {
                    return Some(ScreenSourceKind::Portal);
                }
                self.selected_source_kind.or_else(|| {
                    let id = self.selected_source_id.as_deref()?;
                    snapshot
                        .screen_sources
                        .iter()
                        .find(|s| s.id == id)
                        .map(|s| s.kind)
                })
            }
        }
    }

    fn selected_window_source<'a>(
        &self,
        snapshot: &'a AppStateSnapshot,
    ) -> Option<&'a ScreenSourceInfo> {
        let id = self.selected_source_id.as_deref()?;
        snapshot
            .screen_sources
            .iter()
            .find(|s| s.id == id && s.kind == ScreenSourceKind::Window)
    }

    fn filtered_sources<'a>(&self, snapshot: &'a AppStateSnapshot) -> Vec<&'a ScreenSourceInfo> {
        let target_kind = match self.active_tab {
            ScreenSourceTab::Windows => ScreenSourceKind::Window,
            ScreenSourceTab::Monitors => ScreenSourceKind::Monitor,
        };
        snapshot
            .screen_sources
            .iter()
            .filter(|s| s.kind == target_kind)
            .collect()
    }

    fn apply_default_audio_for_source(
        &mut self,
        source: &ScreenSourceInfo,
        snapshot: &AppStateSnapshot,
    ) {
        self.audio_mode = match source.kind {
            ScreenSourceKind::Window => build_window_app_audio(source, snapshot),
            ScreenSourceKind::Monitor | ScreenSourceKind::Portal => {
                if self.system_audio_excludes_self {
                    ScreenAudioMode::System
                } else {
                    ScreenAudioMode::None
                }
            }
        };
    }

    fn activate_target(
        &mut self,
        target: PickerTarget,
        snapshot: &AppStateSnapshot,
        actions: &mut Vec<UiAction>,
    ) {
        match target {
            PickerTarget::Close | PickerTarget::Cancel => self.close(),
            PickerTarget::TabWindows => self.switch_tab(ScreenSourceTab::Windows),
            PickerTarget::TabMonitors => self.switch_tab(ScreenSourceTab::Monitors),
            PickerTarget::RefreshSources | PickerTarget::AudioRefresh => {
                actions.push(UiAction::Core(CoreCommand::RefreshScreenSources));
            }
            PickerTarget::SourceRow(idx) => {
                let sources = self.filtered_sources(snapshot);
                if let Some(source) = sources.get(idx) {
                    let changed = self.selected_source_id.as_deref() != Some(source.id.as_str());
                    self.selected_source_id = Some(source.id.clone());
                    self.selected_source_kind = Some(source.kind);
                    if changed {
                        self.apply_default_audio_for_source(source, snapshot);
                    }
                    self.audio_dropdown_open = false;
                }
            }
            PickerTarget::Res720 => self.resolution = ScreenResolution::P720,
            PickerTarget::Res1080 => self.resolution = ScreenResolution::P1080,
            PickerTarget::Fps30 => self.fps = ScreenFrameRate::Fps30,
            PickerTarget::Fps60 => self.fps = ScreenFrameRate::Fps60,
            PickerTarget::ContentSmooth => self.content_type = ScreenContentType::Smoothness,
            PickerTarget::ContentClarity => self.content_type = ScreenContentType::Clarity,
            PickerTarget::AudioDropdown => self.audio_dropdown_open = !self.audio_dropdown_open,
            PickerTarget::AudioMenuItem(idx) => self.select_audio_item(idx, snapshot),
            PickerTarget::Submit => self.submit(snapshot, actions),
        }
    }

    fn switch_tab(&mut self, tab: ScreenSourceTab) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.reset_scroll();
            self.audio_dropdown_open = false;
        }
    }

    fn select_audio_item(&mut self, idx: usize, snapshot: &AppStateSnapshot) {
        let Some(item) = self.layout.audio_menu_items.get(idx).copied() else {
            return;
        };
        if item.disabled {
            return;
        }
        match item.kind {
            AudioMenuOption::None => self.audio_mode = ScreenAudioMode::None,
            AudioMenuOption::System => self.audio_mode = ScreenAudioMode::System,
            AudioMenuOption::WindowApp => {
                if let Some(win) = self.selected_window_source(snapshot) {
                    self.audio_mode = build_window_app_audio(win, snapshot);
                } else if self.mode == Some(ScreenSharePickerMode::Update)
                    && let Some(local) = snapshot
                        .active_call
                        .as_ref()
                        .and_then(|c| c.local_screen_share.as_ref())
                    && local.config.source_kind == ScreenSourceKind::Window
                {
                    self.audio_mode = match &local.config.audio_mode {
                        ScreenAudioMode::Application { .. } => local.config.audio_mode.clone(),
                        _ => ScreenAudioMode::Application {
                            pid: None,
                            stream_id: None,
                            label: None,
                        },
                    };
                }
            }
            AudioMenuOption::AppStream(stream_idx) => {
                if let Some(stream) = snapshot.screen_audio_sources.get(stream_idx) {
                    self.audio_mode = ScreenAudioMode::Application {
                        pid: stream.pid,
                        stream_id: stream.stream_id.clone().or_else(|| Some(stream.id.clone())),
                        label: Some(stream.label.clone()),
                    };
                }
            }
        }
        self.audio_dropdown_open = false;
    }

    fn submit(&mut self, snapshot: &AppStateSnapshot, actions: &mut Vec<UiAction>) {
        if !self.can_submit(snapshot) {
            return;
        }
        match self.mode {
            Some(ScreenSharePickerMode::Start) => {
                let Some((source_id, source_kind)) = find_portal_source(snapshot)
                    .map(|p| (p.id.clone(), ScreenSourceKind::Portal))
                    .or_else(|| {
                        let id = self.selected_source_id.as_deref()?;
                        snapshot
                            .screen_sources
                            .iter()
                            .find(|s| s.id == id)
                            .map(|s| (s.id.clone(), s.kind))
                    })
                else {
                    return;
                };
                actions.push(UiAction::Core(CoreCommand::StartScreenShare(
                    ScreenShareConfig {
                        source_id,
                        source_kind,
                        resolution: self.resolution,
                        fps: self.fps,
                        content_type: self.content_type,
                        audio_mode: self.audio_mode.clone(),
                    },
                )));
                self.close();
            }
            Some(ScreenSharePickerMode::Update) => {
                actions.push(UiAction::Core(CoreCommand::UpdateScreenShare {
                    resolution: self.resolution,
                    fps: self.fps,
                    content_type: self.content_type,
                    audio_mode: self.audio_mode.clone(),
                }));
                self.close();
            }
            None => {}
        }
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<PickerTarget> {
        let l = &self.layout;
        if self.audio_dropdown_open {
            for (idx, item) in l.audio_menu_items.iter().enumerate() {
                if rect_contains(item.rect, x, y) {
                    return Some(PickerTarget::AudioMenuItem(idx));
                }
            }
            return rect_contains(l.audio_dropdown_rect, x, y)
                .then_some(PickerTarget::AudioDropdown);
        }
        if rect_contains(l.source_list_rect, x, y) {
            for (idx, (_, rect)) in l.source_rows.iter().enumerate() {
                if rect_contains(*rect, x, y) {
                    return Some(PickerTarget::SourceRow(idx));
                }
            }
        }
        let targets = [
            (l.close_rect, PickerTarget::Close),
            (l.tab_windows_rect, PickerTarget::TabWindows),
            (l.tab_monitors_rect, PickerTarget::TabMonitors),
            (l.refresh_sources_rect, PickerTarget::RefreshSources),
            (l.res_720_rect, PickerTarget::Res720),
            (l.res_1080_rect, PickerTarget::Res1080),
            (l.fps_30_rect, PickerTarget::Fps30),
            (l.fps_60_rect, PickerTarget::Fps60),
            (l.content_smooth_rect, PickerTarget::ContentSmooth),
            (l.content_clarity_rect, PickerTarget::ContentClarity),
            (l.audio_refresh_rect, PickerTarget::AudioRefresh),
            (l.audio_dropdown_rect, PickerTarget::AudioDropdown),
            (l.cancel_rect, PickerTarget::Cancel),
            (l.submit_rect, PickerTarget::Submit),
        ];
        targets
            .into_iter()
            .find_map(|(r, t)| rect_contains(r, x, y).then_some(t))
    }

    fn compute_layout(&mut self, snapshot: &AppStateSnapshot, vp: Viewport) {
        let s = safe_scale(vp.scale);
        let mut l = ScreenSharePickerLayout::default();
        let card_w = (vp.width_dp() - 32.0).clamp(MODAL_MIN_W, MODAL_MAX_W);
        let is_start = self.mode == Some(ScreenSharePickerMode::Start);
        let is_portal = self.is_wayland_portal_mode(snapshot);
        let show_echo = self.echo_warning_visible();

        let source_h = if !is_start {
            0.0
        } else if is_portal {
            PORTAL_CARD_H + SECTION_GAP
        } else {
            TAB_ROW_H + 8.0 + SOURCE_LIST_H + SECTION_GAP
        };
        let quality_h =
            (LABEL_H + 6.0 + SEGMENT_H) * 2.0 + SECTION_GAP + 6.0 + HINT_H + SECTION_GAP;
        let audio_h =
            LABEL_H + 6.0 + DROPDOWN_H + if show_echo { 8.0 + ECHO_BANNER_H } else { 0.0 };
        let card_h = (HEADER_H + 16.0 + source_h + quality_h + audio_h + 16.0 + FOOTER_H)
            .min((vp.height_dp() - 32.0).max(280.0));

        l.card_rect = srect(
            ((vp.width_dp() - card_w) * 0.5).max(16.0),
            ((vp.height_dp() - card_h) * 0.5).max(16.0),
            card_w,
            card_h,
            s,
        );
        let ix = snap_dp(l.card_rect.x + MODAL_PAD_X, s);
        let iw = snap_dp(l.card_rect.w - MODAL_PAD_X * 2.0, s);
        l.close_rect = srect(
            l.card_rect.right() - MODAL_PAD_X - 28.0,
            l.card_rect.y + (HEADER_H - 28.0) * 0.5,
            28.0,
            28.0,
            s,
        );

        let mut cy = snap_dp(l.card_rect.y + HEADER_H + 16.0, s);
        if is_start {
            if is_portal {
                l.portal_card_rect = srect(ix, cy, iw, PORTAL_CARD_H, s);
                l.refresh_sources_rect = srect(
                    l.portal_card_rect.right() - 116.0,
                    l.portal_card_rect.y + (PORTAL_CARD_H - 30.0) * 0.5,
                    104.0,
                    30.0,
                    s,
                );
                cy = snap_dp(cy + PORTAL_CARD_H + SECTION_GAP, s);
            } else {
                l.tab_windows_rect = srect(ix, cy, 104.0, TAB_ROW_H, s);
                l.tab_monitors_rect = srect(ix + 112.0, cy, 104.0, TAB_ROW_H, s);
                l.refresh_sources_rect = srect(ix + iw - 112.0, cy, 112.0, TAB_ROW_H, s);
                cy = snap_dp(cy + TAB_ROW_H + 8.0, s);

                let list_rect = srect(ix, cy, iw, SOURCE_LIST_H, s);
                l.source_list_rect = list_rect;
                let sources = self.filtered_sources(snapshot);
                let content_h = if sources.is_empty() {
                    0.0
                } else {
                    sources.len() as f32 * SOURCE_ROW_H
                        + sources.len().saturating_sub(1) as f32 * SOURCE_ROW_GAP
                        + 12.0
                };
                self.source_max_scroll = (content_h - list_rect.h).max(0.0);
                self.source_scroll.clamp_target(0.0, self.source_max_scroll);
                self.source_scroll
                    .clamp_current(0.0, self.source_max_scroll);
                let scroll_y = snap_dp(self.source_scroll.current, s);
                let row_w = snap_dp(list_rect.w - 12.0, s);
                for (idx, src) in sources.iter().enumerate() {
                    let ry =
                        list_rect.y + 6.0 + idx as f32 * (SOURCE_ROW_H + SOURCE_ROW_GAP) - scroll_y;
                    l.source_rows.push((
                        src.id.clone(),
                        srect(list_rect.x + 6.0, ry, row_w, SOURCE_ROW_H, s),
                    ));
                }
                cy = snap_dp(cy + SOURCE_LIST_H + SECTION_GAP, s);
            }
        }

        let col_w = snap_dp((iw - 12.0) * 0.5, s);
        let seg_y = snap_dp(cy + LABEL_H + 6.0, s);
        let half_col = snap_dp((col_w - 4.0) * 0.5, s);
        l.res_720_rect = srect(ix, seg_y, half_col, SEGMENT_H, s);
        l.res_1080_rect = srect(
            ix + half_col + 4.0,
            seg_y,
            col_w - half_col - 4.0,
            SEGMENT_H,
            s,
        );
        let rx = snap_dp(ix + col_w + 12.0, s);
        l.fps_30_rect = srect(rx, seg_y, half_col, SEGMENT_H, s);
        l.fps_60_rect = srect(
            rx + half_col + 4.0,
            seg_y,
            col_w - half_col - 4.0,
            SEGMENT_H,
            s,
        );
        cy = snap_dp(seg_y + SEGMENT_H + SECTION_GAP, s);

        let ct_y = snap_dp(cy + LABEL_H + 6.0, s);
        let ct_half = snap_dp((iw - 6.0) * 0.5, s);
        l.content_smooth_rect = srect(ix, ct_y, ct_half, SEGMENT_H, s);
        l.content_clarity_rect = srect(ix + ct_half + 6.0, ct_y, iw - ct_half - 6.0, SEGMENT_H, s);
        cy = snap_dp(ct_y + SEGMENT_H + 6.0 + HINT_H + SECTION_GAP, s);

        l.audio_refresh_rect = srect(ix + iw - 104.0, cy - 3.0, 104.0, 24.0, s);
        let dd_y = snap_dp(cy + LABEL_H + 6.0, s);
        l.audio_dropdown_rect = srect(ix, dd_y, iw, DROPDOWN_H, s);
        if show_echo {
            l.echo_warning_rect = srect(ix, dd_y + DROPDOWN_H + 8.0, iw, ECHO_BANNER_H, s);
        }

        if self.audio_dropdown_open {
            let mut items = Vec::with_capacity(3 + snapshot.screen_audio_sources.len());
            items.push((
                AudioMenuOption::WindowApp,
                self.is_app_audio_option_disabled(snapshot),
            ));
            items.push((AudioMenuOption::System, false));
            items.push((AudioMenuOption::None, false));
            for idx in 0..snapshot.screen_audio_sources.len() {
                items.push((AudioMenuOption::AppStream(idx), false));
            }
            let menu_h = items.len() as f32 * DROPDOWN_ITEM_H + 8.0;
            let below_y = snap_dp(l.audio_dropdown_rect.bottom() + 4.0, s);
            let menu_y = if below_y + menu_h <= vp.height_dp() - 8.0 {
                below_y
            } else {
                snap_dp((l.audio_dropdown_rect.y - menu_h - 4.0).max(8.0), s)
            };
            l.audio_menu_rect = srect(l.audio_dropdown_rect.x, menu_y, iw, menu_h, s);
            for (idx, (kind, disabled)) in items.into_iter().enumerate() {
                l.audio_menu_items.push(AudioMenuItemLayout {
                    kind,
                    rect: srect(
                        l.audio_menu_rect.x + 4.0,
                        menu_y + 4.0 + idx as f32 * DROPDOWN_ITEM_H,
                        iw - 8.0,
                        DROPDOWN_ITEM_H,
                        s,
                    ),
                    disabled,
                });
            }
        }

        let btn_y = l.card_rect.bottom() - FOOTER_H + (FOOTER_H - 36.0) * 0.5;
        l.submit_rect = srect(
            l.card_rect.right() - MODAL_PAD_X - 136.0,
            btn_y,
            136.0,
            36.0,
            s,
        );
        l.cancel_rect = srect(l.submit_rect.x - 110.0, btn_y, 100.0, 36.0, s);
        self.layout = l;
    }

    fn render_header(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        let title = match self.mode {
            Some(ScreenSharePickerMode::Update) => "Настройки эфира",
            _ => "Демонстрация экрана",
        };
        let icon_r = srect(
            l.card_rect.x + MODAL_PAD_X,
            l.card_rect.y + (HEADER_H - 18.0) * 0.5,
            18.0,
            18.0,
            s,
        );
        ts.draw_icon(list, icons, Icon::Monitor, icon_r, palette::ACCENT_FOCUS);
        let tx = snap_dp(icon_r.right() + 10.0, s);
        draw_text_vcenter(
            list,
            ts,
            title,
            TextStyle::sans_bold(16.0, palette::TEXT),
            Rect::new(
                tx,
                l.card_rect.y,
                (l.close_rect.x - tx - 8.0).max(60.0),
                HEADER_H,
            ),
            s,
        );
        let hov = self.hovered == Some(PickerTarget::Close);
        let prs = self.pressed == Some(PickerTarget::Close);
        draw_icon_pill(
            list,
            ts,
            icons,
            l.close_rect,
            Icon::Close,
            IconPillStyle {
                hovered: hov,
                pressed: prs,
                color: if hov || prs {
                    palette::TEXT
                } else {
                    palette::TEXT_SECONDARY
                },
            },
        );
        list.rect(
            srect(
                l.card_rect.x,
                l.card_rect.y + HEADER_H - 1.0,
                l.card_rect.w,
                1.0,
                s,
            ),
            palette::BORDER,
        );
    }

    fn render_portal_card(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        portal: &ScreenSourceInfo,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        draw_card_with_fill(
            list,
            l.portal_card_rect,
            8.0,
            palette::SURFACE,
            palette::BORDER,
            s,
        );
        let icon_r = srect(
            l.portal_card_rect.x + 14.0,
            l.portal_card_rect.y + 16.0,
            20.0,
            20.0,
            s,
        );
        ts.draw_icon(list, icons, Icon::Monitor, icon_r, palette::ACCENT_FOCUS);
        let tx = snap_dp(icon_r.right() + 12.0, s);
        let tw = (l.refresh_sources_rect.x - tx - 10.0).max(120.0);
        let heading = if portal.title.trim().is_empty() {
            "Системный выбор Wayland"
        } else {
            portal.title.as_str()
        };
        draw_text_at(
            list,
            ts,
            heading,
            TextStyle::sans_bold(13.5, palette::TEXT),
            Rect::new(tx, l.portal_card_rect.y + 12.0, tw, 20.0),
            s,
        );
        draw_text_at(
            list,
            ts,
            "Окно или экран выбираются в системном диалоге Wayland после нажатия «Начать эфир».",
            TextStyle::sans(12.0, palette::TEXT_SECONDARY),
            Rect::new(tx, l.portal_card_rect.y + 34.0, tw, 40.0),
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            l.refresh_sources_rect,
            Button {
                label: "Обновить",
                icon: Some(Icon::Refresh),
                style: ButtonStyle::Secondary,
                state: self.btn_state(PickerTarget::RefreshSources, false),
            },
            s,
        );
    }

    fn render_source_picker(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        draw_segment_button(
            list,
            ts,
            l.tab_windows_rect,
            "Окна",
            self.active_tab == ScreenSourceTab::Windows,
            self.hovered == Some(PickerTarget::TabWindows),
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.tab_monitors_rect,
            "Экраны",
            self.active_tab == ScreenSourceTab::Monitors,
            self.hovered == Some(PickerTarget::TabMonitors),
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            l.refresh_sources_rect,
            Button {
                label: "Обновить",
                icon: Some(Icon::Refresh),
                style: ButtonStyle::Secondary,
                state: self.btn_state(PickerTarget::RefreshSources, false),
            },
            s,
        );
        draw_card_with_fill(
            list,
            l.source_list_rect,
            8.0,
            palette::CODE_BG,
            palette::BORDER,
            s,
        );

        let sources = self.filtered_sources(snapshot);
        if sources.is_empty() {
            let msg = match self.active_tab {
                ScreenSourceTab::Windows => "Нет доступных окон. Нажмите «Обновить».",
                ScreenSourceTab::Monitors => "Нет доступных экранов. Нажмите «Обновить».",
            };
            let para = layout_para(
                ts,
                msg,
                TextStyle::sans(13.0, palette::TEXT_MUTED),
                (l.source_list_rect.w - 24.0).max(80.0),
                s,
            );
            let tx = snap_dp(
                l.source_list_rect.x + (l.source_list_rect.w - para_width_dp(&para, s)) * 0.5,
                s,
            );
            let ty = snap_dp(
                l.source_list_rect.y + (l.source_list_rect.h - para.height_px() as f32 / s) * 0.5,
                s,
            );
            ts.draw_paragraph(list, &para, tx, ty);
            return;
        }

        list.push_clip(l.source_list_rect);
        for (idx, src) in sources.iter().enumerate() {
            let Some((_, row_r)) = l.source_rows.get(idx) else {
                continue;
            };
            if row_r.bottom() < l.source_list_rect.y || row_r.y > l.source_list_rect.bottom() {
                continue;
            }
            let selected = self.selected_source_id.as_deref() == Some(src.id.as_str());
            let fill = if selected {
                palette::ACCENT.with_alpha(0.28)
            } else if self.hovered == Some(PickerTarget::SourceRow(idx)) {
                palette::SURFACE
            } else {
                palette::SURFACE.with_alpha(0.55)
            };
            list.rounded_rect(*row_r, [6.0; 4], fill);
            if selected {
                list.rounded_rect_border(*row_r, [6.0; 4], 1.0, palette::ACCENT_FOCUS);
            }

            let meta = if src.width > 0 && src.height > 0 {
                format!("{}×{}", src.width, src.height)
            } else if src.is_primary {
                "Основной".to_string()
            } else {
                String::new()
            };
            let meta_w = if meta.is_empty() { 0.0 } else { 80.0 };
            let title_w = (row_r.w - 20.0 - meta_w).max(60.0);
            let sub = src
                .app_name
                .as_deref()
                .filter(|v| !v.is_empty())
                .or(src.is_primary.then_some("Основной экран"));
            if let Some(sub_txt) = sub {
                draw_text_at(
                    list,
                    ts,
                    &src.title,
                    TextStyle::sans(13.0, palette::TEXT),
                    Rect::new(row_r.x + 10.0, row_r.y + 5.0, title_w, 18.0),
                    s,
                );
                draw_text_at(
                    list,
                    ts,
                    sub_txt,
                    TextStyle::sans(11.0, palette::TEXT_MUTED),
                    Rect::new(row_r.x + 10.0, row_r.y + 22.0, title_w, 16.0),
                    s,
                );
            } else {
                draw_text_vcenter(
                    list,
                    ts,
                    &src.title,
                    TextStyle::sans(13.0, palette::TEXT),
                    Rect::new(row_r.x + 10.0, row_r.y, title_w, row_r.h),
                    s,
                );
            }
            if !meta.is_empty() {
                let mp = layout_para(
                    ts,
                    &meta,
                    TextStyle::sans(11.5, palette::TEXT_SECONDARY),
                    meta_w,
                    s,
                );
                let mx = snap_dp(row_r.right() - 10.0 - para_width_dp(&mp, s), s);
                let my = snap_dp(row_r.y + (row_r.h - mp.height_px() as f32 / s) * 0.5, s);
                ts.draw_paragraph(list, &mp, mx, my);
            }
        }
        list.pop_clip();
    }

    fn render_quality_section(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        draw_section_label(
            list,
            ts,
            "Разрешение",
            l.res_720_rect.x,
            l.res_720_rect.y - LABEL_H - 6.0,
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.res_720_rect,
            "720p",
            self.resolution == ScreenResolution::P720,
            self.hovered == Some(PickerTarget::Res720),
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.res_1080_rect,
            "1080p",
            self.resolution == ScreenResolution::P1080,
            self.hovered == Some(PickerTarget::Res1080),
            s,
        );

        draw_section_label(
            list,
            ts,
            "Частота кадров",
            l.fps_30_rect.x,
            l.fps_30_rect.y - LABEL_H - 6.0,
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.fps_30_rect,
            "30 FPS",
            self.fps == ScreenFrameRate::Fps30,
            self.hovered == Some(PickerTarget::Fps30),
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.fps_60_rect,
            "60 FPS",
            self.fps == ScreenFrameRate::Fps60,
            self.hovered == Some(PickerTarget::Fps60),
            s,
        );

        draw_section_label(
            list,
            ts,
            "Тип контента",
            l.content_smooth_rect.x,
            l.content_smooth_rect.y - LABEL_H - 6.0,
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.content_smooth_rect,
            "Плавность (игры)",
            self.content_type == ScreenContentType::Smoothness,
            self.hovered == Some(PickerTarget::ContentSmooth),
            s,
        );
        draw_segment_button(
            list,
            ts,
            l.content_clarity_rect,
            "Чёткость (текст)",
            self.content_type == ScreenContentType::Clarity,
            self.hovered == Some(PickerTarget::ContentClarity),
            s,
        );

        let hint = match self.content_type {
            ScreenContentType::Smoothness => {
                "Приоритет стабильного FPS в играх и динамичном видео."
            }
            ScreenContentType::Clarity => "Приоритет чёткости текста, кода и интерфейса.",
        };
        draw_text_at(
            list,
            ts,
            hint,
            TextStyle::sans(11.5, palette::TEXT_MUTED),
            Rect::new(
                l.content_smooth_rect.x,
                l.content_smooth_rect.bottom() + 6.0,
                (l.card_rect.w - MODAL_PAD_X * 2.0).max(120.0),
                HINT_H,
            ),
            s,
        );
    }

    fn render_audio_section(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        draw_section_label(
            list,
            ts,
            "Источник звука",
            l.audio_dropdown_rect.x,
            l.audio_dropdown_rect.y - LABEL_H - 6.0,
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            l.audio_refresh_rect,
            Button {
                label: "Обновить",
                icon: Some(Icon::Refresh),
                style: ButtonStyle::Ghost,
                state: self.btn_state(PickerTarget::AudioRefresh, false),
            },
            s,
        );

        let dd = l.audio_dropdown_rect;
        let fill = if self.audio_dropdown_open || self.hovered == Some(PickerTarget::AudioDropdown)
        {
            palette::SURFACE
        } else {
            palette::CODE_BG
        };
        list.rounded_rect(dd, [6.0; 4], fill);
        list.rounded_rect_border(
            dd,
            [6.0; 4],
            1.0,
            if self.audio_dropdown_open {
                palette::ACCENT_FOCUS
            } else {
                palette::BORDER
            },
        );
        let vol_r = srect(dd.x + 10.0, dd.y + (dd.h - 15.0) * 0.5, 15.0, 15.0, s);
        ts.draw_icon(list, icons, Icon::Volume, vol_r, palette::TEXT_SECONDARY);
        let label = format_audio_mode_label(&self.audio_mode, snapshot);
        draw_text_vcenter(
            list,
            ts,
            &label,
            TextStyle::sans(13.0, palette::TEXT),
            Rect::new(vol_r.right() + 8.0, dd.y, (dd.w - 54.0).max(60.0), dd.h),
            s,
        );
        let chev_r = srect(dd.right() - 24.0, dd.y + (dd.h - 14.0) * 0.5, 14.0, 14.0, s);
        ts.draw_icon(list, icons, Icon::Chevd, chev_r, palette::TEXT_SECONDARY);

        if self.echo_warning_visible() && l.echo_warning_rect.h > 0.0 {
            let warn = l.echo_warning_rect;
            list.rounded_rect(warn, [6.0; 4], palette::WARNING.with_alpha(0.16));
            list.rounded_rect_border(warn, [6.0; 4], 1.0, palette::WARNING.with_alpha(0.55));
            let alert_r = srect(warn.x + 10.0, warn.y + (warn.h - 15.0) * 0.5, 15.0, 15.0, s);
            ts.draw_icon(list, icons, Icon::Alert, alert_r, palette::WARNING);
            draw_text_vcenter(
                list,
                ts,
                "Общий звук системы на Linux может создавать эхо (включает голоса собеседников).",
                TextStyle::sans(11.5, palette::WARNING),
                Rect::new(
                    alert_r.right() + 8.0,
                    warn.y,
                    (warn.w - 38.0).max(80.0),
                    warn.h,
                ),
                s,
            );
        }
    }

    fn render_audio_dropdown_menu(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        draw_card_with_fill(
            list,
            l.audio_menu_rect,
            8.0,
            palette::SURFACE,
            palette::BORDER,
            s,
        );
        for (idx, item) in l.audio_menu_items.iter().enumerate() {
            let active = self.is_audio_menu_option_active(item.kind, snapshot);
            if active {
                list.rounded_rect(item.rect, [5.0; 4], palette::ACCENT.with_alpha(0.24));
            } else if self.hovered == Some(PickerTarget::AudioMenuItem(idx)) && !item.disabled {
                list.rounded_rect(item.rect, [5.0; 4], palette::BORDER.with_alpha(0.5));
            }
            let color = if item.disabled {
                palette::TEXT_MUTED
            } else {
                palette::TEXT
            };
            let label = match item.kind {
                AudioMenuOption::WindowApp if item.disabled => {
                    if snapshot.screen_audio_sources.is_empty() {
                        "Звук приложения (выберите окно)".to_string()
                    } else {
                        "Звук приложения (выберите поток ниже)".to_string()
                    }
                }
                AudioMenuOption::WindowApp => "Звук приложения".to_string(),
                AudioMenuOption::System if !self.system_audio_excludes_self => {
                    "Весь звук системы (возможно эхо)".to_string()
                }
                AudioMenuOption::System => "Весь звук системы".to_string(),
                AudioMenuOption::None => "Без звука".to_string(),
                AudioMenuOption::AppStream(sidx) => snapshot
                    .screen_audio_sources
                    .get(sidx)
                    .map(|src| format!("Поток: {}", src.label))
                    .unwrap_or_else(|| "Аудиопоток".to_string()),
            };
            draw_text_vcenter(
                list,
                ts,
                &label,
                TextStyle::sans(12.5, color),
                Rect::new(
                    item.rect.x + 10.0,
                    item.rect.y,
                    (item.rect.w - 34.0).max(60.0),
                    item.rect.h,
                ),
                s,
            );
            if active {
                let chk = srect(
                    item.rect.right() - 22.0,
                    item.rect.y + (item.rect.h - 14.0) * 0.5,
                    14.0,
                    14.0,
                    s,
                );
                ts.draw_icon(list, icons, Icon::Check, chk, palette::ACCENT_FOCUS);
            }
        }
    }

    fn render_footer(
        &self,
        list: &mut DrawList,
        ts: &mut TextSystem,
        icons: &mut IconRasterizer,
        snapshot: &AppStateSnapshot,
        l: &ScreenSharePickerLayout,
        s: f32,
    ) {
        list.rect(
            srect(
                l.card_rect.x,
                l.card_rect.bottom() - FOOTER_H,
                l.card_rect.w,
                1.0,
                s,
            ),
            palette::BORDER,
        );
        let submit_label = match self.mode {
            Some(ScreenSharePickerMode::Update) => "Применить",
            _ => "Начать эфир",
        };
        draw_button(
            list,
            ts,
            icons,
            l.cancel_rect,
            Button {
                label: "Отмена",
                icon: None,
                style: ButtonStyle::Secondary,
                state: self.btn_state(PickerTarget::Cancel, false),
            },
            s,
        );
        draw_button(
            list,
            ts,
            icons,
            l.submit_rect,
            Button {
                label: submit_label,
                icon: None,
                style: ButtonStyle::Primary,
                state: self.btn_state(PickerTarget::Submit, !self.can_submit(snapshot)),
            },
            s,
        );
    }

    fn btn_state(&self, target: PickerTarget, disabled: bool) -> ButtonState {
        ButtonState {
            hovered: !disabled && self.hovered == Some(target),
            pressed: !disabled && self.pressed == Some(target),
            disabled,
        }
    }

    fn is_audio_menu_option_active(
        &self,
        option: AudioMenuOption,
        snapshot: &AppStateSnapshot,
    ) -> bool {
        match (option, &self.audio_mode) {
            (AudioMenuOption::None, ScreenAudioMode::None)
            | (AudioMenuOption::System, ScreenAudioMode::System) => true,
            (
                AudioMenuOption::AppStream(idx),
                ScreenAudioMode::Application { stream_id, pid, .. },
            ) => snapshot.screen_audio_sources.get(idx).is_some_and(|s| {
                let target_sid = s.stream_id.as_deref().unwrap_or(s.id.as_str());
                stream_id.as_deref() == Some(target_sid)
                    || (stream_id.is_none() && pid.is_some() && pid == &s.pid)
            }),
            (AudioMenuOption::WindowApp, ScreenAudioMode::Application { .. }) => {
                !self.is_app_audio_option_disabled(snapshot)
            }
            _ => false,
        }
    }
}

fn default_system_audio_excludes_self() -> bool {
    !cfg!(target_os = "linux")
}

fn find_portal_source(snapshot: &AppStateSnapshot) -> Option<&ScreenSourceInfo> {
    snapshot
        .screen_sources
        .iter()
        .find(|s| s.kind == ScreenSourceKind::Portal)
}

fn build_window_app_audio(
    source: &ScreenSourceInfo,
    snapshot: &AppStateSnapshot,
) -> ScreenAudioMode {
    let matched = source.pid.and_then(|pid| {
        snapshot
            .screen_audio_sources
            .iter()
            .find(|s| s.pid == Some(pid))
    });
    ScreenAudioMode::Application {
        pid: source.pid,
        stream_id: matched.and_then(|s| s.stream_id.clone().or_else(|| Some(s.id.clone()))),
        label: matched
            .map(|s| s.label.clone())
            .or_else(|| source.app_name.clone())
            .or_else(|| Some(source.title.clone())),
    }
}

fn format_audio_mode_label(mode: &ScreenAudioMode, _snapshot: &AppStateSnapshot) -> String {
    match mode {
        ScreenAudioMode::None => "Без звука".to_string(),
        ScreenAudioMode::System => "Весь звук системы".to_string(),
        ScreenAudioMode::Application { label, .. } => match label.as_deref() {
            Some(name) if !name.is_empty() => format!("Звук приложения ({name})"),
            _ => "Звук приложения".to_string(),
        },
    }
}

fn srect(x: f32, y: f32, w: f32, h: f32, scale: f32) -> Rect {
    snap_rect(Rect::new(x, y, w, h), scale)
}

fn layout_para(
    ts: &mut TextSystem,
    text: &str,
    style: TextStyle,
    max_w: f32,
    scale: f32,
) -> Paragraph {
    let mut para = Paragraph::new(Wrap::Words);
    para.push(text, style);
    para.layout(ts, max_w, scale);
    para
}

fn para_width_dp(para: &Paragraph, scale: f32) -> f32 {
    para.lines().iter().map(|l| l.width).fold(0.0_f32, f32::max) / scale
}

fn draw_text_at(
    list: &mut DrawList,
    ts: &mut TextSystem,
    text: &str,
    style: TextStyle,
    bounds: Rect,
    scale: f32,
) {
    let para = layout_para(ts, text, style, bounds.w, scale);
    ts.draw_paragraph(
        list,
        &para,
        snap_dp(bounds.x, scale),
        snap_dp(bounds.y, scale),
    );
}

fn draw_text_vcenter(
    list: &mut DrawList,
    ts: &mut TextSystem,
    text: &str,
    style: TextStyle,
    bounds: Rect,
    scale: f32,
) {
    let para = layout_para(ts, text, style, bounds.w, scale);
    let ph = para.height_px() as f32 / scale;
    ts.draw_paragraph(
        list,
        &para,
        snap_dp(bounds.x, scale),
        snap_dp(bounds.y + (bounds.h - ph) * 0.5, scale),
    );
}

fn draw_section_label(
    list: &mut DrawList,
    ts: &mut TextSystem,
    text: &str,
    x: f32,
    y: f32,
    s: f32,
) {
    draw_text_at(
        list,
        ts,
        text,
        TextStyle::sans_bold(12.0, palette::TEXT_SECONDARY),
        Rect::new(x, y, 320.0, LABEL_H),
        s,
    );
}

fn draw_segment_button(
    list: &mut DrawList,
    ts: &mut TextSystem,
    rect: Rect,
    label: &str,
    active: bool,
    hovered: bool,
    scale: f32,
) {
    let fill = if active {
        palette::ACCENT
    } else if hovered {
        palette::SURFACE
    } else {
        palette::CODE_BG
    };
    list.rounded_rect(rect, [6.0; 4], fill);
    if !active {
        list.rounded_rect_border(rect, [6.0; 4], 1.0, palette::BORDER);
    }
    let color = if active {
        palette::TEXT
    } else {
        palette::TEXT_SECONDARY
    };
    let para = layout_para(
        ts,
        label,
        TextStyle::sans(12.5, color),
        (rect.w - 12.0).max(20.0),
        scale,
    );
    let tx = snap_dp(rect.x + (rect.w - para_width_dp(&para, scale)) * 0.5, scale);
    let ty = snap_dp(
        rect.y + (rect.h - para.height_px() as f32 / scale) * 0.5,
        scale,
    );
    ts.draw_paragraph(list, &para, tx, ty);
}
