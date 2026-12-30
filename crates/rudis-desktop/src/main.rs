mod gl_runtime;
mod platform_bridges;

use gl_runtime::BootstrappedWindow;
use glutin::surface::GlSurface;
use platform_bridges::{
    DesktopUserEvent, EventLoopUiWaker, PendingAttachmentSave, PlatformNotificationSink,
    PlatformSecretStore, PlatformStateStorage, SaveRegistrationOutcome,
    collect_completed_attachment_saves, create_media_engine, dispatch_dialog_then_background,
    register_pending_save,
};
use rudis_core::ui_contract::CoreCommand;
use rudis_core::{CoreRuntime, StateStorage};
use rudis_draw::{DrawList, Executor, TextureIds};
use rudis_platform::tray::{TrayCommand, TrayHandle};
use rudis_platform::{Clipboard, ExternalRequestLog, ExternalRequestSink};
use rudis_text::{BitmapEmojiRaster, IconRasterizer, SystemFallbackFonts, TextSystem};
use rudis_ui::{
    ElementState as UiElementState, FilePickMode, KeyCode as UiKeyCode, Modifiers, MouseButtonKind,
    UiAction, UiApp, UiInputEvent, Viewport,
};
use std::collections::HashMap;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use uuid::Uuid;
use winit::application::ApplicationHandler;
use winit::event::{
    ElementState as WinitElementState, Ime, KeyEvent, MouseButton, MouseScrollDelta, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode as WinitPhysicalKey, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{UserAttentionType, WindowId};

const DEFAULT_WIDTH: f64 = 1120.0;
const DEFAULT_HEIGHT: f64 = 720.0;
const SCROLL_LINE_STEP_DP: f32 = 40.0;
const DEFAULT_MAX_ATTACHMENT_BYTES: u64 = 100 * 1024 * 1024;
const VIDEO_FRAME_INTERVAL: Duration = Duration::from_millis(16);
const CALL_TICK_INTERVAL: Duration = Duration::from_millis(100);
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Debug, PartialEq)]
struct DesktopConfig {
    smoke_exit_ms: Option<u64>,
    width: f64,
    height: f64,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            smoke_exit_ms: None,
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
        }
    }
}

fn parse_cli_args(args: impl IntoIterator<Item = String>) -> Result<DesktopConfig, String> {
    let mut config = DesktopConfig::default();
    let mut iter = args.into_iter();
    let _program = iter.next();

    while let Some(arg) = iter.next() {
        if arg == "--smoke-exit-ms" {
            let value = iter
                .next()
                .ok_or_else(|| "--smoke-exit-ms requires a millisecond value".to_string())?;
            let ms = value
                .parse::<u64>()
                .map_err(|_| format!("invalid --smoke-exit-ms value: {value}"))?;
            config.smoke_exit_ms = Some(ms);
        } else if let Some(value) = arg.strip_prefix("--smoke-exit-ms=") {
            let ms = value
                .parse::<u64>()
                .map_err(|_| format!("invalid --smoke-exit-ms value: {value}"))?;
            config.smoke_exit_ms = Some(ms);
        } else if arg == "--help" || arg == "-h" {
            return Err("Usage: rudis-desktop [--smoke-exit-ms <milliseconds>]".to_string());
        } else {
            return Err(format!("unknown argument: {arg}"));
        }
    }

    Ok(config)
}

/// Decision made on `WindowEvent::CloseRequested`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CloseAction {
    MinimizeToTray,
    Exit,
}

/// Decides whether closing the window hides it to the system tray or exits cleanly.
///
/// If `minimize_to_tray` is enabled but no OS tray is available, the application exits
/// cleanly instead of hiding the window with no way to restore it.
fn decide_close_action(minimize_to_tray: bool, tray_available: bool) -> CloseAction {
    if minimize_to_tray && tray_available {
        CloseAction::MinimizeToTray
    } else {
        CloseAction::Exit
    }
}

