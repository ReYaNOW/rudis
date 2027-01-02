#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod clipboard_worker;
mod gl_runtime;
mod hotkeys_bridge;
mod logging;
mod platform_bridges;
mod update_bridge;

#[cfg(test)]
use clipboard_worker::read_picked_file_event;
use clipboard_worker::{
    ClipboardCommand, DropFileTask, LazyClipboardWorker, LazyDropWorker, spawn_pick_avatar_image,
    spawn_pick_file_dialog,
};
use gl_runtime::BootstrappedWindow;
use glutin::surface::GlSurface;
use hotkeys_bridge::{
    DEFAULT_UI_ZOOM, DesktopHotkeyController, UiZoomAction, apply_zoom_step,
    detect_ui_zoom_shortcut, extract_printable_text, translate_key, translate_modifiers,
    update_hotkey_poll_deadline, winit_physical_key_to_hotkey_key,
};
#[cfg(test)]
use hotkeys_bridge::{MAX_UI_ZOOM, MIN_UI_ZOOM};
use platform_bridges::{
    DesktopUserEvent, EventLoopUiWaker, PendingAttachmentSave, PlatformNotificationSink,
    PlatformSecretStore, PlatformStateStorage, SaveRegistrationOutcome,
    collect_completed_attachment_saves, create_media_engine, poll_video_frames_timed,
    register_pending_save,
};
use rudis_core::ui_contract::{AuthPhase, CoreCommand};
use rudis_core::{CoreRuntime, CoreRuntimeConfig, StateStorage};
use rudis_draw::{DrawList, Executor, TextureIds};
use rudis_platform::tray::{TrayCommand, TrayHandle};
use rudis_platform::updater::PreparedUpdate;
use rudis_platform::{ExternalRequestLog, ExternalRequestSink, WindowState};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::settings_hotkeys_tab::effective_hotkeys;
use rudis_ui::{
    ElementState as UiElementState, FilePickMode, Modifiers, MouseButtonKind, UiAction, UiApp,
    UiCursor, UiInputEvent, UpdateModalState, Viewport,
};
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use update_bridge::{
    CloseAction, DesktopConfig, DesktopLaunchMode, PlatformUpdateInstaller, decide_close_action,
    decide_window_close_action, parse_cli_args, should_ignore_tray_quit,
};
use uuid::Uuid;
use winit::application::ApplicationHandler;
use winit::event::{
    ElementState as WinitElementState, Ime, MouseButton, MouseScrollDelta, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::ModifiersState;
use winit::window::{CursorIcon, UserAttentionType, WindowId};

const SCROLL_LINE_STEP_DP: f32 = 104.0;
const DEFAULT_MAX_ATTACHMENT_BYTES: u64 = 100 * 1024 * 1024;
const VIDEO_FRAME_INTERVAL: Duration = Duration::from_millis(16);
const CALL_TICK_INTERVAL: Duration = Duration::from_millis(100);
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(500);
const DROP_NO_ACTIVE_CHAT_ERROR: &str = "Выберите чат, чтобы отправить файл";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileDropDecision {
    Accept(Uuid),
    RejectNoActiveChat(&'static str),
    Ignore,
}

fn classify_file_drop(can_accept: bool, active_chat_id: Option<Uuid>) -> FileDropDecision {
    match (can_accept, active_chat_id) {
        (true, Some(chat_id)) => FileDropDecision::Accept(chat_id),
        (true, None) => FileDropDecision::RejectNoActiveChat(DROP_NO_ACTIVE_CHAT_ERROR),
        (false, _) => FileDropDecision::Ignore,
    }
}

fn is_expected_authenticated_user(
    auth_phase: AuthPhase,
    current_user_id: Option<Uuid>,
    expected_user_id: Option<Uuid>,
) -> bool {
    auth_phase == AuthPhase::Authenticated
        && expected_user_id.is_some()
        && current_user_id == expected_user_id
}

fn copy_attachment_to_dest(
    storage: &impl StateStorage,
    rel_path: &str,
    dest_path: &Path,
) -> Result<(), String> {
    let bytes = storage
        .read_file(rel_path)
        .map_err(|err| format!("Не удалось прочитать вложение из локального кэша: {err}"))?
        .ok_or_else(|| {
            "Не удалось сохранить вложение: файл отсутствует в локальном кэше".to_string()
        })?;
    rudis_platform::atomic_write(dest_path, &bytes).map_err(|err| {
        format!(
            "Не удалось сохранить вложение в {}: {err}",
            dest_path.display()
        )
    })
}

/// Inputs driving the `winit` event loop [`ControlFlow`] policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ControlFlowInputs {
    poll_animation: bool,
    active_video: bool,
    active_call: bool,
    cursor_blink_active: bool,
    next_video_tick: Option<Instant>,
    next_call_tick: Option<Instant>,
    next_cursor_tick: Option<Instant>,
    next_timer: Option<Instant>,
    smoke_deadline: Option<Instant>,
}

/// Computes the next [`ControlFlow`] from active UI/media/timer deadlines.
///
/// Returns [`ControlFlow::Poll`] while smooth animations are running (matching
/// `rriter` to avoid Windows 15.6ms timer jitter), [`ControlFlow::Wait`] in
/// idle (~0% CPU), and [`ControlFlow::WaitUntil`] for scheduled timers.
fn compute_control_flow(now: Instant, inputs: ControlFlowInputs) -> ControlFlow {
    if inputs.poll_animation {
        return ControlFlow::Poll;
    }

    let mut earliest: Option<Instant> = None;
    let mut consider = |candidate: Instant| {
        earliest = Some(match earliest {
            Some(current) => current.min(candidate),
            None => candidate,
        });
    };

    if inputs.active_video {
        consider(
            inputs
                .next_video_tick
                .unwrap_or_else(|| now + VIDEO_FRAME_INTERVAL),
        );
    }
    if inputs.active_call {
        consider(
            inputs
                .next_call_tick
                .unwrap_or_else(|| now + CALL_TICK_INTERVAL),
        );
    }
    if inputs.cursor_blink_active {
        consider(
            inputs
                .next_cursor_tick
                .unwrap_or_else(|| now + CURSOR_BLINK_INTERVAL),
        );
    }
    if let Some(timer) = inputs.next_timer {
        consider(timer);
    }
    if let Some(smoke) = inputs.smoke_deadline {
        consider(smoke);
    }

    match earliest {
        Some(deadline) => ControlFlow::WaitUntil(deadline),
        None => ControlFlow::Wait,
    }
}

/// Builds [`ControlFlowInputs`] for the current window and media state.
///
/// Even when hidden to the system tray, idle mode returns `next_timer: None`
/// because tray events wake the `winit` event loop via [`DesktopUserEvent::TrayWake`].
fn control_flow_inputs_for_state(
    hidden_to_tray: bool,
    video_tick: Option<Instant>,
    call_tick: Option<Instant>,
    cursor_tick: Option<Instant>,
    smoke_deadline: Option<Instant>,
) -> ControlFlowInputs {
    if hidden_to_tray {
        return ControlFlowInputs {
            smoke_deadline,
            ..ControlFlowInputs::default()
        };
    }
    ControlFlowInputs {
        poll_animation: false,
        active_video: video_tick.is_some(),
        active_call: call_tick.is_some(),
        cursor_blink_active: cursor_tick.is_some(),
        next_video_tick: video_tick,
        next_call_tick: call_tick,
        next_cursor_tick: cursor_tick,
        next_timer: None,
        smoke_deadline,
    }
}

/// Strategy for hiding the desktop window when minimizing to the system tray.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrayHideStrategy {
    /// Hide the existing native window (`set_visible(false)`): works on X11, Windows, macOS.
    HideWindow,
    /// Drop the native window and GL runtime (`runtime = None`) and recreate on restore:
    /// required on Wayland where `winit`'s `set_visible(false)` is a no-op.
    DropWindow,
}

