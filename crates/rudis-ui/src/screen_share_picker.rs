//! Vesktop-style screen-share picker modal (`Start` and live `Update` modes).

use rudis_core::traits::{
    ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution, ScreenShareConfig,
    ScreenSourceInfo, ScreenSourceKind,
};
use rudis_core::ui_contract::{AppStateSnapshot, CoreCommand};
use rudis_draw::Rect;

use crate::scroll::ScrollState;
use crate::widgets::{apply_pointer_cursor, rect_contains, safe_scale, snap_dp, snap_rect};
use crate::{ElementState, KeyCode, MouseButtonKind, UiAction, UiCursor, UiInputEvent, Viewport};

const MODAL_MAX_W: f32 = 560.0;
const MODAL_MIN_W: f32 = 340.0;
pub(crate) const MODAL_PAD_X: f32 = 20.0;
pub(crate) const HEADER_H: f32 = 50.0;
pub(crate) const FOOTER_H: f32 = 60.0;
const SECTION_GAP: f32 = 14.0;
pub(crate) const LABEL_H: f32 = 18.0;
const SEGMENT_H: f32 = 34.0;
const TAB_ROW_H: f32 = 32.0;
const SOURCE_LIST_H: f32 = 168.0;
const SOURCE_ROW_H: f32 = 42.0;
const SOURCE_ROW_GAP: f32 = 4.0;
const PORTAL_CARD_H: f32 = 82.0;
pub(crate) const HINT_H: f32 = 18.0;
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
    pub submit_disabled: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PickerTarget {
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
    pub(crate) mode: Option<ScreenSharePickerMode>,
    pub(crate) active_tab: ScreenSourceTab,
    pub(crate) selected_source_id: Option<String>,
    selected_source_kind: Option<ScreenSourceKind>,
    pub(crate) resolution: ScreenResolution,
    pub(crate) fps: ScreenFrameRate,
    pub(crate) content_type: ScreenContentType,
    pub(crate) audio_mode: ScreenAudioMode,
    audio_touched_by_user: bool,
    audio_selection_is_window_app: bool,
    pub(crate) audio_dropdown_open: bool,
    pub(crate) system_audio_excludes_self: bool,
    source_scroll: ScrollState,
    source_max_scroll: f32,
    pub(crate) hovered: Option<PickerTarget>,
    pub(crate) pressed: Option<PickerTarget>,
    pointer_pos: Option<(f32, f32)>,
    pub(crate) layout: ScreenSharePickerLayout,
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
            audio_touched_by_user: false,
            audio_selection_is_window_app: false,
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
                .and_then(|c| c.local_screen_share.as_ref())
                .is_some_and(|s| !s.starting),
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
        self.audio_touched_by_user = false;
        self.audio_selection_is_window_app = false;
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
            .filter(|local| !local.starting)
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
        self.audio_touched_by_user = false;
        self.audio_selection_is_window_app = false;
        self.audio_dropdown_open = false;
        self.hovered = None;
        self.pressed = None;
    }

    pub fn close(&mut self) {
        self.mode = None;
        self.audio_touched_by_user = false;
        self.audio_selection_is_window_app = false;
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
            || (mode == ScreenSharePickerMode::Update
                && call
                    .local_screen_share
                    .as_ref()
                    .is_none_or(|local| local.starting))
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
            let disabled = match target {
                PickerTarget::AudioMenuItem(idx) => self
                    .layout
                    .audio_menu_items
                    .get(idx)
                    .is_some_and(|i| i.disabled),
                PickerTarget::Submit => self.layout.submit_disabled,
                _ => false,
            };
            apply_pointer_cursor(
                Rect::new(x - 1.0, y - 1.0, 2.0, 2.0),
                Some((x, y)),
                disabled,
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

    pub(crate) fn filtered_sources<'a>(
        &self,
        snapshot: &'a AppStateSnapshot,
    ) -> Vec<&'a ScreenSourceInfo> {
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
                        if !self.audio_touched_by_user {
                            self.apply_default_audio_for_source(source, snapshot);
                        } else if self.audio_selection_is_window_app {
                            if source.kind == ScreenSourceKind::Window {
                                self.audio_mode = build_window_app_audio(source, snapshot);
                            } else {
                                self.audio_mode = ScreenAudioMode::None;
                                self.audio_selection_is_window_app = false;
                            }
                        }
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
            AudioMenuOption::None => {
                self.audio_mode = ScreenAudioMode::None;
                self.audio_touched_by_user = true;
                self.audio_selection_is_window_app = false;
            }
            AudioMenuOption::System => {
                self.audio_mode = ScreenAudioMode::System;
                self.audio_touched_by_user = true;
                self.audio_selection_is_window_app = false;
            }
            AudioMenuOption::WindowApp => {
                if let Some(win) = self.selected_window_source(snapshot) {
                    self.audio_mode = build_window_app_audio(win, snapshot);
                    self.audio_touched_by_user = true;
                    self.audio_selection_is_window_app = true;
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
                    self.audio_touched_by_user = true;
                    self.audio_selection_is_window_app = true;
                }
            }
            AudioMenuOption::AppStream(stream_idx) => {
                if let Some(stream) = snapshot.screen_audio_sources.get(stream_idx) {
                    self.audio_mode = ScreenAudioMode::Application {
                        pid: stream.pid,
                        stream_id: stream.stream_id.clone().or_else(|| Some(stream.id.clone())),
                        label: Some(stream.label.clone()),
                    };
                    self.audio_touched_by_user = true;
                    self.audio_selection_is_window_app = false;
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

    pub(crate) fn compute_layout(&mut self, snapshot: &AppStateSnapshot, vp: Viewport) {
        let s = safe_scale(vp.scale);
        let mut l = ScreenSharePickerLayout::default();
        let card_w = (vp.width_dp() - 32.0).clamp(MODAL_MIN_W, MODAL_MAX_W);
        let is_start = self.mode == Some(ScreenSharePickerMode::Start);
        let is_portal = self.is_wayland_portal_mode(snapshot);
        let show_echo = self.echo_warning_visible();

        let max_card_h = (vp.height_dp() - 32.0).max(280.0);
        let quality_h =
            (LABEL_H + 6.0 + SEGMENT_H) * 2.0 + SECTION_GAP + 6.0 + HINT_H + SECTION_GAP;
        let audio_h =
            LABEL_H + 6.0 + DROPDOWN_H + if show_echo { 8.0 + ECHO_BANNER_H } else { 0.0 };
        let source_list_h = if is_start && !is_portal {
            let fixed_h = HEADER_H
                + 16.0
                + TAB_ROW_H
                + 8.0
                + SECTION_GAP
                + quality_h
                + audio_h
                + 16.0
                + FOOTER_H;
            (max_card_h - fixed_h).clamp(SOURCE_ROW_H + 12.0, SOURCE_LIST_H)
        } else {
            SOURCE_LIST_H
        };
        let source_h = if !is_start {
            0.0
        } else if is_portal {
            PORTAL_CARD_H + SECTION_GAP
        } else {
            TAB_ROW_H + 8.0 + source_list_h + SECTION_GAP
        };
        let card_h =
            (HEADER_H + 16.0 + source_h + quality_h + audio_h + 16.0 + FOOTER_H).min(max_card_h);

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
                    l.portal_card_rect.right() - 136.0,
                    l.portal_card_rect.y + (PORTAL_CARD_H - 30.0) * 0.5,
                    124.0,
                    30.0,
                    s,
                );
                cy = snap_dp(cy + PORTAL_CARD_H + SECTION_GAP, s);
            } else {
                l.tab_windows_rect = srect(ix, cy, 104.0, TAB_ROW_H, s);
                l.tab_monitors_rect = srect(ix + 112.0, cy, 104.0, TAB_ROW_H, s);
                l.refresh_sources_rect = srect(ix + iw - 124.0, cy, 124.0, TAB_ROW_H, s);
                cy = snap_dp(cy + TAB_ROW_H + 8.0, s);

                let list_rect = srect(ix, cy, iw, source_list_h, s);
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
                cy = snap_dp(cy + source_list_h + SECTION_GAP, s);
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

        l.audio_refresh_rect = srect(ix + iw - 124.0, cy - 3.0, 124.0, 24.0, s);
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
        l.submit_disabled = !self.can_submit(snapshot);
        l.cancel_rect = srect(l.submit_rect.x - 110.0, btn_y, 100.0, 36.0, s);
        self.layout = l;
    }
}

/// Minimum Windows build number supporting WASAPI Process Loopback Exclude
/// (`PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`, Windows 10/11 build 20348+).
pub const WINDOWS_PROCESS_LOOPBACK_MIN_BUILD: u32 = 20348;

/// Pure host policy deciding whether `ScreenAudioMode::System` excludes Rudis's own audio.
///
/// - Linux (`os_is_linux = true`): `false` (no self-exclude guarantee on system loopback).
/// - Windows (`windows_build = Some(build)`): `build >= 20348` (WASAPI Process Loopback Exclude).
/// - macOS (`os_is_linux = false, windows_build = None`): `true` (ScreenCaptureKit
///   `setExcludesCurrentProcessAudio`).
pub fn default_system_audio_excludes_self_for(
    os_is_linux: bool,
    windows_build: Option<u32>,
) -> bool {
    if os_is_linux {
        return false;
    }
    match windows_build {
        Some(build) => build >= WINDOWS_PROCESS_LOOPBACK_MIN_BUILD,
        None => true,
    }
}

#[cfg(target_os = "windows")]
fn windows_build_number() -> Option<u32> {
    #[repr(C)]
    struct OsVersionInfoW {
        _dw_os_version_info_size: u32,
        _dw_major_version: u32,
        _dw_minor_version: u32,
        dw_build_number: u32,
        _dw_platform_id: u32,
        _sz_csd_version: [u16; 128],
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(version_info: *mut OsVersionInfoW) -> i32;
    }

    let mut info = OsVersionInfoW {
        _dw_os_version_info_size: std::mem::size_of::<OsVersionInfoW>() as u32,
        _dw_major_version: 0,
        _dw_minor_version: 0,
        dw_build_number: 0,
        _dw_platform_id: 0,
        _sz_csd_version: [0; 128],
    };

    // SAFETY: `info` is a valid, initialized `RTL_OSVERSIONINFOW` whose exact byte size is set
    // in `_dw_os_version_info_size` as required by `RtlGetVersion`.
    let status = unsafe { RtlGetVersion(std::ptr::from_mut(&mut info)) };
    if status == 0 {
        Some(info.dw_build_number)
    } else {
        None
    }
}

fn default_system_audio_excludes_self() -> bool {
    #[cfg(target_os = "macos")]
    {
        default_system_audio_excludes_self_for(false, None)
    }
    #[cfg(target_os = "windows")]
    {
        default_system_audio_excludes_self_for(false, Some(windows_build_number().unwrap_or(0)))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        default_system_audio_excludes_self_for(true, None)
    }
}

pub(crate) fn find_portal_source(snapshot: &AppStateSnapshot) -> Option<&ScreenSourceInfo> {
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

pub(crate) fn srect(x: f32, y: f32, w: f32, h: f32, scale: f32) -> Rect {
    snap_rect(Rect::new(x, y, w, h), scale)
}

#[cfg(test)]
mod tests {
    use rudis_core::traits::{
        AudioAppSourceInfo, ScreenAudioMode, ScreenSourceInfo, ScreenSourceKind,
    };
    use rudis_core::ui_contract::AppStateSnapshot;

    use crate::Viewport;

    use super::{
        AudioMenuOption, PickerTarget, ScreenSharePickerModal, WINDOWS_PROCESS_LOOPBACK_MIN_BUILD,
        default_system_audio_excludes_self_for,
    };

    fn test_snapshot() -> AppStateSnapshot {
        AppStateSnapshot {
            screen_sources: vec![
                ScreenSourceInfo {
                    id: "window:1".to_string(),
                    kind: ScreenSourceKind::Window,
                    title: "Game".to_string(),
                    app_name: Some("Game".to_string()),
                    pid: Some(1001),
                    width: 1920,
                    height: 1080,
                    is_primary: false,
                },
                ScreenSourceInfo {
                    id: "window:2".to_string(),
                    kind: ScreenSourceKind::Window,
                    title: "Browser".to_string(),
                    app_name: Some("Browser".to_string()),
                    pid: Some(2002),
                    width: 1280,
                    height: 720,
                    is_primary: false,
                },
                ScreenSourceInfo {
                    id: "monitor:1".to_string(),
                    kind: ScreenSourceKind::Monitor,
                    title: "Primary Monitor".to_string(),
                    app_name: None,
                    pid: None,
                    width: 2560,
                    height: 1440,
                    is_primary: true,
                },
            ],
            screen_audio_sources: vec![AudioAppSourceInfo {
                id: "stream:music".to_string(),
                pid: Some(3003),
                stream_id: Some("pa:music".to_string()),
                label: "Music Player".to_string(),
            }],
            ..AppStateSnapshot::default()
        }
    }

    fn pick_audio_option(
        picker: &mut ScreenSharePickerModal,
        snapshot: &AppStateSnapshot,
        option: AudioMenuOption,
    ) {
        let mut actions = Vec::new();
        let vp = Viewport::new(1280, 800, 1.0);
        if !picker.audio_dropdown_open {
            picker.activate_target(PickerTarget::AudioDropdown, snapshot, &mut actions);
        }
        picker.compute_layout(snapshot, vp);
        let idx = picker
            .layout()
            .audio_menu_items
            .iter()
            .position(|item| item.kind == option && !item.disabled)
            .expect("expected enabled audio menu option");
        picker.activate_target(PickerTarget::AudioMenuItem(idx), snapshot, &mut actions);
    }

    #[test]
    fn manual_none_audio_preserved_across_window_and_monitor_clicks() {
        let snapshot = test_snapshot();
        let mut picker = ScreenSharePickerModal::new();
        picker.set_system_audio_excludes_self(true);
        picker.open_start(&snapshot);

        pick_audio_option(&mut picker, &snapshot, AudioMenuOption::None);
        assert_eq!(picker.audio_mode(), &ScreenAudioMode::None);

        let mut actions = Vec::new();
        picker.activate_target(PickerTarget::SourceRow(0), &snapshot, &mut actions);
        assert_eq!(picker.selected_source_id(), Some("window:1"));
        assert_eq!(picker.audio_mode(), &ScreenAudioMode::None);

        picker.activate_target(PickerTarget::SourceRow(1), &snapshot, &mut actions);
        assert_eq!(picker.selected_source_id(), Some("window:2"));
        assert_eq!(picker.audio_mode(), &ScreenAudioMode::None);

        picker.activate_target(PickerTarget::TabMonitors, &snapshot, &mut actions);
        picker.activate_target(PickerTarget::SourceRow(0), &snapshot, &mut actions);
        assert_eq!(picker.selected_source_id(), Some("monitor:1"));
        assert_eq!(picker.audio_mode(), &ScreenAudioMode::None);
    }

    #[test]
    fn manual_system_audio_preserved_across_source_clicks() {
        let snapshot = test_snapshot();
        let mut picker = ScreenSharePickerModal::new();
        picker.set_system_audio_excludes_self(false);
        picker.open_start(&snapshot);

        pick_audio_option(&mut picker, &snapshot, AudioMenuOption::System);
        assert_eq!(picker.audio_mode(), &ScreenAudioMode::System);

        let mut actions = Vec::new();
        picker.activate_target(PickerTarget::SourceRow(0), &snapshot, &mut actions);
        assert_eq!(picker.audio_mode(), &ScreenAudioMode::System);

        picker.activate_target(PickerTarget::TabMonitors, &snapshot, &mut actions);
        picker.activate_target(PickerTarget::SourceRow(0), &snapshot, &mut actions);
        assert_eq!(picker.audio_mode(), &ScreenAudioMode::System);
    }

    #[test]
    fn manual_window_app_falls_back_to_none_on_monitor_and_updates_on_window() {
        let snapshot = test_snapshot();
        let mut picker = ScreenSharePickerModal::new();
        picker.set_system_audio_excludes_self(true);
        picker.open_start(&snapshot);

        let mut actions = Vec::new();
        picker.activate_target(PickerTarget::SourceRow(0), &snapshot, &mut actions);
        pick_audio_option(&mut picker, &snapshot, AudioMenuOption::WindowApp);
        assert_eq!(
            picker.audio_mode(),
            &ScreenAudioMode::Application {
                pid: Some(1001),
                stream_id: None,
                label: Some("Game".to_string()),
            }
        );

        picker.activate_target(PickerTarget::SourceRow(1), &snapshot, &mut actions);
        assert_eq!(
            picker.audio_mode(),
            &ScreenAudioMode::Application {
                pid: Some(2002),
                stream_id: None,
                label: Some("Browser".to_string()),
            }
        );

        picker.activate_target(PickerTarget::TabMonitors, &snapshot, &mut actions);
        picker.activate_target(PickerTarget::SourceRow(0), &snapshot, &mut actions);
        assert_eq!(picker.selected_source_id(), Some("monitor:1"));
        assert_eq!(picker.audio_mode(), &ScreenAudioMode::None);
    }

    #[test]
    fn manual_app_stream_preserved_when_switching_to_monitor() {
        let snapshot = test_snapshot();
        let mut picker = ScreenSharePickerModal::new();
        picker.set_system_audio_excludes_self(true);
        picker.open_start(&snapshot);

        pick_audio_option(&mut picker, &snapshot, AudioMenuOption::AppStream(0));
        let expected = ScreenAudioMode::Application {
            pid: Some(3003),
            stream_id: Some("pa:music".to_string()),
            label: Some("Music Player".to_string()),
        };
        assert_eq!(picker.audio_mode(), &expected);

        let mut actions = Vec::new();
        picker.activate_target(PickerTarget::SourceRow(0), &snapshot, &mut actions);
        assert_eq!(picker.audio_mode(), &expected);

        picker.activate_target(PickerTarget::TabMonitors, &snapshot, &mut actions);
        picker.activate_target(PickerTarget::SourceRow(0), &snapshot, &mut actions);
        assert_eq!(picker.audio_mode(), &expected);
    }

    #[test]
    fn reopening_picker_resets_audio_touched_by_user() {
        let snapshot = test_snapshot();
        let mut picker = ScreenSharePickerModal::new();
        picker.set_system_audio_excludes_self(true);
        picker.open_start(&snapshot);

        pick_audio_option(&mut picker, &snapshot, AudioMenuOption::None);
        let mut actions = Vec::new();
        picker.activate_target(PickerTarget::SourceRow(0), &snapshot, &mut actions);
        assert_eq!(picker.audio_mode(), &ScreenAudioMode::None);

        picker.open_start(&snapshot);
        picker.activate_target(PickerTarget::SourceRow(0), &snapshot, &mut actions);
        assert_eq!(
            picker.audio_mode(),
            &ScreenAudioMode::Application {
                pid: Some(1001),
                stream_id: None,
                label: Some("Game".to_string()),
            }
        );
    }

    #[test]
    fn default_system_audio_excludes_self_policy() {
        // Linux does not guarantee self-audio exclusion on system loopback.
        assert!(!default_system_audio_excludes_self_for(true, None));
        assert!(!default_system_audio_excludes_self_for(true, Some(22_621)));

        // Windows requires build >= 20348 (unknown build maps to Some(0) in host lookup).
        assert!(!default_system_audio_excludes_self_for(false, Some(0)));
        assert!(!default_system_audio_excludes_self_for(false, Some(19_041)));
        assert!(!default_system_audio_excludes_self_for(
            false,
            Some(WINDOWS_PROCESS_LOOPBACK_MIN_BUILD - 1)
        ));
        assert!(default_system_audio_excludes_self_for(
            false,
            Some(WINDOWS_PROCESS_LOOPBACK_MIN_BUILD)
        ));
        assert!(default_system_audio_excludes_self_for(false, Some(22_621)));

        // macOS (`os_is_linux = false, windows_build = None`) excludes self via ScreenCaptureKit.
        assert!(default_system_audio_excludes_self_for(false, None));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_build_number_returns_valid_modern_build() {
        let Some(build) = super::windows_build_number() else {
            panic!("RtlGetVersion returned None on Windows");
        };
        assert!(build >= 19_041, "unexpected Windows build: {build}");
    }
}