/// Inputs driving the `winit` event loop [`ControlFlow`] policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ControlFlowInputs {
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
/// Returns [`ControlFlow::Wait`] in idle (~0% CPU) and [`ControlFlow::WaitUntil`]
/// only when video frames, active call ticks, cursor blink, or an explicit timer
/// require a scheduled wakeup.
fn compute_control_flow(now: Instant, inputs: ControlFlowInputs) -> ControlFlow {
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

fn open_pick_file_dialog(sink: &ExternalRequestSink, mode: FilePickMode) -> Option<PathBuf> {
    match mode {
        FilePickMode::Image => rudis_platform::pick_file_with_filter(
            sink,
            "Выберите изображение",
            "Images",
            &["png", "jpg", "jpeg", "webp", "gif", "bmp"],
        ),
        FilePickMode::File => rudis_platform::pick_file(sink, "Выберите файл"),
    }
}

fn format_attachment_limit(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} МБ", bytes / MIB)
    } else if bytes >= MIB {
        format!("{:.1} МБ", bytes as f64 / MIB as f64)
    } else {
        format!("{bytes} байт")
    }
}

fn read_picked_file_event(
    mode: FilePickMode,
    path: &Path,
    max_attachment_bytes: u64,
) -> Result<DesktopUserEvent, String> {
    let meta =
        std::fs::metadata(path).map_err(|err| format!("Не удалось прочитать файл: {err}"))?;
    let size = meta.len();
    if size > max_attachment_bytes {
        return Err(format!(
            "Файл слишком большой ({} байт; лимит сервера — {})",
            size,
            format_attachment_limit(max_attachment_bytes)
        ));
    }
    let bytes = std::fs::read(path).map_err(|err| format!("Не удалось прочитать файл: {err}"))?;
    if bytes.len() as u64 > max_attachment_bytes {
        return Err(format!(
            "Файл слишком большой ({} байт; лимит сервера — {})",
            bytes.len(),
            format_attachment_limit(max_attachment_bytes)
        ));
    }
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment.bin")
        .to_string();
    let mime_type = guess_mime_type(path).to_string();
    Ok(DesktopUserEvent::FilePicked {
        mode,
        filename,
        mime_type,
        bytes,
    })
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

fn translate_modifiers(state: ModifiersState) -> Modifiers {
    Modifiers {
        shift: state.shift_key(),
        ctrl: state.control_key(),
        alt: state.alt_key(),
        meta: state.super_key(),
    }
}

fn translate_key(event: &KeyEvent) -> Option<UiKeyCode> {
    if let Key::Named(named) = &event.logical_key {
        let mapped = match named {
            NamedKey::Enter => Some(UiKeyCode::Enter),
            NamedKey::Backspace => Some(UiKeyCode::Backspace),
            NamedKey::Delete => Some(UiKeyCode::Delete),
            NamedKey::Tab => Some(UiKeyCode::Tab),
            NamedKey::Escape => Some(UiKeyCode::Escape),
            NamedKey::ArrowLeft => Some(UiKeyCode::Left),
            NamedKey::ArrowRight => Some(UiKeyCode::Right),
            NamedKey::ArrowUp => Some(UiKeyCode::Up),
            NamedKey::ArrowDown => Some(UiKeyCode::Down),
            NamedKey::Home => Some(UiKeyCode::Home),
            NamedKey::End => Some(UiKeyCode::End),
            NamedKey::Space => Some(UiKeyCode::Space),
            _ => None,
        };
        if mapped.is_some() {
            return mapped;
        }
    }

    if let PhysicalKey::Code(code) = event.physical_key {
        return Some(match code {
            WinitPhysicalKey::Enter | WinitPhysicalKey::NumpadEnter => UiKeyCode::Enter,
            WinitPhysicalKey::Backspace => UiKeyCode::Backspace,
            WinitPhysicalKey::Delete => UiKeyCode::Delete,
            WinitPhysicalKey::Tab => UiKeyCode::Tab,
            WinitPhysicalKey::Escape => UiKeyCode::Escape,
            WinitPhysicalKey::ArrowLeft => UiKeyCode::Left,
            WinitPhysicalKey::ArrowRight => UiKeyCode::Right,
            WinitPhysicalKey::ArrowUp => UiKeyCode::Up,
            WinitPhysicalKey::ArrowDown => UiKeyCode::Down,
            WinitPhysicalKey::Home => UiKeyCode::Home,
            WinitPhysicalKey::End => UiKeyCode::End,
            WinitPhysicalKey::KeyA => UiKeyCode::A,
            WinitPhysicalKey::KeyC => UiKeyCode::C,
            WinitPhysicalKey::KeyM => UiKeyCode::M,
            WinitPhysicalKey::KeyV => UiKeyCode::V,
            WinitPhysicalKey::KeyX => UiKeyCode::X,
            WinitPhysicalKey::Space => UiKeyCode::Space,
            other => UiKeyCode::Other(other as u32),
        });
    }

    if let Key::Character(text) = &event.logical_key {
        let mut chars = text.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            return match ch.to_ascii_lowercase() {
                'a' => Some(UiKeyCode::A),
                'c' => Some(UiKeyCode::C),
                'm' => Some(UiKeyCode::M),
                'v' => Some(UiKeyCode::V),
                'x' => Some(UiKeyCode::X),
                ' ' => Some(UiKeyCode::Space),
                _ => None,
            };
        }
    }

    None
}