fn tray_hide_strategy(is_wayland: bool) -> TrayHideStrategy {
    if is_wayland {
        TrayHideStrategy::DropWindow
    } else {
        TrayHideStrategy::HideWindow
    }
}

fn is_wayland_event_loop(event_loop: &ActiveEventLoop) -> bool {
    #[cfg(target_os = "linux")]
    {
        winit::platform::wayland::ActiveEventLoopExtWayland::is_wayland(event_loop)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = event_loop;
        false
    }
}

/// Returns `true` when `ApplicationHandler::resumed` should bootstrap a new window.
fn should_create_window_on_resume(has_runtime: bool, hidden_to_tray: bool) -> bool {
    !has_runtime && !hidden_to_tray
}

/// Action to perform when restoring the window from the system tray (`TrayCommand::ShowWindow`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrayRestoreAction {
    /// Reveal and focus the existing hidden native window.
    RevealExisting,
    /// Recreate the dropped window and GL runtime (Wayland).
    RecreateWindow,
}

fn decide_tray_restore_action(has_runtime: bool) -> TrayRestoreAction {
    if has_runtime {
        TrayRestoreAction::RevealExisting
    } else {
        TrayRestoreAction::RecreateWindow
    }
}

/// Converts a `winit` mouse wheel delta into UI scroll dp where positive Y scrolls down.
fn translate_scroll_delta(delta: MouseScrollDelta, scale: f32) -> (f32, f32) {
    match delta {
        MouseScrollDelta::LineDelta(x, y) => (x * SCROLL_LINE_STEP_DP, -y * SCROLL_LINE_STEP_DP),
        MouseScrollDelta::PixelDelta(pos) => (pos.x as f32 / scale, -(pos.y as f32) / scale),
    }
}

/// Reclaims transient `DrawList` capacity and glibc heap pages when transitioning
/// out of an active call. Returns `true` if reclamation ran.
fn handle_call_exit_reclamation(
    was_in_call: &mut bool,
    is_in_call: bool,
    draw_list: &mut DrawList,
) -> bool {
    let exited = *was_in_call && !is_in_call;
    *was_in_call = is_in_call;
    if exited {
        draw_list.shrink_transient_buffers();
        rudis_platform::trim_allocator();
    }
    exited
}

/// Background listener translating `SIGTERM` / `SIGINT` (Unix) or `Ctrl+C` (non-Unix)
/// into [`DesktopUserEvent::Shutdown`] so `scripts/measure_rss.py` and process managers
/// always trigger a clean exit regardless of `minimize_to_tray`.
struct ShutdownSignalGuard {
    cancel_tx: Option<tokio::sync::oneshot::Sender<()>>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for ShutdownSignalGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn spawn_shutdown_signal_listener(
    proxy: EventLoopProxy<DesktopUserEvent>,
) -> Option<ShutdownSignalGuard> {
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let handle = thread::Builder::new()
        .name("rudis-signal".to_string())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                #[cfg(unix)]
                {
                    use tokio::signal::unix::{SignalKind, signal};
                    let mut sigterm = signal(SignalKind::terminate()).ok();
                    let mut sigint = signal(SignalKind::interrupt()).ok();
                    tokio::select! {
                        _ = cancel_rx => {}
                        _ = async {
                            if let Some(s) = sigterm.as_mut() {
                                s.recv().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {
                            let _ = proxy.send_event(DesktopUserEvent::Shutdown);
                        }
                        _ = async {
                            if let Some(s) = sigint.as_mut() {
                                s.recv().await;
                            } else {
                                std::future::pending::<()>().await;
                            }
                        } => {
                            let _ = proxy.send_event(DesktopUserEvent::Shutdown);
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    tokio::select! {
                        _ = cancel_rx => {}
                        res = tokio::signal::ctrl_c() => {
                            if res.is_ok() {
                                let _ = proxy.send_event(DesktopUserEvent::Shutdown);
                            }
                        }
                    }
                }
            });
        })
        .ok()?;
    Some(ShutdownSignalGuard {
        cancel_tx: Some(cancel_tx),
        handle: Some(handle),
    })
}

fn hotkey_command_label(cmd: &CoreCommand) -> &'static str {
    match cmd {
        CoreCommand::ForcePttRelease => "ForcePttRelease",
        CoreCommand::SetPttActive(false) => "SetPttActive(false)",
        CoreCommand::SetPttActive(true) => "SetPttActive(true)",
        CoreCommand::SetMuted(_) => "SetMuted",
        CoreCommand::SetDeafened(_) => "SetDeafened",
        CoreCommand::UpdateGlobalHotkeyStatus { .. } => "UpdateGlobalHotkeyStatus",
        _ => "Other",
    }
}

fn dispatch_hotkey_command<F>(cmd: CoreCommand, send: F) -> bool
where
    F: FnOnce(CoreCommand) -> bool,
{
    let label = hotkey_command_label(&cmd);
    let is_ptt_release = matches!(
        cmd,
        CoreCommand::ForcePttRelease | CoreCommand::SetPttActive(false)
    );
    let sent = send(cmd);
    if !sent {
        if is_ptt_release {
            tracing::warn!(
                command = label,
                "failed to deliver critical PTT release command to core runtime; channel closed"
            );
        } else {
            tracing::warn!(
                command = label,
                "failed to deliver hotkey command to core runtime; channel closed"
            );
        }
    }
    sent
}

fn map_ui_cursor(cursor: UiCursor) -> CursorIcon {
    match cursor {
        UiCursor::Default => CursorIcon::Default,
        UiCursor::Pointer => CursorIcon::Pointer,
        UiCursor::Text => CursorIcon::Text,
        UiCursor::EwResize => CursorIcon::EwResize,
        UiCursor::NsResize => CursorIcon::NsResize,
    }
}

struct RudisDesktopApp {
    config: DesktopConfig,
    core: CoreRuntime,
    storage_root: PathBuf,
    saved_window_state: Option<WindowState>,
    window_state: WindowState,
    proxy: EventLoopProxy<DesktopUserEvent>,
    requests_log: ExternalRequestLog,
    clipboard: LazyClipboardWorker,
    drop_worker: LazyDropWorker,
    hotkeys: DesktopHotkeyController,
    tray: Option<TrayHandle>,
    runtime: Option<BootstrappedWindow>,
    ui: UiApp,
    draw_list: DrawList,
    text_system: TextSystem,
    icons: IconRasterizer,
    file_pick_error_tx: mpsc::Sender<String>,
    file_pick_error_rx: mpsc::Receiver<String>,
    pending_saves: HashMap<Uuid, PendingAttachmentSave>,
    last_snapshot_revision: u64,
    was_in_call: bool,
    window_focused: bool,
    hidden_to_tray: bool,
    raw_modifiers: ModifiersState,
    modifiers: Modifiers,
    ui_zoom: f32,
    cursor_physical: Option<(f64, f64)>,
    cursor_dp: (f32, f32),
    last_cursor: UiCursor,
    last_fullscreen: bool,
    redraw_needed: bool,
    last_anim_tick: Option<Instant>,
    next_video_tick: Option<Instant>,
    next_call_tick: Option<Instant>,
    next_cursor_tick: Option<Instant>,
    next_hotkey_tick: Option<Instant>,
    smoke_deadline: Option<Instant>,
    rendered_frames: u64,
    pending_initial_reveal: bool,
    pending_initial_maximize: bool,
    pending_update: Option<PreparedUpdate>,
    exit_error: Option<String>,
}

impl RudisDesktopApp {
    fn new(
        config: DesktopConfig,
        core: CoreRuntime,
        storage_root: PathBuf,
        proxy: EventLoopProxy<DesktopUserEvent>,
    ) -> Self {
        let initial_snapshot = core.snapshot();
        let initial_revision = initial_snapshot.revision;
        let initial_hotkeys = effective_hotkeys(&initial_snapshot.settings);
        let hotkeys = DesktopHotkeyController::new(initial_hotkeys);
        let _ = core.send_command(hotkeys.initial_status_command());
        let mut ui = UiApp::new();
        ui.apply_snapshot(initial_snapshot);
        for cmd in ui.drain_pending_commands() {
            let _ = core.send_command(cmd);
        }
        let (file_pick_error_tx, file_pick_error_rx) = mpsc::channel();
        let saved_window_state = rudis_platform::load_window_state(&storage_root);
        let defer_initial_reveal =
            gl_runtime::should_defer_initial_reveal(rudis_platform::CURRENT_PLATFORM);
        let pending_initial_maximize =
            defer_initial_reveal && saved_window_state.as_ref().is_some_and(|s| s.maximized);
        let window_state = saved_window_state.clone().unwrap_or_else(|| WindowState {
            x: None,
            y: None,
            width: config.width.round().max(480.0) as u32,
            height: config.height.round().max(360.0) as u32,
            maximized: false,
        });

        Self {
            config,
            core,
            storage_root,
            saved_window_state,
            window_state,
            clipboard: LazyClipboardWorker::new(proxy.clone(), file_pick_error_tx.clone()),
            drop_worker: LazyDropWorker::new(proxy.clone(), file_pick_error_tx.clone()),
            hotkeys,
            proxy,
            requests_log: ExternalRequestLog::new(false),
            tray: None,
            runtime: None,
            ui,
            draw_list: DrawList::new(),
            text_system: TextSystem::new(
                Box::new(SystemFallbackFonts::new()),
                Box::new(BitmapEmojiRaster::new()),
                TextureIds::new(),
            ),
            icons: IconRasterizer::new(1.0),
            file_pick_error_tx,
            file_pick_error_rx,
            pending_saves: HashMap::new(),
            last_snapshot_revision: initial_revision,
            was_in_call: false,
            window_focused: true,
            hidden_to_tray: false,
            raw_modifiers: ModifiersState::empty(),
            modifiers: Modifiers::default(),
            ui_zoom: DEFAULT_UI_ZOOM,
            cursor_physical: None,
            cursor_dp: (0.0, 0.0),
            last_cursor: UiCursor::Default,
            last_fullscreen: false,
            redraw_needed: true,
            last_anim_tick: None,
            next_video_tick: None,
            next_call_tick: None,
            next_cursor_tick: None,
            next_hotkey_tick: None,
            smoke_deadline: None,
            rendered_frames: 0,
            pending_initial_reveal: defer_initial_reveal,
            pending_initial_maximize,
            pending_update: None,
            exit_error: None,
        }
    }

    fn tray_available(&self) -> bool {
        self.tray.as_ref().is_some_and(TrayHandle::is_active)
    }

    fn current_scale(&self) -> f32 {
        let os_scale = self
            .runtime
            .as_ref()
            .map(|r| {
                let s = r.window.scale_factor() as f32;
                if s.is_finite() && s > 0.0 { s } else { 1.0 }
            })
            .unwrap_or(1.0);
        os_scale * self.ui_zoom
    }

    fn apply_ui_zoom(&mut self, event_loop: &ActiveEventLoop, action: UiZoomAction) {
        let next = apply_zoom_step(self.ui_zoom, action);
        if (next - self.ui_zoom).abs() < f32::EPSILON {
            return;
        }
        self.ui_zoom = next;
        let scale = self.current_scale();
        if let Some((px, py)) = self.cursor_physical {
            let x_dp = px as f32 / scale;
            let y_dp = py as f32 / scale;
            self.cursor_dp = (x_dp, y_dp);
            self.dispatch_ui_event(event_loop, UiInputEvent::MouseMove { x_dp, y_dp });
        }
        self.redraw_needed = true;
        if let Some(runtime) = self.runtime.as_ref() {
            runtime.window.request_redraw();
        }
    }

    fn flush_pending_ui_commands(&mut self) {
        for cmd in self.ui.drain_pending_commands() {
            let _ = self.core.send_command(cmd);
        }
    }

    fn sync_snapshot_from_core(&mut self) -> bool {
        let snapshot = self.core.snapshot();
        if snapshot.revision == self.last_snapshot_revision {
            return false;
        }
        self.last_snapshot_revision = snapshot.revision;

        let is_in_call = snapshot.active_call.is_some();
        handle_call_exit_reclamation(&mut self.was_in_call, is_in_call, &mut self.draw_list);
        self.hotkeys
            .sync_config(&effective_hotkeys(&snapshot.settings));
        self.flush_completed_attachment_saves(&snapshot);
        self.ui.apply_snapshot(snapshot);
        self.sync_hotkey_pause();
        self.sync_window_fullscreen();
        self.flush_pending_ui_commands();
        self.redraw_needed = true;
        true
    }

    fn sync_hotkey_pause(&mut self) {
        if let Some(cmd) = self.hotkeys.set_paused(self.ui.is_capturing_hotkey()) {
            dispatch_hotkey_command(cmd, |c| self.core.send_command(c));
        }
    }

    fn sync_window_fullscreen(&mut self) {
        let desired = self.ui.is_call_fullscreen();
        if desired != self.last_fullscreen {
            if let Some(runtime) = self.runtime.as_ref() {
                runtime.window.set_fullscreen(desired);
            }
            self.last_fullscreen = desired;
        }
    }

    fn poll_global_hotkeys(&mut self) {
        self.sync_hotkey_pause();
        let snap = self.ui.snapshot();
        let muted = snap.is_muted();
        let deafened = snap.is_deafened();
        let text_input_focused = self.window_focused && self.ui.is_any_text_input_focused();
        for cmd in self
            .hotkeys
            .poll_commands(muted, deafened, text_input_focused)
        {
            dispatch_hotkey_command(cmd, |c| self.core.send_command(c));
        }
    }

    fn flush_completed_attachment_saves(&mut self, snapshot: &rudis_core::AppStateSnapshot) {
        let current_user_id = snapshot.me.as_ref().map(|u| u.id);
        let ready_to_copy = collect_completed_attachment_saves(
            &mut self.pending_saves,
            current_user_id,
            &snapshot.attachment_states,
        );
        for (_, rel_path, dest_path) in ready_to_copy {
            self.spawn_copy_attachment_to_dest(rel_path, dest_path);
        }
    }

    fn spawn_copy_attachment_to_dest(&self, rel_path: String, dest_path: PathBuf) {
        let storage = PlatformStateStorage::new(self.storage_root.clone());
        let error_tx = self.file_pick_error_tx.clone();
        let proxy = self.proxy.clone();
        let spawn_result = thread::Builder::new()
            .name("rudis-save-copy".to_string())
            .spawn(move || {
                if let Err(message) = copy_attachment_to_dest(&storage, &rel_path, &dest_path) {
                    tracing::warn!(error = %message, "attachment save copy failed");
                    let _ = error_tx.send(message);
                    let _ = proxy.send_event(DesktopUserEvent::CoreWake);
                }
            });
        if let Err(err) = spawn_result {
            let message = format!("Не удалось запустить сохранение вложения: {err}");
            tracing::warn!(error = %message, "attachment save copy thread spawn failed");
            let _ = self.file_pick_error_tx.send(message);
            let _ = self.proxy.send_event(DesktopUserEvent::CoreWake);
        }
    }