fn extract_printable_text(event: &KeyEvent, raw_modifiers: ModifiersState) -> Option<String> {
    if !rudis_platform::text_input_modifiers_allowed(raw_modifiers) {
        return None;
    }
    let text = event.text.as_deref()?;
    let filtered: String = text.chars().filter(|ch| !ch.is_control()).collect();
    if filtered.is_empty() {
        None
    } else {
        Some(filtered)
    }
}

fn guess_mime_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("pdf") => "application/pdf",
        Some("txt") | Some("md") | Some("log") => "text/plain",
        Some("json") => "application/json",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

enum ClipboardCommand {
    Copy(String),
    Paste,
}

/// Lazily spawned clipboard worker thread so idle memory/threads stay at zero
/// and `arboard` calls never block the `winit` UI thread.
struct LazyClipboardWorker {
    tx: Option<mpsc::Sender<ClipboardCommand>>,
    proxy: EventLoopProxy<DesktopUserEvent>,
}

impl LazyClipboardWorker {
    fn new(proxy: EventLoopProxy<DesktopUserEvent>) -> Self {
        Self { tx: None, proxy }
    }

    fn send(&mut self, cmd: ClipboardCommand) {
        if self.tx.is_none() {
            let (tx, rx) = mpsc::channel::<ClipboardCommand>();
            let proxy = self.proxy.clone();
            if thread::Builder::new()
                .name("rudis-clipboard".to_string())
                .spawn(move || {
                    let mut clipboard = Clipboard::deferred_system();
                    while let Ok(command) = rx.recv() {
                        match command {
                            ClipboardCommand::Copy(text) => {
                                let _ = clipboard.set_text(text);
                            }
                            ClipboardCommand::Paste => {
                                if let Ok(text) = clipboard.get_text() {
                                    let _ = proxy.send_event(DesktopUserEvent::ClipboardText(text));
                                }
                            }
                        }
                    }
                })
                .is_ok()
            {
                self.tx = Some(tx);
            }
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }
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

struct RudisDesktopApp {
    config: DesktopConfig,
    core: CoreRuntime,
    storage_root: PathBuf,
    proxy: EventLoopProxy<DesktopUserEvent>,
    requests_log: ExternalRequestLog,
    clipboard: LazyClipboardWorker,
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
    cursor_dp: (f32, f32),
    redraw_needed: bool,
    next_video_tick: Option<Instant>,
    next_call_tick: Option<Instant>,
    next_cursor_tick: Option<Instant>,
    smoke_deadline: Option<Instant>,
    rendered_frames: u64,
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
        let mut ui = UiApp::new();
        ui.apply_snapshot(initial_snapshot);
        let (file_pick_error_tx, file_pick_error_rx) = mpsc::channel();

        Self {
            config,
            core,
            storage_root,
            clipboard: LazyClipboardWorker::new(proxy.clone()),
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
            cursor_dp: (0.0, 0.0),
            redraw_needed: true,
            next_video_tick: None,
            next_call_tick: None,
            next_cursor_tick: None,
            smoke_deadline: None,
            rendered_frames: 0,
            exit_error: None,
        }
    }

    fn tray_available(&self) -> bool {
        self.tray.as_ref().is_some_and(TrayHandle::is_active)
    }

    fn current_scale(&self) -> f32 {
        self.runtime
            .as_ref()
            .map(|r| {
                let s = r.window.scale_factor() as f32;
                if s.is_finite() && s > 0.0 { s } else { 1.0 }
            })
            .unwrap_or(1.0)
    }

    fn sync_snapshot_from_core(&mut self) -> bool {
        let snapshot = self.core.snapshot();
        if snapshot.revision == self.last_snapshot_revision {
            return false;
        }
        self.last_snapshot_revision = snapshot.revision;

        let is_in_call = snapshot.active_call.is_some();
        handle_call_exit_reclamation(&mut self.was_in_call, is_in_call, &mut self.draw_list);
        self.flush_completed_attachment_saves(&snapshot);
        self.ui.apply_snapshot(snapshot);
        self.redraw_needed = true;
        true
    }

    fn flush_completed_attachment_saves(&mut self, snapshot: &rudis_core::AppStateSnapshot) {
        let ready_to_copy = collect_completed_attachment_saves(
            &mut self.pending_saves,
            &snapshot.attachment_states,
        );
        for (_, rel_path, dest_path) in ready_to_copy {
            self.spawn_copy_attachment_to_dest(rel_path, dest_path);
        }
    }

    fn spawn_copy_attachment_to_dest(&self, rel_path: String, dest_path: PathBuf) {
        let storage = PlatformStateStorage::new(self.storage_root.clone());
        let _ = thread::Builder::new()
            .name("rudis-save-copy".to_string())
            .spawn(move || {
                if let Ok(Some(bytes)) = storage.read_file(&rel_path) {
                    let _ = rudis_platform::atomic_write(&dest_path, &bytes);
                }
            });
    }

    fn dispatch_ui_event(&mut self, event_loop: &ActiveEventLoop, event: UiInputEvent) {
        let actions = self.ui.handle_event(event);
        self.redraw_needed = true;
        self.process_ui_actions(event_loop, actions);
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
                UiAction::RequestPaste => {
                    self.clipboard.send(ClipboardCommand::Paste);
                }
                UiAction::PickFile { mode } => {
                    self.spawn_pick_file(mode);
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
                UiAction::MinimizeToTray => {
                    self.minimize_to_tray_or_exit(event_loop);
                }
                UiAction::Quit => {
                    event_loop.exit();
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

    fn spawn_pick_file(&self, mode: FilePickMode) {
        let sink: ExternalRequestSink = self.requests_log.sink().clone();
        let proxy = self.proxy.clone();
        let error_tx = self.file_pick_error_tx.clone();
        let max_attachment_bytes = self
            .ui
            .snapshot()
            .server_info
            .as_ref()
            .and_then(|info| u64::try_from(info.max_attachment_bytes).ok())
            .filter(|&limit| limit > 0)
            .unwrap_or(DEFAULT_MAX_ATTACHMENT_BYTES);
        dispatch_dialog_then_background(
            rudis_platform::native_dialog_requires_main_thread(),
            "rudis-pick-file",
            move || open_pick_file_dialog(&sink, mode),
            move |path| match read_picked_file_event(mode, &path, max_attachment_bytes) {
                Ok(event) => {
                    let _ = proxy.send_event(event);
                }
                Err(message) => {
                    let _ = error_tx.send(message);
                    let _ = proxy.send_event(DesktopUserEvent::CoreWake);
                }
            },
        );
    }

    fn spawn_save_file(&self, suggested_name: String, attachment_id: Uuid) {
        let sink: ExternalRequestSink = self.requests_log.sink().clone();
        let proxy = self.proxy.clone();
        if rudis_platform::native_dialog_requires_main_thread() {
            if let Some(dest_path) =
                rudis_platform::save_file(&sink, "Сохранить вложение", &suggested_name)
            {
                let _ = proxy.send_event(DesktopUserEvent::SaveFileChosen {
                    attachment_id,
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

    fn minimize_to_tray_or_exit(&mut self, event_loop: &ActiveEventLoop) {
        let minimize_enabled = self.ui.snapshot().settings.minimize_to_tray;
        match decide_close_action(minimize_enabled, self.tray_available()) {
            CloseAction::MinimizeToTray => {
                if let Some(runtime) = self.runtime.as_ref()
                    && let Some(native) = runtime.window.native()
                {
                    native.set_visible(false);
                }
                self.hidden_to_tray = true;
                self.window_focused = false;
                self.dispatch_ui_event(event_loop, UiInputEvent::FocusChanged(false));
            }
            CloseAction::Exit => {
                event_loop.exit();
            }
        }
    }

    fn drain_tray_commands(&mut self, event_loop: &ActiveEventLoop) -> bool {
        while let Some(cmd) = self.tray.as_ref().and_then(TrayHandle::poll_command) {
            match cmd {
                TrayCommand::ShowWindow => self.restore_from_tray(),
                TrayCommand::Quit => {
                    event_loop.exit();
                    return true;
                }
            }
        }
        false
    }

    fn restore_from_tray(&mut self) {
        self.hidden_to_tray = false;
        if let Some(runtime) = self.runtime.as_ref() {
            if let Some(native) = runtime.window.native() {
                native.set_visible(true);
                native.set_minimized(false);
                // Best-effort focus on Wayland (compositors may ignore focus_window without an
                // xdg-activation token, so also hint user attention).
                native.focus_window();
                native.request_user_attention(Some(UserAttentionType::Informational));
            }
            runtime.window.request_redraw();
        }
        self.redraw_needed = true;
    }

    fn active_video_streaming(&self) -> bool {
        let snap = self.ui.snapshot();
        snap.camera_preview_active
            || snap
                .active_call
                .as_ref()
                .is_some_and(|c| c.camera_on || c.participants.iter().any(|p| p.camera_on))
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
        self.core.poll_video_frames(&mut self.ui);

        let Some(runtime) = self.runtime.as_mut() else {
            return;
        };
        let size = runtime.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let scale = runtime.window.scale_factor() as f32;
        let viewport = Viewport::new(size.width, size.height, scale);
        self.ui.render(
            &mut self.draw_list,
            &mut self.text_system,
            &mut self.icons,
            viewport,
        );
        runtime.executor.execute(&self.draw_list);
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
        if self.runtime.is_some() {
            return;
        }
        let runtime =
            match gl_runtime::bootstrap(event_loop, "Rudis", self.config.width, self.config.height)
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    self.exit_error = Some(error);
                    event_loop.exit();
                    return;
                }
            };

        runtime.window.set_ime_allowed(true);
        tracing::info!(
            "Rudis graphics: {} ({})",
            runtime.requested_context,
            runtime.executor.gl_version()
        );
        runtime.window.request_redraw();
        self.runtime = Some(runtime);

        if self.tray.is_none() {
            let tray_proxy = self.proxy.clone();
            self.tray = Some(TrayHandle::new_with_wake("Rudis", move || {
                let _ = tray_proxy.send_event(DesktopUserEvent::TrayWake);
            }));
        }

        rudis_platform::trim_allocator();

        if let Some(ms) = self.config.smoke_exit_ms {
            self.smoke_deadline = Some(Instant::now() + Duration::from_millis(ms));
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: DesktopUserEvent) {
        match event {
            DesktopUserEvent::Shutdown => {
                // Guaranteed clean exit on SIGTERM/SIGINT regardless of minimize_to_tray.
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
                mode,
                filename,
                mime_type,
                bytes,
            } => {
                self.dispatch_ui_event(
                    event_loop,
                    UiInputEvent::FilePicked {
                        mode,
                        filename,
                        mime_type,
                        bytes,
                    },
                );
            }
            DesktopUserEvent::SaveFileChosen {
                attachment_id,
                dest_path,
            } => {
                let current_state = self.ui.snapshot().attachment_states.get(&attachment_id);
                match register_pending_save(
                    &mut self.pending_saves,
                    attachment_id,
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
                self.minimize_to_tray_or_exit(event_loop);
            }
            WindowEvent::Resized(new_size) => {
                if let Some(runtime) = self.runtime.as_ref()
                    && let (Some(width), Some(height)) = (
                        NonZeroU32::new(new_size.width),
                        NonZeroU32::new(new_size.height),
                    )
                {
                    runtime.surface.resize(&runtime.context, width, height);
                    runtime.window.request_redraw();
                    self.redraw_needed = true;
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(runtime) = self.runtime.as_ref() {
                    runtime.window.request_redraw();
                    self.redraw_needed = true;
                }
            }
            WindowEvent::Focused(focused) => {
                self.window_focused = focused;
                self.dispatch_ui_event(event_loop, UiInputEvent::FocusChanged(focused));
            }
            WindowEvent::ModifiersChanged(mods) => {
                self.raw_modifiers = mods.state();
                self.modifiers = translate_modifiers(mods.state());
            }
            WindowEvent::CursorMoved { position, .. } => {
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
                match event.state {
                    WinitElementState::Pressed => {
                        if let Some(key) = translate_key(&event) {
                            self.dispatch_ui_event(
                                event_loop,
                                UiInputEvent::KeyDown {
                                    key,
                                    modifiers: self.modifiers,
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

        if (self.redraw_needed || timer_fired)
            && !self.hidden_to_tray
            && let Some(runtime) = self.runtime.as_ref()
        {
            runtime.window.request_redraw();
            self.redraw_needed = false;
        }

        let inputs = control_flow_inputs_for_state(
            self.hidden_to_tray,
            self.next_video_tick,
            self.next_call_tick,
            self.next_cursor_tick,
            self.smoke_deadline,
        );
        let flow = compute_control_flow(now, inputs);
        event_loop.set_control_flow(flow);
    }
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

fn main() -> std::process::ExitCode {
    rudis_platform::configure_allocator();
    let _ = rustls::crypto::ring::default_provider().install_default();

    if let Some(root) = std::env::var_os("RUDIS_APP_ROOT").filter(|v| !v.is_empty()) {
        let _ = rudis_platform::set_app_root_override(PathBuf::from(root));
    }

    init_tracing();
    rudis_platform::initialize_gui_application();

    let config = match parse_cli_args(std::env::args()) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{message}");
            return std::process::ExitCode::FAILURE;
        }
    };

    let event_loop = match EventLoop::<DesktopUserEvent>::with_user_event().build() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            eprintln!("Rudis failed to create event loop: {error}");
            return std::process::ExitCode::FAILURE;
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

    let core = match CoreRuntime::new(storage, secret_store, media, notifications, waker) {
        Ok(core) => core,
        Err(error) => {
            eprintln!("Rudis failed to start core runtime: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };

    let mut app = RudisDesktopApp::new(config, core, storage_root, proxy);
    if let Err(error) = event_loop.run_app(&mut app) {
        eprintln!("Rudis event loop error: {error}");
        return std::process::ExitCode::FAILURE;
    }

    if let Some(error) = app.exit_error {
        eprintln!("{error}");
        return std::process::ExitCode::FAILURE;
    }

    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;
    use rudis_draw::{Rect, palette};

    #[test]
    fn cli_args_parse_defaults_and_smoke_exit_forms() {
        let default = parse_cli_args(["rudis-desktop".to_string()]).unwrap();
        assert_eq!(default.smoke_exit_ms, None);

        let separate = parse_cli_args([
            "rudis-desktop".to_string(),
            "--smoke-exit-ms".to_string(),
            "250".to_string(),
        ])
        .unwrap();
        assert_eq!(separate.smoke_exit_ms, Some(250));

        let inline =
            parse_cli_args(["rudis-desktop".to_string(), "--smoke-exit-ms=0".to_string()]).unwrap();
        assert_eq!(inline.smoke_exit_ms, Some(0));

        assert!(
            parse_cli_args(["rudis-desktop".to_string(), "--smoke-exit-ms".to_string()]).is_err()
        );
        assert!(
            parse_cli_args([
                "rudis-desktop".to_string(),
                "--smoke-exit-ms=abc".to_string()
            ])
            .is_err()
        );
        assert!(parse_cli_args(["rudis-desktop".to_string(), "--unknown".to_string()]).is_err());
    }

    #[test]
    fn control_flow_policy_waits_when_idle_and_wait_until_when_active() {
        let now = Instant::now();

        // Pure idle returns ControlFlow::Wait (~0% idle CPU).
        assert_eq!(
            compute_control_flow(now, ControlFlowInputs::default()),
            ControlFlow::Wait
        );

        // Active video schedules WaitUntil at VIDEO_FRAME_INTERVAL.
        assert_eq!(
            compute_control_flow(
                now,
                ControlFlowInputs {
                    active_video: true,
                    ..ControlFlowInputs::default()
                }
            ),
            ControlFlow::WaitUntil(now + VIDEO_FRAME_INTERVAL)
        );

        // Active call schedules WaitUntil at CALL_TICK_INTERVAL.
        assert_eq!(
            compute_control_flow(
                now,
                ControlFlowInputs {
                    active_call: true,
                    ..ControlFlowInputs::default()
                }
            ),
            ControlFlow::WaitUntil(now + CALL_TICK_INTERVAL)
        );

        // Cursor blink schedules WaitUntil at CURSOR_BLINK_INTERVAL.
        assert_eq!(
            compute_control_flow(
                now,
                ControlFlowInputs {
                    cursor_blink_active: true,
                    ..ControlFlowInputs::default()
                }
            ),
            ControlFlow::WaitUntil(now + CURSOR_BLINK_INTERVAL)
        );

        // Stored next_*_tick deadlines take precedence over now + INTERVAL.
        let saved_tick = now + Duration::from_millis(7);
        assert_eq!(
            compute_control_flow(
                now,
                ControlFlowInputs {
                    active_call: true,
                    next_call_tick: Some(saved_tick),
                    ..ControlFlowInputs::default()
                }
            ),
            ControlFlow::WaitUntil(saved_tick)
        );

        // Explicit timer / smoke deadline chooses the earliest deadline.
        let soon = now + Duration::from_millis(5);
        assert_eq!(
            compute_control_flow(
                now,
                ControlFlowInputs {
                    active_video: true,
                    active_call: true,
                    cursor_blink_active: true,
                    next_timer: Some(now + Duration::from_millis(250)),
                    smoke_deadline: Some(soon),
                    ..ControlFlowInputs::default()
                }
            ),
            ControlFlow::WaitUntil(soon)
        );
    }

    #[test]
    fn close_requested_exits_when_tray_unavailable_even_if_minimize_enabled() {
        assert_eq!(decide_close_action(true, true), CloseAction::MinimizeToTray);
        assert_eq!(decide_close_action(true, false), CloseAction::Exit);
        assert_eq!(decide_close_action(false, true), CloseAction::Exit);
        assert_eq!(decide_close_action(false, false), CloseAction::Exit);
    }

    #[test]
    fn call_exit_transition_reclaims_draw_list_buffers() {
        let mut list = DrawList::new();
        list.begin(1280, 720, 1.0, Some(palette::BG));
        for i in 0..256 {
            list.rect(Rect::new(i as f32, 0.0, 4.0, 4.0), palette::ACCENT);
        }
        let mut was_in_call = false;
        assert!(!handle_call_exit_reclamation(
            &mut was_in_call,
            true,
            &mut list
        ));
        assert!(was_in_call);

        assert!(!handle_call_exit_reclamation(
            &mut was_in_call,
            true,
            &mut list
        ));
        assert!(handle_call_exit_reclamation(
            &mut was_in_call,
            false,
            &mut list
        ));
        assert!(!was_in_call);
        assert!(!handle_call_exit_reclamation(
            &mut was_in_call,
            false,
            &mut list
        ));
    }

    #[test]
    fn hidden_to_tray_idle_uses_control_flow_wait_without_polling() {
        let now = Instant::now();
        let idle_hidden = control_flow_inputs_for_state(true, None, None, None, None);
        assert_eq!(compute_control_flow(now, idle_hidden), ControlFlow::Wait);

        let hidden_with_inactive_render = control_flow_inputs_for_state(
            true,
            Some(now + VIDEO_FRAME_INTERVAL),
            Some(now + CALL_TICK_INTERVAL),
            Some(now + CURSOR_BLINK_INTERVAL),
            None,
        );
        assert_eq!(
            compute_control_flow(now, hidden_with_inactive_render),
            ControlFlow::Wait
        );
    }

    #[test]
    fn mouse_wheel_scroll_delta_inverts_y_to_positive_down() {
        // Wheel down in winit is negative Y -> positive delta_y_dp in rudis-ui.
        let (dx, dy) = translate_scroll_delta(MouseScrollDelta::LineDelta(1.0, -2.0), 1.0);
        assert_eq!(dx, SCROLL_LINE_STEP_DP);
        assert_eq!(dy, 2.0 * SCROLL_LINE_STEP_DP);

        // Wheel up in winit is positive Y -> negative delta_y_dp in rudis-ui.
        let (px, py) = translate_scroll_delta(
            MouseScrollDelta::PixelDelta(winit::dpi::PhysicalPosition::new(10.0, 20.0)),
            2.0,
        );
        assert_eq!(px, 5.0);
        assert_eq!(py, -10.0);
    }

    #[test]
    fn read_picked_file_event_enforces_size_limit_and_reports_errors() {
        let dir = std::env::temp_dir().join(format!("rudis-pick-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let small_path = dir.join("small.txt");
        std::fs::write(&small_path, b"hello").unwrap();
        let ok = read_picked_file_event(FilePickMode::File, &small_path, 16)
            .expect("file within limit should succeed");
        match ok {
            DesktopUserEvent::FilePicked {
                mode,
                filename,
                bytes,
                ..
            } => {
                assert_eq!(mode, FilePickMode::File);
                assert_eq!(filename, "small.txt");
                assert_eq!(bytes, b"hello");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let big_path = dir.join("big.bin");
        std::fs::write(&big_path, vec![0u8; 32]).unwrap();
        let err = read_picked_file_event(FilePickMode::File, &big_path, 16)
            .expect_err("oversized file must be rejected before reading");
        assert!(err.contains("слишком большой"), "unexpected error: {err}");

        let missing_path = dir.join("does-not-exist.bin");
        let missing_err = read_picked_file_event(FilePickMode::File, &missing_path, 16)
            .expect_err("missing file must return an error");
        assert!(
            missing_err.contains("Не удалось прочитать файл"),
            "unexpected error: {missing_err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