    fn dispatch_ui_event(&mut self, event_loop: &ActiveEventLoop, event: UiInputEvent) {
        let actions = self.ui.handle_event(event);
        self.redraw_needed = true;
        self.process_ui_actions(event_loop, actions);
        self.sync_hotkey_pause();
        self.sync_window_fullscreen();
        self.flush_pending_ui_commands();
    }

    fn process_ui_actions(&mut self, event_loop: &ActiveEventLoop, actions: Vec<UiAction>) {
        for action in actions {
            match action {
                UiAction::Core(cmd) => {
                    let _ = self.core.send_command(cmd);
                }
                UiAction::CopyToClipboard(text) => {
                    self.clipboard.send(ClipboardCommand::Copy(text));
                }
                UiAction::RequestPaste { allow_attachments } => {
                    let allow_attachments = allow_attachments && self.ui.can_accept_file_drop();
                    let snapshot = self.ui.snapshot();
                    let target_chat_id = if allow_attachments {
                        snapshot.selected_chat_id
                    } else {
                        None
                    };
                    let expected_user_id = snapshot.me.as_ref().map(|u| u.id);
                    let max_attachment_bytes = self.max_attachment_bytes();
                    self.clipboard.send(ClipboardCommand::Paste {
                        allow_attachments,
                        target_chat_id,
                        expected_user_id,
                        max_attachment_bytes,
                    });
                }
                UiAction::PickFile { mode } => {
                    self.spawn_pick_file(mode);
                }
                UiAction::PickAvatarImage => {
                    let expected_user_id = self.ui.snapshot().me.as_ref().map(|u| u.id);
                    spawn_pick_avatar_image(
                        self.requests_log.sink().clone(),
                        self.proxy.clone(),
                        expected_user_id,
                    );
                }
                UiAction::SaveFile {
                    suggested_name,
                    attachment_id,
                } => {
                    self.spawn_save_file(suggested_name, attachment_id);
                }
                UiAction::OpenUrl(url) => {
                    self.spawn_open_url(url);
                }
                UiAction::RevealPath(path) => {
                    self.spawn_reveal_path(path);
                }
                UiAction::MinimizeToTray => {
                    self.minimize_to_tray_or_exit(event_loop);
                }
                UiAction::Quit => {
                    if self.runtime.is_some() {
                        self.persist_window_state();
                    }
                    event_loop.exit();
                }
                UiAction::SetWindowFullscreen(fullscreen) => {
                    if let Some(runtime) = self.runtime.as_ref() {
                        runtime.window.set_fullscreen(fullscreen);
                    }
                    self.last_fullscreen = fullscreen;
                }
                UiAction::ConfigureSystemHotkeys => {
                    let window = self.runtime.as_ref().map(|r| r.window.as_ref());
                    self.hotkeys.configure_shortcuts(window);
                }
                UiAction::RequestHotkeyPermission => {
                    self.hotkeys.request_permission();
                }
            }
        }
    }

    fn drain_file_pick_errors(&mut self) -> bool {
        let mut received = false;
        while let Ok(message) = self.file_pick_error_rx.try_recv() {
            self.ui.set_local_error(message);
            self.redraw_needed = true;
            received = true;
        }
        received
    }

    fn max_attachment_bytes(&self) -> u64 {
        self.ui
            .snapshot()
            .server_info
            .as_ref()
            .and_then(|info| u64::try_from(info.max_attachment_bytes).ok())
            .filter(|&limit| limit > 0)
            .unwrap_or(DEFAULT_MAX_ATTACHMENT_BYTES)
    }

    fn persist_window_state(&self) {
        let _ = rudis_platform::save_window_state(&self.storage_root, &self.window_state);
    }

    fn can_accept_file_drop_surface(&self) -> bool {
        let snapshot = self.ui.snapshot();
        !UpdateModalState::is_visible(&snapshot.update)
            && snapshot.auth_phase == AuthPhase::Authenticated
            && !self.ui.settings_modal().is_open()
            && !self.ui.screen_share_picker().is_open()
            && !self.ui.members_search().has_open_modal()
            && !self.ui.chat_feed().has_blocking_overlay()
            && !self.ui.is_call_fullscreen()
    }

    fn enqueue_dropped_file(&mut self, path: PathBuf, target_chat_id: Uuid) {
        let expected_user_id = self.ui.snapshot().me.as_ref().map(|u| u.id);
        let max_attachment_bytes = self.max_attachment_bytes();
        self.drop_worker.enqueue(DropFileTask {
            path,
            target_chat_id,
            expected_user_id,
            max_attachment_bytes,
        });
    }

    fn spawn_pick_file(&self, mode: FilePickMode) {
        let snapshot = self.ui.snapshot();
        let Some(target_chat_id) = snapshot.selected_chat_id else {
            return;
        };
        let expected_user_id = snapshot.me.as_ref().map(|u| u.id);
        spawn_pick_file_dialog(
            self.requests_log.sink().clone(),
            self.proxy.clone(),
            self.file_pick_error_tx.clone(),
            mode,
            self.max_attachment_bytes(),
            target_chat_id,
            expected_user_id,
        );
    }

    fn spawn_save_file(&self, suggested_name: String, attachment_id: Uuid) {
        let sink: ExternalRequestSink = self.requests_log.sink().clone();
        let proxy = self.proxy.clone();
        let user_id = self.ui.snapshot().me.as_ref().map(|u| u.id);
        if rudis_platform::native_dialog_requires_main_thread() {
            if let Some(dest_path) =
                rudis_platform::save_file(&sink, "Сохранить вложение", &suggested_name)
            {
                let _ = proxy.send_event(DesktopUserEvent::SaveFileChosen {
                    attachment_id,
                    user_id,
                    dest_path,
                });
            }
        } else {
            let _ = thread::Builder::new()
                .name("rudis-save-file".to_string())
                .spawn(move || {
                    if let Some(dest_path) =
                        rudis_platform::save_file(&sink, "Сохранить вложение", &suggested_name)
                    {
                        let _ = proxy.send_event(DesktopUserEvent::SaveFileChosen {
                            attachment_id,
                            user_id,
                            dest_path,
                        });
                    }
                });
        }
    }

    fn spawn_open_url(&self, url: String) {
        let sink: ExternalRequestSink = self.requests_log.sink().clone();
        let _ = thread::Builder::new()
            .name("rudis-open-url".to_string())
            .spawn(move || {
                let _ = rudis_platform::open_url(&sink, &url);
            });
    }

    fn spawn_reveal_path(&self, path: String) {
        let sink: ExternalRequestSink = self.requests_log.sink().clone();
        let _ = thread::Builder::new()
            .name("rudis-reveal-path".to_string())
            .spawn(move || {
                if let Err(error) = rudis_platform::reveal_path(&sink, Path::new(&path)) {
                    tracing::warn!("Rudis reveal_path failed for {path}: {error}");
                }
            });
    }

    fn bootstrap_window(&mut self, event_loop: &ActiveEventLoop) -> bool {
        let runtime = match gl_runtime::bootstrap(
            event_loop,
            "Rudis",
            self.config.width,
            self.config.height,
            self.saved_window_state.as_ref(),
        ) {
            Ok(runtime) => runtime,
            Err(error) => {
                tracing::error!("Rudis window bootstrap failed: {error}");
                self.exit_error = Some(error);
                event_loop.exit();
                return false;
            }
        };

        runtime.window.set_ime_allowed(true);
        tracing::info!(
            "Rudis graphics: {} ({})",
            runtime.requested_context,
            runtime.executor.gl_version()
        );
        self.runtime = Some(runtime);
        true
    }

    fn reset_gpu_caches_for_new_context(&mut self) {
        self.text_system.reset_atlas();
        self.draw_list.shrink_transient_buffers();

        // UiApp holds private GPU TextureId caches (avatars, chat images,
        // thumbhashes, GIF picker thumbnails, video frames). Recreate UiApp
        // from the live CoreRuntime snapshot so every texture re-uploads into
        // the fresh GlExecutor, while preserving any unsent composer draft.
        let prev_chat_id = self.ui.snapshot().selected_chat_id;
        let prev_composer = self.ui.chat_feed().composer.value().to_string();
        let prev_reply_to = self.ui.chat_feed().reply_to;
        let prev_editing_message_id = self.ui.chat_feed().editing_message_id;

        let snapshot = self.core.snapshot();
        self.last_snapshot_revision = snapshot.revision;
        let mut ui = UiApp::new();
        ui.apply_snapshot(snapshot);
        if ui.snapshot().selected_chat_id == prev_chat_id && prev_chat_id.is_some() {
            if !prev_composer.is_empty() {
                ui.chat_feed_mut().composer.set_value(prev_composer);
            }
            ui.chat_feed_mut().reply_to = prev_reply_to;
            ui.chat_feed_mut().editing_message_id = prev_editing_message_id;
        }
        self.ui = ui;
        self.sync_hotkey_pause();
        self.flush_pending_ui_commands();
    }

    fn close_window_or_ignore(&mut self, event_loop: &ActiveEventLoop) {
        self.sync_snapshot_from_core();
        match decide_window_close_action(&self.ui.snapshot().update) {
            CloseAction::Ignore => {}
            CloseAction::Exit | CloseAction::MinimizeToTray => {
                if self.runtime.is_some() {
                    self.persist_window_state();
                }
                event_loop.exit();
            }
        }
    }

    fn minimize_to_tray_or_exit(&mut self, event_loop: &ActiveEventLoop) {
        self.sync_snapshot_from_core();
        let snapshot = self.ui.snapshot();
        let minimize_enabled = snapshot.settings.minimize_to_tray;
        match decide_close_action(
            minimize_enabled,
            self.tray_available(),
            snapshot.auth_phase,
            &snapshot.update,
        ) {
            CloseAction::Ignore => {}
            CloseAction::MinimizeToTray => {
                self.ui.exit_call_fullscreen();
                self.persist_window_state();
                self.saved_window_state = Some(self.window_state.clone());
                match tray_hide_strategy(is_wayland_event_loop(event_loop)) {
                    TrayHideStrategy::DropWindow => {
                        self.runtime = None;
                        self.draw_list.shrink_transient_buffers();
                        rudis_platform::trim_allocator();
                    }
                    TrayHideStrategy::HideWindow => {
                        if let Some(runtime) = self.runtime.as_ref() {
                            runtime.window.set_fullscreen(false);
                            if let Some(native) = runtime.window.native() {
                                native.set_visible(false);
                            }
                        }
                    }
                }
                self.last_fullscreen = false;
                self.last_cursor = UiCursor::Default;
                self.cursor_physical = None;
                self.hidden_to_tray = true;
                self.window_focused = false;
                self.dispatch_ui_event(event_loop, UiInputEvent::FocusChanged(false));
            }
            CloseAction::Exit => {
                if self.runtime.is_some() {
                    self.persist_window_state();
                }
                event_loop.exit();
            }
        }
    }

    fn drain_tray_commands(&mut self, event_loop: &ActiveEventLoop) -> bool {
        while let Some(cmd) = self.tray.as_ref().and_then(TrayHandle::poll_command) {
            match cmd {
                TrayCommand::ShowWindow => self.restore_from_tray(event_loop),
                TrayCommand::Quit => {
                    self.sync_snapshot_from_core();
                    if should_ignore_tray_quit(&self.ui.snapshot().update) {
                        continue;
                    }
                    if self.runtime.is_some() {
                        self.persist_window_state();
                    }
                    event_loop.exit();
                    return true;
                }
            }
        }
        false
    }

    fn restore_from_tray(&mut self, event_loop: &ActiveEventLoop) {
        match decide_tray_restore_action(self.runtime.is_some()) {
            TrayRestoreAction::RecreateWindow => {
                self.reset_gpu_caches_for_new_context();
                if !self.bootstrap_window(event_loop) {
                    return;
                }
                self.hidden_to_tray = false;
                let should_maximize = self
                    .saved_window_state
                    .as_ref()
                    .is_some_and(|state| state.maximized);
                if let Some(runtime) = self.runtime.as_ref() {
                    if let Some(native) = runtime.window.native() {
                        native.set_visible(true);
                        if should_maximize {
                            native.set_maximized(true);
                        }
                        native.focus_window();
                        native.request_user_attention(Some(UserAttentionType::Informational));
                    }
                    runtime.window.request_redraw();
                }
                self.redraw_needed = true;
            }
            TrayRestoreAction::RevealExisting => {
                self.hidden_to_tray = false;
                if let Some(runtime) = self.runtime.as_ref() {
                    if let Some(native) = runtime.window.native() {
                        native.set_minimized(false);
                        native.set_visible(true);
                        native.focus_window();
                    }
                    runtime.window.request_redraw();
                }
                self.redraw_needed = true;
            }
        }
    }

    fn active_video_streaming(&self) -> bool {
        let snap = self.ui.snapshot();
        snap.camera_preview_active
            || snap.active_call.as_ref().is_some_and(|c| {
                c.camera_on
                    || c.local_screen_share.is_some()
                    || c.participants
                        .iter()
                        .any(|p| p.camera_on || p.screen_sharing)
            })
    }

    fn active_call_or_audio(&self) -> bool {
        let snap = self.ui.snapshot();
        snap.active_call.is_some() || snap.incoming_call.is_some() || snap.mic_test_active
    }

    fn cursor_blink_active(&self) -> bool {
        !self.hidden_to_tray && self.window_focused && self.ui.is_any_text_input_focused()
    }

    fn render_frame(&mut self) {
        self.sync_snapshot_from_core();
        let video_render_start = poll_video_frames_timed(&self.core, &mut self.ui);

        let scale = self.current_scale();
        let Some(size) = self.runtime.as_ref().map(|r| r.window.inner_size()) else {
            return;
        };
        if size.width == 0 || size.height == 0 {
            return;
        }
        let viewport = Viewport::new(size.width, size.height, scale);
        self.ui.render(
            &mut self.draw_list,
            &mut self.text_system,
            &mut self.icons,
            viewport,
        );
        self.flush_pending_ui_commands();
        let desired_cursor = self.ui.desired_cursor();
        let desired_fullscreen = self.ui.is_call_fullscreen();
        let Some(runtime) = self.runtime.as_mut() else {
            return;
        };
        if desired_fullscreen != self.last_fullscreen {
            runtime.window.set_fullscreen(desired_fullscreen);
            self.last_fullscreen = desired_fullscreen;
        }
        if desired_cursor != self.last_cursor {
            runtime.window.set_cursor(map_ui_cursor(desired_cursor));
            self.last_cursor = desired_cursor;
        }
        runtime.executor.execute(&self.draw_list);
        if let Some(started_at) = video_render_start {
            self.core
                .record_video_render_ms(started_at.elapsed().as_secs_f32() * 1000.0);
        }
        if let Err(error) = runtime.surface.swap_buffers(&runtime.context) {
            tracing::warn!("Rudis swap_buffers failed: {error}");
        }
        rudis_platform::finish_present();
        self.rendered_frames = self.rendered_frames.saturating_add(1);
        self.redraw_needed = false;
    }
}

impl ApplicationHandler<DesktopUserEvent> for RudisDesktopApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if !should_create_window_on_resume(self.runtime.is_some(), self.hidden_to_tray) {
            return;
        }
        if !self.bootstrap_window(event_loop) {
            return;
        }

        if self.tray.is_none() {
            let tray_proxy = self.proxy.clone();
            self.tray = Some(TrayHandle::new_with_wake("Rudis", move || {
                let _ = tray_proxy.send_event(DesktopUserEvent::TrayWake);
            }));
        }

        if self.pending_initial_reveal {
            self.pending_initial_reveal = false;
            self.render_frame();
            let should_maximize = std::mem::take(&mut self.pending_initial_maximize);
            if let Some(runtime) = self.runtime.as_ref() {
                if let Some(native) = runtime.window.native() {
                    native.set_visible(true);
                    if should_maximize {
                        native.set_maximized(true);
                    }
                    native.focus_window();
                }
                if should_maximize || self.rendered_frames == 0 {
                    runtime.window.request_redraw();
                }
            }
        } else if let Some(runtime) = self.runtime.as_ref() {
            runtime.window.request_redraw();
        }

        rudis_platform::trim_allocator();

        if let Some(ms) = self.config.smoke_exit_ms {
            self.smoke_deadline = Some(Instant::now() + Duration::from_millis(ms));
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: DesktopUserEvent) {
        match event {
            DesktopUserEvent::RestartForUpdate(prepared) => {
                if self.runtime.is_some() {
                    self.persist_window_state();
                }
                self.pending_update = Some(prepared);
                event_loop.exit();
            }
            DesktopUserEvent::Shutdown => {
                // Guaranteed clean exit on SIGTERM/SIGINT regardless of minimize_to_tray.
                if self.runtime.is_some() {
                    self.persist_window_state();
                }
                event_loop.exit();
            }
            DesktopUserEvent::CoreWake => {
                let had_pick_error = self.drain_file_pick_errors();
                if (self.sync_snapshot_from_core() || had_pick_error)
                    && !self.hidden_to_tray
                    && let Some(runtime) = self.runtime.as_ref()
                {
                    runtime.window.request_redraw();
                }
            }
            DesktopUserEvent::TrayWake => {
                let _ = self.drain_tray_commands(event_loop);
            }
            DesktopUserEvent::UnreadBadge(count) => {
                if let Some(tray) = self.tray.as_ref() {
                    tray.set_unread_badge(count);
                }
            }
            DesktopUserEvent::ClipboardText(text) => {
                self.dispatch_ui_event(event_loop, UiInputEvent::ClipboardText(text));
            }
            DesktopUserEvent::FilePicked {
                expected_user_id,
                target_chat_id,
                mode,
                filename,
                mime_type,
                bytes,
            } => {
                let snapshot = self.ui.snapshot();
                let current_user_id = snapshot.me.as_ref().map(|u| u.id);
                if !is_expected_authenticated_user(
                    snapshot.auth_phase,
                    current_user_id,
                    expected_user_id,
                ) {
                    tracing::debug!(
                        ?expected_user_id,
                        ?current_user_id,
                        auth_phase = ?snapshot.auth_phase,
                        "ignoring stale FilePicked after logout or account switch"
                    );
                    return;
                }
                self.dispatch_ui_event(
                    event_loop,
                    UiInputEvent::FilePicked {
                        target_chat_id,
                        mode,
                        filename,
                        mime_type,
                        bytes,
                    },
                );
            }
            DesktopUserEvent::AvatarPicked {
                expected_user_id,
                filename,
                bytes,
            } => {
                let snapshot = self.ui.snapshot();
                let current_user_id = snapshot.me.as_ref().map(|u| u.id);
                if !is_expected_authenticated_user(
                    snapshot.auth_phase,
                    current_user_id,
                    expected_user_id,
                ) {
                    tracing::debug!(
                        ?expected_user_id,
                        ?current_user_id,
                        auth_phase = ?snapshot.auth_phase,
                        "ignoring stale AvatarPicked after logout or account switch"
                    );
                    return;
                }
                self.ui.set_profile_avatar_error(None);
                let _ = self
                    .core
                    .send_command(CoreCommand::UploadMyAvatar { bytes, filename });
                self.redraw_needed = true;
            }
            DesktopUserEvent::AvatarPickFailed {
                expected_user_id,
                message,
            } => {
                let snapshot = self.ui.snapshot();
                let current_user_id = snapshot.me.as_ref().map(|u| u.id);
                if !is_expected_authenticated_user(
                    snapshot.auth_phase,
                    current_user_id,
                    expected_user_id,
                ) {
                    tracing::debug!(
                        ?expected_user_id,
                        ?current_user_id,
                        auth_phase = ?snapshot.auth_phase,
                        "ignoring stale AvatarPickFailed after logout or account switch"
                    );
                    return;
                }
                self.ui.set_profile_avatar_error(Some(message));
                self.redraw_needed = true;
                if !self.hidden_to_tray
                    && let Some(runtime) = self.runtime.as_ref()
                {
                    runtime.window.request_redraw();
                }
            }
            DesktopUserEvent::SaveFileChosen {
                attachment_id,
                user_id,
                dest_path,
            } => {
                let snapshot = self.ui.snapshot();
                let current_user_id = snapshot.me.as_ref().map(|u| u.id);
                if user_id.is_none() || current_user_id != user_id {
                    tracing::debug!(
                        ?attachment_id,
                        ?user_id,
                        ?current_user_id,
                        "ignoring stale SaveFileChosen after logout or account switch"
                    );
                    return;
                }
                let current_state = snapshot.attachment_states.get(&attachment_id);
                match register_pending_save(
                    &mut self.pending_saves,
                    attachment_id,
                    current_user_id,
                    dest_path,
                    current_state,
                ) {
                    SaveRegistrationOutcome::CopyNow {
                        rel_path,
                        dest_path,
                    } => {
                        self.spawn_copy_attachment_to_dest(rel_path, dest_path);
                    }
                    SaveRegistrationOutcome::NeedDownload => {
                        let _ = self.core.send_command(CoreCommand::DownloadAttachment {
                            attachment_id,
                            save_path: None,
                        });
                    }
                }
            }
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.close_window_or_ignore(event_loop);
            }
            WindowEvent::Moved(pos) => {
                if !self.last_fullscreen
                    && let Some(runtime) = self.runtime.as_ref()
                    && let Some(native) = runtime.window.native()
                    && !native.is_minimized().unwrap_or(false)
                {
                    let maximized = native.is_maximized();
                    self.window_state.maximized = maximized;
                    if !maximized && pos.x > -16000 && pos.y > -16000 {
                        self.window_state.x = Some(pos.x);
                        self.window_state.y = Some(pos.y);
                    }
                }
            }
            WindowEvent::Resized(new_size) => {
                if let Some(runtime) = self.runtime.as_ref() {
                    if !self.last_fullscreen
                        && let Some(native) = runtime.window.native()
                        && !native.is_minimized().unwrap_or(false)
                    {
                        let maximized = native.is_maximized();
                        self.window_state.maximized = maximized;
                        if !maximized && new_size.width >= 480 && new_size.height >= 360 {
                            self.window_state.width = new_size.width;
                            self.window_state.height = new_size.height;
                        }
                    }
                    if let (Some(width), Some(height)) = (
                        NonZeroU32::new(new_size.width),
                        NonZeroU32::new(new_size.height),
                    ) {
                        runtime.surface.resize(&runtime.context, width, height);
                        runtime.window.request_redraw();
                        self.redraw_needed = true;
                    }
                }
            }
            WindowEvent::HoveredFile(path) => {
                let filename = path.file_name().map(|s| s.to_string_lossy().into_owned());
                self.dispatch_ui_event(event_loop, UiInputEvent::FileDragHover { filename });
            }
            WindowEvent::HoveredFileCancelled => {
                self.dispatch_ui_event(event_loop, UiInputEvent::FileDragCancel);
            }
            WindowEvent::DroppedFile(path) => {
                self.dispatch_ui_event(event_loop, UiInputEvent::FileDragCancel);
                let active_chat_id = self.ui.snapshot().selected_chat_id;
                match classify_file_drop(self.can_accept_file_drop_surface(), active_chat_id) {
                    FileDropDecision::Accept(target_chat_id) => {
                        self.enqueue_dropped_file(path, target_chat_id);
                    }
                    FileDropDecision::RejectNoActiveChat(message) => {
                        tracing::info!(
                            path = %path.display(),
                            "file drop rejected: no active chat selected"
                        );
                        self.ui.set_local_error(message);
                        self.redraw_needed = true;
                        if !self.hidden_to_tray
                            && let Some(runtime) = self.runtime.as_ref()
                        {
                            runtime.window.request_redraw();
                        }
                    }
                    FileDropDecision::Ignore => {
                        tracing::debug!(
                            path = %path.display(),
                            "file drop ignored: UI cannot accept drops right now"
                        );
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let scale = self.current_scale();
                if let Some((px, py)) = self.cursor_physical {
                    self.cursor_dp = (px as f32 / scale, py as f32 / scale);
                }
                if let Some(runtime) = self.runtime.as_ref() {
                    runtime.window.request_redraw();
                    self.redraw_needed = true;
                }
            }
            WindowEvent::Focused(focused) => {
                if focused && self.hidden_to_tray {
                    self.restore_from_tray(event_loop);
                }
                self.window_focused = focused;
                self.dispatch_ui_event(event_loop, UiInputEvent::FocusChanged(focused));
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.raw_modifiers = mods.state();
                self.modifiers = translate_modifiers(mods.state());
                self.dispatch_ui_event(event_loop, UiInputEvent::ModifiersChanged(self.modifiers));
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.cursor_physical = Some((position.x, position.y));
                let scale = self.current_scale();
                let x_dp = position.x as f32 / scale;
                let y_dp = position.y as f32 / scale;
                self.cursor_dp = (x_dp, y_dp);
                self.dispatch_ui_event(event_loop, UiInputEvent::MouseMove { x_dp, y_dp });
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let Some(kind) = (match button {
                    MouseButton::Left => Some(MouseButtonKind::Left),
                    MouseButton::Right => Some(MouseButtonKind::Right),
                    MouseButton::Middle => Some(MouseButtonKind::Middle),
                    MouseButton::Back => Some(MouseButtonKind::Back),
                    MouseButton::Forward => Some(MouseButtonKind::Forward),
                    _ => None,
                }) else {
                    return;
                };
                let ui_state = match state {
                    WinitElementState::Pressed => UiElementState::Pressed,
                    WinitElementState::Released => UiElementState::Released,
                };
                let (x_dp, y_dp) = self.cursor_dp;
                self.dispatch_ui_event(
                    event_loop,
                    UiInputEvent::MouseButton {
                        button: kind,
                        state: ui_state,
                        x_dp,
                        y_dp,
                        modifiers: self.modifiers,
                    },
                );
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let scale = self.current_scale();
                let (delta_x_dp, delta_y_dp) = translate_scroll_delta(delta, scale);
                let (x_dp, y_dp) = self.cursor_dp;
                self.dispatch_ui_event(
                    event_loop,
                    UiInputEvent::Scroll {
                        delta_x_dp,
                        delta_y_dp,
                        x_dp,
                        y_dp,
                    },
                );
            }
            WindowEvent::KeyboardInput {
                event,
                is_synthetic,
                ..
            } => {
                if is_synthetic && event.state == WinitElementState::Pressed {
                    return;
                }
                let physical_key = winit_physical_key_to_hotkey_key(event.physical_key);
                match event.state {
                    WinitElementState::Pressed => {
                        if !self.ui.is_capturing_hotkey()
                            && let Some(zoom_action) =
                                detect_ui_zoom_shortcut(&event, self.modifiers)
                        {
                            self.apply_ui_zoom(event_loop, zoom_action);
                            return;
                        }
                        if let Some(key) = translate_key(&event) {
                            self.dispatch_ui_event(
                                event_loop,
                                UiInputEvent::KeyDown {
                                    key,
                                    modifiers: self.modifiers,
                                    physical_key,
                                },
                            );
                        }
                        if let Some(text) = extract_printable_text(&event, self.raw_modifiers) {
                            self.dispatch_ui_event(event_loop, UiInputEvent::Text(text));
                        }
                    }
                    WinitElementState::Released => {
                        if let Some(key) = translate_key(&event) {
                            self.dispatch_ui_event(
                                event_loop,
                                UiInputEvent::KeyUp {
                                    key,
                                    modifiers: self.modifiers,
                                    physical_key,
                                },
                            );
                        }
                    }
                }
            }
            WindowEvent::Ime(ime) => match ime {
                Ime::Preedit(text, cursor) => {
                    self.dispatch_ui_event(event_loop, UiInputEvent::ImePreedit { text, cursor });
                }
                Ime::Commit(text) => {
                    self.dispatch_ui_event(event_loop, UiInputEvent::ImeCommit(text));
                }
                Ime::Enabled | Ime::Disabled => {}
            },
            WindowEvent::RedrawRequested => {
                self.render_frame();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.drain_tray_commands(event_loop) {
            return;
        }
        self.poll_global_hotkeys();

        let now = Instant::now();
        if let Some(deadline) = self.smoke_deadline
            && now >= deadline
        {
            let rss = rudis_platform::current_process_memory_kb()
                .map(|kb| format!("{kb} KiB"))
                .unwrap_or_else(|| "unavailable".to_string());
            eprintln!(
                "Rudis smoke exit: frames={}, rss={rss}",
                self.rendered_frames
            );
            event_loop.exit();
            return;
        }

        let active_video = !self.hidden_to_tray && self.active_video_streaming();
        let active_call = !self.hidden_to_tray && self.active_call_or_audio();
        let cursor_blink = self.cursor_blink_active();

        let mut timer_fired = false;
        if active_video {
            let due = self
                .next_video_tick
                .get_or_insert(now + VIDEO_FRAME_INTERVAL);
            if now >= *due {
                *due = now + VIDEO_FRAME_INTERVAL;
                timer_fired = true;
            }
        } else {
            self.next_video_tick = None;
        }

        if active_call {
            let due = self.next_call_tick.get_or_insert(now + CALL_TICK_INTERVAL);
            if now >= *due {
                *due = now + CALL_TICK_INTERVAL;
                timer_fired = true;
            }
        } else {
            self.next_call_tick = None;
        }

        if cursor_blink {
            let due = self
                .next_cursor_tick
                .get_or_insert(now + CURSOR_BLINK_INTERVAL);
            if now >= *due {
                *due = now + CURSOR_BLINK_INTERVAL;
                timer_fired = true;
            }
        } else {
            self.next_cursor_tick = None;
        }

        let (poll_animation, anim_tick) = if !self.hidden_to_tray
            && (self.ui.has_active_animations() || self.ui.next_animation_wake().is_some())
        {
            let dt = self
                .last_anim_tick
                .map(|t| t.elapsed().as_secs_f32().clamp(0.0, 1.0))
                .unwrap_or(0.0);
            self.last_anim_tick = Some(now);
            if self.ui.tick_animations(dt) {
                timer_fired = true;
            }
            self.flush_pending_ui_commands();
            if self.ui.members_search().next_search_wake_ms().is_some() {
                let snapshot = self.ui.snapshot().clone();
                if let Some(action) = self.ui.tick_search_debounce(dt, &snapshot) {
                    self.process_ui_actions(event_loop, vec![action]);
                    timer_fired = true;
                } else if self.ui.members_search().next_search_wake_ms().is_none() {
                    timer_fired = true;
                }
            }
            if self.ui.has_smooth_animations() {
                (true, None)
            } else if let Some(wake) = self.ui.next_animation_wake() {
                (false, Some(now + wake))
            } else {
                self.last_anim_tick = None;
                (false, None)
            }
        } else {
            self.last_anim_tick = None;
            (false, None)
        };

        if (self.redraw_needed || timer_fired)
            && !self.hidden_to_tray
            && let Some(runtime) = self.runtime.as_ref()
        {
            runtime.window.request_redraw();
            self.redraw_needed = false;
        }

        update_hotkey_poll_deadline(
            &mut self.next_hotkey_tick,
            now,
            self.hotkeys
                .poll_interval(self.ui.snapshot().active_call.is_some()),
        );

        let mut inputs = control_flow_inputs_for_state(
            self.hidden_to_tray,
            self.next_video_tick,
            self.next_call_tick,
            self.next_cursor_tick,
            self.smoke_deadline,
        );
        if !self.hidden_to_tray {
            inputs.poll_animation = poll_animation;
            inputs.next_timer = anim_tick;
        }
        if let Some(hk_tick) = self.next_hotkey_tick {
            inputs.next_timer = Some(match inputs.next_timer {
                Some(existing) => existing.min(hk_tick),
                None => hk_tick,
            });
        }
        let flow = compute_control_flow(now, inputs);
        event_loop.set_control_flow(flow);
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // Tear down GL/EGL resources and the native window while the event loop
        // (and its Wayland display connection) is still alive.
        let _ = self.runtime.take();
    }
}

enum DesktopSessionOutcome {
    Exited,
    RestartForUpdate(PreparedUpdate),
    Failed(String),
}

fn run_desktop_session(
    config: DesktopConfig,
    client_log_path: Option<PathBuf>,
) -> DesktopSessionOutcome {
    let event_loop = match EventLoop::<DesktopUserEvent>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            return DesktopSessionOutcome::Failed(format!(
                "Rudis failed to create event loop: {error}"
            ));
        }
    };

    let proxy = event_loop.create_proxy();
    let _signal_guard = spawn_shutdown_signal_listener(proxy.clone());

    let storage = Arc::new(PlatformStateStorage::from_app_paths());
    let storage_root = storage.root().to_path_buf();
    let secret_store = Arc::new(PlatformSecretStore::from_app_paths());
    let media = create_media_engine();
    let notifications = Arc::new(PlatformNotificationSink::new(proxy.clone()));
    let waker = Arc::new(EventLoopUiWaker::new(proxy.clone()));
    let update_installer = Arc::new(PlatformUpdateInstaller::new(proxy.clone()));
    let core_config =
        CoreRuntimeConfig::for_desktop(update_installer).with_part_storage(storage.clone());

    let core = match CoreRuntime::with_config(
        storage,
        secret_store,
        media,
        notifications,
        waker,
        core_config,
    ) {
        Ok(core) => core,
        Err(error) => {
            return DesktopSessionOutcome::Failed(format!(
                "Rudis failed to start core runtime: {error}"
            ));
        }
    };
    core.set_client_log_path(client_log_path.map(|p| p.display().to_string()));

    let mut app = RudisDesktopApp::new(config, core, storage_root, proxy);
    if let Err(error) = event_loop.run_app(&mut app) {
        return DesktopSessionOutcome::Failed(format!("Rudis event loop error: {error}"));
    }

    if let Some(error) = app.exit_error.take() {
        return DesktopSessionOutcome::Failed(error);
    }

    if let Some(prepared) = app.pending_update.take() {
        return DesktopSessionOutcome::RestartForUpdate(prepared);
    }

    DesktopSessionOutcome::Exited
}

fn main() -> std::process::ExitCode {
    rudis_platform::configure_allocator();
    let _ = rustls::crypto::ring::default_provider().install_default();

    if let Some(root) = std::env::var_os("RUDIS_APP_ROOT").filter(|v| !v.is_empty()) {
        let _ = rudis_platform::set_app_root_override(PathBuf::from(root));
    }

    let client_log_path = logging::init_desktop_logging();

    let launch_mode = match parse_cli_args(std::env::args_os()) {
        Ok(mode) => mode,
        Err(message) => {
            eprintln!("{message}");
            return std::process::ExitCode::FAILURE;
        }
    };

    let config = match launch_mode {
        DesktopLaunchMode::ApplyUpdate {
            source_dir,
            target_dir,
            wait_stdin,
            relaunch,
        } => {
            return match rudis_platform::updater::run_apply_update_cli(
                &source_dir,
                &target_dir,
                wait_stdin,
                relaunch,
            ) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(error) => {
                    tracing::error!("Rudis --apply-update failed: {error}");
                    eprintln!("{error}");
                    std::process::ExitCode::FAILURE
                }
            };
        }
        DesktopLaunchMode::ApplyInstaller {
            installer,
            target_dir,
            wait_stdin,
            relaunch,
        } => {
            return match rudis_platform::updater::run_apply_installer_cli(
                &installer,
                &target_dir,
                wait_stdin,
                relaunch,
            ) {
                Ok(()) => std::process::ExitCode::SUCCESS,
                Err(error) => {
                    tracing::error!("Rudis --apply-installer failed: {error}");
                    eprintln!("{error}");
                    std::process::ExitCode::FAILURE
                }
            };
        }
        DesktopLaunchMode::Normal {
            config,
            cleanup_update,
        } => {
            if let Some(stage_dir) = cleanup_update {
                let _ = thread::Builder::new()
                    .name("rudis-update-cleanup".to_string())
                    .spawn(move || {
                        if let Err(error) =
                            rudis_platform::updater::run_cleanup_update_cli(&stage_dir)
                        {
                            tracing::warn!("Rudis --cleanup-update failed: {error}");
                        }
                    });
            }
            config
        }
    };

    rudis_platform::initialize_gui_application();

    match run_desktop_session(config, client_log_path) {
        DesktopSessionOutcome::Exited => std::process::ExitCode::SUCCESS,
        DesktopSessionOutcome::RestartForUpdate(prepared) => {
            if let Err(error) = rudis_platform::updater::finalize_and_restart(prepared) {
                tracing::error!("Rudis finalize_and_restart failed: {error}");
                eprintln!("Rudis failed to restart for update: {error}");
                return std::process::ExitCode::FAILURE;
            }
            std::process::ExitCode::SUCCESS
        }
        DesktopSessionOutcome::Failed(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[path = "main_tests.rs"]
mod tests;
