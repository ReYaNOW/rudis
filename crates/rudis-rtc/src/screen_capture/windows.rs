//! Windows screen capture backend (`windows-capture = "=2.0.1"` WGC + `wasapi = "0.29.0"`
//! process loopback on a dedicated MTA COM thread).
//!
//! The pure audio-mode planning logic (`resolve_windows_audio_plan`) is compiled on all
//! platforms so unit tests can verify the strict privacy invariant (no silent fallback from
//! `Application` to `System`).

use rudis_core::traits::{ScreenAudioMode, ScreenFrameRate};

/// Minimum Windows build supporting WASAPI process-tree loopback (`ActivateAudioInterfaceAsync`
/// with `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS` — Windows 10 Server 2022 / Windows 11).
pub const WINDOWS_PROCESS_LOOPBACK_MIN_BUILD: u32 = 20_348;

/// Resolved Windows screen-share audio capture plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WindowsAudioPlan {
    /// No screen audio requested.
    Disabled,
    /// Isolated per-application process-tree loopback (`PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`).
    ApplicationLoopback { pid: u32 },
    /// System audio excluding Rudis's own process tree (`PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`).
    SystemExcludeSelfPid { self_pid: u32 },
    /// Legacy render-device loopback used ONLY when the user explicitly selected `System` and
    /// exclude-PID process loopback is unavailable (Windows < build 20348).
    SystemRenderLoopback { echo_warning: Option<String> },
    /// Audio cannot be captured (e.g., `Application` isolation failed); video continues without audio.
    Unavailable { reason: String },
}

/// Resolve the Windows WASAPI audio plan for `mode`.
///
/// **Privacy invariant:** when `mode` is `ScreenAudioMode::Application`, any failure (missing PID,
/// Windows build `< 20348`, or activation failure on a protected process) returns
/// [`WindowsAudioPlan::Unavailable`] and **NEVER** falls back to `System` or render-device loopback.
#[must_use]
pub fn resolve_windows_audio_plan(
    mode: &ScreenAudioMode,
    os_build: u32,
    app_activation_ok: bool,
    exclude_pid_ok: bool,
    self_pid: u32,
) -> WindowsAudioPlan {
    match mode {
        ScreenAudioMode::None => WindowsAudioPlan::Disabled,
        ScreenAudioMode::Application { pid, .. } => {
            let Some(target_pid) = *pid else {
                return WindowsAudioPlan::Unavailable {
                    reason: "Для захвата звука приложения не указан PID процесса".to_string(),
                };
            };
            if os_build < WINDOWS_PROCESS_LOOPBACK_MIN_BUILD {
                return WindowsAudioPlan::Unavailable {
                    reason: format!(
                        "Изолированный захват звука приложения требует Windows 11 / build {WINDOWS_PROCESS_LOOPBACK_MIN_BUILD}+"
                    ),
                };
            }
            if !app_activation_ok {
                return WindowsAudioPlan::Unavailable {
                    reason: "Не удалось изолировать звук выбранного приложения".to_string(),
                };
            }
            WindowsAudioPlan::ApplicationLoopback { pid: target_pid }
        }
        ScreenAudioMode::System => {
            if os_build >= WINDOWS_PROCESS_LOOPBACK_MIN_BUILD && exclude_pid_ok {
                WindowsAudioPlan::SystemExcludeSelfPid { self_pid }
            } else {
                WindowsAudioPlan::SystemRenderLoopback {
                    echo_warning: Some(
                        "Захват системного звука без исключения звонка может вызывать эхо (Windows < 20348)"
                            .to_string(),
                    ),
                }
            }
        }
    }
}

/// Convert [`ScreenFrameRate`] to its numeric frames-per-second target.
#[must_use]
pub fn screen_frame_rate_fps(fps: ScreenFrameRate) -> u32 {
    match fps {
        ScreenFrameRate::Fps30 => 30,
        ScreenFrameRate::Fps60 => 60,
    }
}

/// Jitter tolerance subtracted from the nominal frame interval so 60 Hz / 30 Hz capture callbacks
/// arriving slightly early due to OS timer granularity are not dropped.
const PACING_JITTER_TOLERANCE_US: i64 = 2_000;

/// Decide whether a captured frame at `now_us` should be accepted for `target_fps` given the
/// previously emitted frame timestamp `last_emitted_us`.
///
/// Frames arriving earlier than `(1_000_000 / target_fps) - PACING_JITTER_TOLERANCE_US`
/// microseconds after `last_emitted_us` are dropped so WGC can stay at native cadence while
/// supporting dynamic `30 <-> 60 FPS` pacing without double-pacing 60 Hz displays. The first frame
/// (`last_emitted_us == None`) is always accepted.
#[must_use]
pub fn should_accept_paced_frame(
    last_emitted_us: Option<i64>,
    now_us: i64,
    target_fps: u32,
) -> bool {
    let Some(prev_us) = last_emitted_us else {
        return true;
    };
    let min_interval_us =
        (1_000_000_i64 / i64::from(target_fps.max(1))).saturating_sub(PACING_JITTER_TOLERANCE_US);
    now_us.saturating_sub(prev_us) >= min_interval_us.max(0)
}

/// Windows places minimized top-level windows at off-screen sentinel coordinates
/// around `(-32000, -32000)`. A threshold of `-16000` on both axes safely rejects
/// minimized sentinels while preserving normal windows on negative-coordinate
/// secondary monitors (e.g. `left = -1920` or `-3840`).
const MINIMIZED_WINDOW_COORD_SENTINEL: i32 = -16_000;

/// Return `true` when a Win32 `RECT` represents a minimized off-screen window
/// (`left <= -16000 && top <= -16000`) or has empty/inverted dimensions.
#[must_use]
pub const fn is_minimized_window_rect(left: i32, top: i32, right: i32, bottom: i32) -> bool {
    (left <= MINIMIZED_WINDOW_COORD_SENTINEL && top <= MINIMIZED_WINDOW_COORD_SENTINEL)
        || right <= left
        || bottom <= top
}

#[cfg(target_os = "windows")]
mod imp {
    use std::collections::{BTreeMap, VecDeque};
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use rudis_core::traits::{
        AudioAppSourceInfo, MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
        ScreenResolution, ScreenShareConfig, ScreenSourceInfo, ScreenSourceKind,
    };
    use wasapi::{
        AudioClient, DeviceEnumerator, Direction, SampleType, StreamMode, WasapiError, WaveFormat,
    };
    use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
    use windows_capture::frame::Frame;
    use windows_capture::graphics_capture_api::InternalCaptureControl;
    use windows_capture::monitor::Monitor;
    use windows_capture::settings::{
        ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
        MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    };
    use windows_capture::window::Window;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
    use windows_sys::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
    };
    use windows_sys::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId,
        IsIconic, IsWindow, IsWindowVisible,
    };
    use windows_sys::core::BOOL;

    use super::{
        WINDOWS_PROCESS_LOOPBACK_MIN_BUILD, WindowsAudioPlan, is_minimized_window_rect,
        resolve_windows_audio_plan, screen_frame_rate_fps, should_accept_paced_frame,
    };
    use crate::audio::{FRAME_SAMPLES_10MS, TARGET_SAMPLE_RATE};
    use crate::screen_capture::{
        CapturedVideoFrame, ScreenAudioPacket, ScreenCaptureError, ScreenCaptureSession,
        WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS, WindowsAudioReopenDecision, WindowsSourceId,
        checked_capture_rgba_len, decide_windows_audio_reopen, downmix_stereo_to_mono_i16,
        fit_even_dimensions, parse_windows_source_id, scale_rgba_fit, target_bounding_box,
    };

    const WIN_MONITOR_PREFIX: &str = "win:monitor:";
    const WIN_WINDOW_PREFIX: &str = "win:window:";

    unsafe extern "system" fn enum_monitors_cb(
        hmonitor: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        if lparam == 0 {
            return 0;
        }
        // SAFETY: `lparam` points to caller's `Vec<ScreenSourceInfo>` alive for EnumDisplayMonitors.
        let list = unsafe { &mut *(lparam as *mut Vec<ScreenSourceInfo>) };
        let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmonitor, &raw mut info.monitorInfo) } == 0 {
            return 1;
        }
        let rect = info.monitorInfo.rcMonitor;
        let width = u32::try_from(rect.right.saturating_sub(rect.left)).unwrap_or(0);
        let height = u32::try_from(rect.bottom.saturating_sub(rect.top)).unwrap_or(0);
        let is_primary = (info.monitorInfo.dwFlags & 1) != 0;
        let end = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let dev_name = OsString::from_wide(&info.szDevice[..end])
            .to_string_lossy()
            .into_owned();
        let idx = list.len();
        let title = if dev_name.trim().is_empty() {
            format!("Display {}", idx + 1)
        } else {
            dev_name
        };
        list.push(ScreenSourceInfo {
            id: format!("{WIN_MONITOR_PREFIX}{}", hmonitor as isize),
            kind: ScreenSourceKind::Monitor,
            title,
            app_name: None,
            pid: None,
            width,
            height,
            is_primary,
        });
        1
    }

    struct EnumWindowsState {
        sources: Vec<ScreenSourceInfo>,
    }

    unsafe extern "system" fn enum_windows_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if lparam == 0 {
            return 0;
        }
        // SAFETY: `lparam` points to caller's `EnumWindowsState` alive for EnumWindows.
        let state = unsafe { &mut *(lparam as *mut EnumWindowsState) };
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            return 1;
        }
        if unsafe { IsIconic(hwnd) } != 0 {
            return 1;
        }
        let mut cloaked: u32 = 0;
        let dwm_hr = unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_CLOAKED as u32,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
        };
        if dwm_hr == 0 && cloaked != 0 {
            return 1;
        }
        let text_len = unsafe { GetWindowTextLengthW(hwnd) };
        if text_len <= 0 {
            return 1;
        }
        let mut buf = vec![0_u16; (text_len as usize).saturating_add(1)];
        let copied = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        if copied <= 0 {
            return 1;
        }
        let title = OsString::from_wide(&buf[..copied as usize])
            .to_string_lossy()
            .trim()
            .to_string();
        if title.is_empty() {
            return 1;
        }
        let mut pid: u32 = 0;
        unsafe {
            GetWindowThreadProcessId(hwnd, &mut pid);
        }
        if pid == 0 || crate::screen_capture::is_excluded_rudis_pid(pid) {
            return 1;
        }
        let mut rect: RECT = unsafe { std::mem::zeroed() };
        if unsafe { GetWindowRect(hwnd, &mut rect) } == 0 {
            return 1;
        }
        if is_minimized_window_rect(rect.left, rect.top, rect.right, rect.bottom) {
            return 1;
        }
        let width = u32::try_from(rect.right.saturating_sub(rect.left)).unwrap_or(0);
        let height = u32::try_from(rect.bottom.saturating_sub(rect.top)).unwrap_or(0);
        if width < 16 || height < 16 {
            return 1;
        }
        state.sources.push(ScreenSourceInfo {
            id: format!("{WIN_WINDOW_PREFIX}{}", hwnd as isize),
            kind: ScreenSourceKind::Window,
            title,
            app_name: None,
            pid: Some(pid),
            width,
            height,
            is_primary: false,
        });
        1
    }

    /// Enumerate Windows monitors (`EnumDisplayMonitors`) and visible non-cloaked windows (`EnumWindows`).
    pub fn list_video_sources() -> Result<Vec<ScreenSourceInfo>, MediaEngineError> {
        let mut sources = Vec::new();
        // SAFETY: Passing valid mutable Vec pointer to EnumDisplayMonitors callback.
        unsafe {
            let _ = EnumDisplayMonitors(
                std::ptr::null_mut(),
                std::ptr::null(),
                Some(enum_monitors_cb),
                (&mut sources as *mut Vec<ScreenSourceInfo>) as LPARAM,
            );
        }

        let mut win_state = EnumWindowsState {
            sources: Vec::new(),
        };
        // SAFETY: Passing valid mutable state pointer to EnumWindows callback.
        unsafe {
            let _ = EnumWindows(
                Some(enum_windows_cb),
                (&mut win_state as *mut EnumWindowsState) as LPARAM,
            );
        }
        sources.extend(win_state.sources);
        Ok(sources)
    }

    /// Enumerate unique application processes with visible windows for per-PID WASAPI loopback.
    pub fn list_audio_app_sources() -> Result<Vec<AudioAppSourceInfo>, MediaEngineError> {
        let video_sources = list_video_sources()?;
        let mut by_pid: BTreeMap<u32, String> = BTreeMap::new();
        for src in video_sources {
            if src.kind == ScreenSourceKind::Window
                && let Some(pid) = src.pid
            {
                by_pid.entry(pid).or_insert(src.title);
            }
        }
        Ok(by_pid
            .into_iter()
            .map(|(pid, label)| AudioAppSourceInfo {
                id: format!("win:pid:{pid}"),
                pid: Some(pid),
                stream_id: None,
                label,
            })
            .collect())
    }

    struct VideoSlot {
        latest: Option<CapturedVideoFrame>,
        closed_reason: Option<String>,
    }

    struct SharedVideoState {
        slot: Mutex<VideoSlot>,
        cond: Condvar,
        max_w: AtomicU32,
        max_h: AtomicU32,
        target_fps: AtomicU32,
        stopped: AtomicBool,
    }

    impl SharedVideoState {
        fn new(max_w: u32, max_h: u32, target_fps: u32) -> Self {
            Self {
                slot: Mutex::new(VideoSlot {
                    latest: None,
                    closed_reason: None,
                }),
                cond: Condvar::new(),
                max_w: AtomicU32::new(max_w),
                max_h: AtomicU32::new(max_h),
                target_fps: AtomicU32::new(target_fps),
                stopped: AtomicBool::new(false),
            }
        }

        fn push_frame(&self, frame: CapturedVideoFrame) -> Option<Vec<u8>> {
            if let Ok(mut guard) = self.slot.lock() {
                let prev = guard.latest.replace(frame).map(|old| old.rgba);
                self.cond.notify_one();
                return prev;
            }
            None
        }

        fn mark_closed(&self, reason: String) {
            self.stopped.store(true, Ordering::Release);
            if let Ok(mut guard) = self.slot.lock() {
                if guard.closed_reason.is_none() {
                    guard.closed_reason = Some(reason);
                }
                self.cond.notify_all();
            }
        }
    }

    type WgcError = Box<dyn std::error::Error + Send + Sync>;
    type WgcCaptureControl = CaptureControl<WgcHandler, WgcError>;

    struct WgcFlags {
        video_state: Arc<SharedVideoState>,
        is_window: bool,
    }

    struct WgcHandler {
        video_state: Arc<SharedVideoState>,
        is_window: bool,
        nopadding_scratch: Vec<u8>,
        scaled_scratch: Vec<u8>,
        started_at: Instant,
        last_emitted_us: Option<i64>,
    }

    impl GraphicsCaptureApiHandler for WgcHandler {
        type Flags = WgcFlags;
        type Error = WgcError;

        fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
            Ok(Self {
                video_state: ctx.flags.video_state,
                is_window: ctx.flags.is_window,
                nopadding_scratch: Vec::new(),
                scaled_scratch: Vec::new(),
                started_at: Instant::now(),
                last_emitted_us: None,
            })
        }

        fn on_frame_arrived(
            &mut self,
            frame: &mut Frame,
            capture_control: InternalCaptureControl,
        ) -> Result<(), Self::Error> {
            if self.video_state.stopped.load(Ordering::Acquire) {
                capture_control.stop();
                return Ok(());
            }
            let timestamp_us =
                i64::try_from(self.started_at.elapsed().as_micros()).unwrap_or(i64::MAX);
            let target_fps = self.video_state.target_fps.load(Ordering::Acquire);
            if !should_accept_paced_frame(self.last_emitted_us, timestamp_us, target_fps) {
                return Ok(());
            }
            let width = frame.width();
            let height = frame.height();
            let buf = match frame.buffer() {
                Ok(buf) => buf,
                Err(err) => {
                    self.video_state
                        .mark_closed(format!("Ошибка захвата кадра WGC: {err}"));
                    return Err(Box::new(err));
                }
            };
            let raw = buf.as_nopadding_buffer(&mut self.nopadding_scratch);
            let max_w = self.video_state.max_w.load(Ordering::Acquire);
            let max_h = self.video_state.max_h.load(Ordering::Acquire);
            let Some((out_w, out_h)) = fit_even_dimensions(width, height, max_w, max_h) else {
                return Ok(());
            };
            let rgba = if out_w == width && out_h == height {
                let Some(src_bytes) =
                    checked_capture_rgba_len(width, height).and_then(|len| raw.get(..len))
                else {
                    return Ok(());
                };
                self.scaled_scratch.clear();
                self.scaled_scratch.extend_from_slice(src_bytes);
                std::mem::take(&mut self.scaled_scratch)
            } else if scale_rgba_fit(raw, width, height, max_w, max_h, &mut self.scaled_scratch)
                .is_some()
            {
                std::mem::take(&mut self.scaled_scratch)
            } else {
                return Ok(());
            };
            self.last_emitted_us = Some(timestamp_us);
            if let Some(recycled) = self.video_state.push_frame(CapturedVideoFrame {
                width: out_w,
                height: out_h,
                rgba,
                timestamp_us,
            }) {
                self.scaled_scratch = recycled;
            }
            Ok(())
        }

        fn on_closed(&mut self) -> Result<(), Self::Error> {
            let reason = if self.is_window {
                "Окно закрыто".to_string()
            } else {
                "Источник экрана закрыт".to_string()
            };
            self.video_state.mark_closed(reason);
            Ok(())
        }
    }

    impl Drop for WgcHandler {
        fn drop(&mut self) {
            let reason = if self.is_window {
                "Окно закрыто".to_string()
            } else {
                "Источник экрана закрыт".to_string()
            };
            self.video_state.mark_closed(reason);
        }
    }

    fn wasapi_stream_mode() -> StreamMode {
        StreamMode::EventsShared {
            autoconvert: true,
            buffer_duration_hns: 200_000, // 20 ms
        }
    }

    fn is_device_invalidated(err: &WasapiError) -> bool {
        matches!(err, WasapiError::Windows(e) if e.code().0 == 0x8889_0004_u32 as i32)
    }

    #[must_use]
    struct CoUninitializeGuard {
        should_uninit: bool,
    }

    impl Drop for CoUninitializeGuard {
        fn drop(&mut self) {
            if self.should_uninit {
                // SAFETY: Paired with a successful `CoInitializeEx` (`S_OK` or `S_FALSE`) on this
                // thread; bound before any COM objects so they drop before `CoUninitialize`.
                unsafe { CoUninitialize() };
            }
        }
    }

    fn init_com_mta() -> Result<CoUninitializeGuard, String> {
        // SAFETY: Initializes COM in multithreaded apartment mode on the dedicated audio thread.
        let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_MULTITHREADED as u32) };
        match hr {
            S_OK | S_FALSE => Ok(CoUninitializeGuard {
                should_uninit: true,
            }),
            RPC_E_CHANGED_MODE => Err("COM apartment already initialized in STA mode".to_string()),
            other => Err(format!("HRESULT 0x{:08X}", other as u32)),
        }
    }

    fn open_system_render_loopback(wave_format: &WaveFormat) -> Result<AudioClient, WasapiError> {
        let enumerator = DeviceEnumerator::new()?;
        let device = enumerator.get_default_device(Direction::Render)?;
        let mut client = device.get_iaudioclient()?;
        client.initialize_client(wave_format, Direction::Capture, wasapi_stream_mode(), None)?;
        Ok(client)
    }

    fn open_loopback_client(
        plan: &WindowsAudioPlan,
        wave_format: &WaveFormat,
    ) -> Result<AudioClient, String> {
        match plan {
            WindowsAudioPlan::ApplicationLoopback { pid } => {
                // Privacy invariant: NEVER fall back to System on Application failure.
                let mut client = AudioClient::new_application_loopback_client(*pid, true)
                    .join()
                    .map_err(|err| {
                        format!("Не удалось активировать захват звука приложения: {err}")
                    })?;
                client
                    .initialize_client(wave_format, Direction::Capture, wasapi_stream_mode(), None)
                    .map_err(|err| format!("Не удалось изолировать звук приложения: {err}"))?;
                Ok(client)
            }
            WindowsAudioPlan::SystemExcludeSelfPid { self_pid } => {
                let mut client = AudioClient::new_application_loopback_client(*self_pid, false)
                    .join()
                    .map_err(|err| format!("WASAPI exclude-self-PID activation failed: {err}"))?;
                client
                    .initialize_client(wave_format, Direction::Capture, wasapi_stream_mode(), None)
                    .map_err(|err| format!("WASAPI exclude-self-PID init failed: {err}"))?;
                Ok(client)
            }
            WindowsAudioPlan::SystemRenderLoopback { .. } => {
                open_system_render_loopback(wave_format)
                    .map_err(|err| format!("WASAPI render loopback failed: {err}"))
            }
            WindowsAudioPlan::Disabled => Err("WASAPI audio capture is disabled".to_string()),
            WindowsAudioPlan::Unavailable { reason } => Err(reason.clone()),
        }
    }

    struct WasapiAudioWorker {
        stop_flag: Arc<AtomicBool>,
        active: Arc<AtomicBool>,
        unavailable_reason: Arc<Mutex<Option<String>>>,
        rx: mpsc::Receiver<ScreenAudioPacket>,
        done_rx: Option<mpsc::Receiver<()>>,
        thread: Option<JoinHandle<()>>,
    }

    impl WasapiAudioWorker {
        fn start(mode: ScreenAudioMode) -> Self {
            let stop_flag = Arc::new(AtomicBool::new(false));
            let active = Arc::new(AtomicBool::new(false));
            let unavailable_reason = Arc::new(Mutex::new(None));
            let (tx, rx) = mpsc::sync_channel::<ScreenAudioPacket>(32);

            if matches!(mode, ScreenAudioMode::None) {
                return Self {
                    stop_flag,
                    active,
                    unavailable_reason,
                    rx,
                    done_rx: None,
                    thread: None,
                };
            }

            let sf = Arc::clone(&stop_flag);
            let act = Arc::clone(&active);
            let unavail = Arc::clone(&unavailable_reason);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);
            let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);

            let thread = thread::Builder::new()
                .name("rudis-wasapi-screen-audio".to_string())
                .spawn(move || {
                    // Dropping `_done_tx` on any return or panic unblocks `stop()`'s watchdog.
                    let _done_tx = done_tx;
                    let _com_guard = match init_com_mta() {
                        Ok(guard) => guard,
                        Err(err) => {
                            if let Ok(mut g) = unavail.lock() {
                                *g = Some(format!("WASAPI MTA init failed: {err}"));
                            }
                            let _ = ready_tx.send(());
                            return;
                        }
                    };

                    // Explicit 48 kHz stereo S16 WaveFormat with AUTOCONVERTPCM | SRC_DEFAULT_QUALITY.
                    // Never call `get_mixformat()` or `get_buffer_size()` on process loopback clients!
                    let wave_format = WaveFormat::new(
                        16,
                        16,
                        SampleType::Int,
                        TARGET_SAMPLE_RATE as usize,
                        2,
                        None,
                    );

                    let self_pid = std::process::id();

                    let (active_plan, mut client): (WindowsAudioPlan, AudioClient) = match &mode {
                        ScreenAudioMode::None => {
                            let _ = ready_tx.send(());
                            return;
                        }
                        ScreenAudioMode::Application { pid, .. } => {
                            let Some(target_pid) = *pid else {
                                let plan = resolve_windows_audio_plan(
                                    &mode,
                                    WINDOWS_PROCESS_LOOPBACK_MIN_BUILD,
                                    false,
                                    false,
                                    self_pid,
                                );
                                if let WindowsAudioPlan::Unavailable { reason } = plan
                                    && let Ok(mut g) = unavail.lock()
                                {
                                    *g = Some(reason);
                                }
                                let _ = ready_tx.send(());
                                return;
                            };
                            let plan = WindowsAudioPlan::ApplicationLoopback { pid: target_pid };
                            match open_loopback_client(&plan, &wave_format) {
                                Ok(client) => (plan, client),
                                Err(err) => {
                                    if let Ok(mut g) = unavail.lock() {
                                        *g = Some(err);
                                    }
                                    let _ = ready_tx.send(());
                                    return;
                                }
                            }
                        }
                        ScreenAudioMode::System => {
                            // Prefer exclude-self-PID process loopback to prevent call audio echo.
                            let exclude_plan = WindowsAudioPlan::SystemExcludeSelfPid { self_pid };
                            let render_plan =
                                WindowsAudioPlan::SystemRenderLoopback { echo_warning: None };
                            if let Ok(client) = open_loopback_client(&exclude_plan, &wave_format) {
                                (exclude_plan, client)
                            } else if let Ok(client) =
                                open_loopback_client(&render_plan, &wave_format)
                            {
                                // Fallback only for explicit `System` selection on Windows < 20348.
                                if let Ok(mut g) = unavail.lock() {
                                    *g = Some(
                                        "Системный звук захватывается без исключения звонка (возможно эхо)"
                                            .to_string(),
                                    );
                                }
                                (render_plan, client)
                            } else {
                                if let Ok(mut g) = unavail.lock() {
                                    *g = Some(
                                        "Не удалось запустить захват системного звука".to_string(),
                                    );
                                }
                                let _ = ready_tx.send(());
                                return;
                            }
                        }
                    };

                    let mut ready_tx = Some(ready_tx);
                    let mut byte_queue: VecDeque<u8> = VecDeque::with_capacity(8192);
                    let mut stereo_scratch: Vec<i16> = Vec::with_capacity(FRAME_SAMPLES_10MS * 2);
                    let mut mono_scratch: Vec<i16> = Vec::with_capacity(FRAME_SAMPLES_10MS);
                    let mut mono_accum: Vec<i16> = Vec::with_capacity(FRAME_SAMPLES_10MS * 2);
                    let mut reopen_attempts: u32 = 0;

                    loop {
                        if sf.load(Ordering::Acquire) {
                            break;
                        }
                        let Ok(event_handle) = client.set_get_eventhandle() else {
                            act.store(false, Ordering::Release);
                            if let Ok(mut g) = unavail.lock() {
                                *g = Some("WASAPI event handle unavailable".to_string());
                            }
                            if let Some(rtx) = ready_tx.take() {
                                let _ = rtx.send(());
                            }
                            break;
                        };
                        let Ok(capture_client) = client.get_audiocaptureclient() else {
                            act.store(false, Ordering::Release);
                            if let Ok(mut g) = unavail.lock() {
                                *g = Some("WASAPI capture client unavailable".to_string());
                            }
                            if let Some(rtx) = ready_tx.take() {
                                let _ = rtx.send(());
                            }
                            break;
                        };
                        if sf.load(Ordering::Acquire) {
                            break;
                        }
                        if let Err(err) = client.start_stream() {
                            act.store(false, Ordering::Release);
                            if let Ok(mut g) = unavail.lock() {
                                *g = Some(format!("WASAPI start_stream failed: {err}"));
                            }
                            if let Some(rtx) = ready_tx.take() {
                                let _ = rtx.send(());
                            }
                            break;
                        }

                        if sf.load(Ordering::Acquire) {
                            let _ = client.stop_stream();
                            break;
                        }
                        act.store(true, Ordering::Release);
                        if let Some(rtx) = ready_tx.take() {
                            let _ = rtx.send(());
                        }

                        let mut need_reopen = false;
                        while !sf.load(Ordering::Acquire) {
                            if let Err(err) = event_handle.wait_for_event(50)
                                && is_device_invalidated(&err)
                            {
                                if decide_windows_audio_reopen(
                                    &active_plan,
                                    true,
                                    reopen_attempts,
                                    WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                                ) == WindowsAudioReopenDecision::Reopen
                                {
                                    need_reopen = true;
                                } else {
                                    act.store(false, Ordering::Release);
                                    if let Ok(mut g) = unavail.lock() {
                                        *g = Some(
                                            "Превышен лимит переподключений устройства вывода WASAPI"
                                                .to_string(),
                                        );
                                    }
                                }
                                break;
                            }
                            if sf.load(Ordering::Acquire) {
                                break;
                            }
                            if let Err(err) =
                                capture_client.read_from_device_to_deque(&mut byte_queue)
                            {
                                if decide_windows_audio_reopen(
                                    &active_plan,
                                    is_device_invalidated(&err),
                                    reopen_attempts,
                                    WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                                ) == WindowsAudioReopenDecision::Reopen
                                {
                                    need_reopen = true;
                                    break;
                                }
                                act.store(false, Ordering::Release);
                                if let Ok(mut g) = unavail.lock() {
                                    *g = Some("Поток захвата звука WASAPI прерван".to_string());
                                }
                                break;
                            }
                            let full_frames = byte_queue.len() / 4;
                            if full_frames == 0 {
                                continue;
                            }
                            reopen_attempts = 0;
                            stereo_scratch.clear();
                            for _ in 0..full_frames {
                                let (Some(b0), Some(b1), Some(b2), Some(b3)) = (
                                    byte_queue.pop_front(),
                                    byte_queue.pop_front(),
                                    byte_queue.pop_front(),
                                    byte_queue.pop_front(),
                                ) else {
                                    break;
                                };
                                stereo_scratch.push(i16::from_le_bytes([b0, b1]));
                                stereo_scratch.push(i16::from_le_bytes([b2, b3]));
                            }
                            downmix_stereo_to_mono_i16(&stereo_scratch, &mut mono_scratch);
                            mono_accum.extend_from_slice(&mono_scratch);
                            while mono_accum.len() >= FRAME_SAMPLES_10MS {
                                let samples: Vec<i16> =
                                    mono_accum.drain(..FRAME_SAMPLES_10MS).collect();
                                let _ = tx.try_send(ScreenAudioPacket {
                                    samples,
                                    sample_rate: TARGET_SAMPLE_RATE,
                                });
                            }
                        }

                        let _ = client.stop_stream();
                        if !need_reopen || sf.load(Ordering::Acquire) {
                            break;
                        }

                        // Reopen active WASAPI loopback client after AUDCLNT_E_DEVICE_INVALIDATED
                        // with bounded retry attempts and backoff.
                        reopen_attempts = reopen_attempts.saturating_add(1);
                        byte_queue.clear();
                        mono_accum.clear();
                        let mut reopened: Option<AudioClient> = None;
                        for _ in 0..10 {
                            for _ in 0..4 {
                                if sf.load(Ordering::Acquire) {
                                    break;
                                }
                                thread::sleep(Duration::from_millis(50));
                            }
                            if sf.load(Ordering::Acquire) {
                                break;
                            }
                            if let Ok(new_client) =
                                open_loopback_client(&active_plan, &wave_format)
                            {
                                reopened = Some(new_client);
                                break;
                            }
                        }
                        if let Some(new_client) = reopened {
                            client = new_client;
                        } else {
                            act.store(false, Ordering::Release);
                            if let Ok(mut g) = unavail.lock() {
                                *g = Some(
                                    "Не удалось переоткрыть устройство вывода WASAPI".to_string(),
                                );
                            }
                            break;
                        }
                    }

                    act.store(false, Ordering::Release);
                })
                .ok();

            if thread.is_none() {
                active.store(false, Ordering::Release);
                if let Ok(mut g) = unavailable_reason.lock()
                    && g.is_none()
                {
                    *g = Some("Не удалось запустить поток захвата звука WASAPI".to_string());
                }
            } else {
                match ready_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(()) => {}
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        stop_flag.store(true, Ordering::Release);
                        active.store(false, Ordering::Release);
                        if let Ok(mut g) = unavailable_reason.lock()
                            && g.is_none()
                        {
                            *g = Some(
                                "Таймаут запуска захвата звука WASAPI (превышено 2 с)".to_string(),
                            );
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        if !active.load(Ordering::Acquire)
                            && let Ok(mut g) = unavailable_reason.lock()
                            && g.is_none()
                        {
                            *g = Some(
                                "Поток захвата звука WASAPI завершился при запуске".to_string(),
                            );
                        }
                    }
                }
            }
            Self {
                stop_flag,
                active,
                unavailable_reason,
                rx,
                done_rx: thread.as_ref().map(|_| done_rx),
                thread,
            }
        }

        fn stop(&mut self) {
            self.stop_flag.store(true, Ordering::Release);
            self.active.store(false, Ordering::Release);
            let handle = self.thread.take();
            let done_rx = self.done_rx.take();
            if let Some(handle) = handle {
                let exited = done_rx.is_none_or(|rx| {
                    matches!(
                        rx.recv_timeout(Duration::from_secs(2)),
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected)
                    )
                });
                if exited {
                    let _ = handle.join();
                } else {
                    tracing::warn!("WASAPI audio worker did not stop within 2s; detaching thread");
                }
            }
        }
    }

    impl Drop for WasapiAudioWorker {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// Live Windows screen-capture session (WGC video + WASAPI MTA audio).
    pub struct WindowsScreenCapture {
        source_id: String,
        video_state: Arc<SharedVideoState>,
        wgc_control: Option<WgcCaptureControl>,
        audio_mode: ScreenAudioMode,
        audio: Option<WasapiAudioWorker>,
    }

    impl WindowsScreenCapture {
        /// Open a Windows WGC + WASAPI screen-capture session for `config`.
        pub fn open(config: &ScreenShareConfig) -> Result<Self, MediaEngineError> {
            let (max_w, max_h) = target_bounding_box(config.resolution);
            let target_fps = screen_frame_rate_fps(config.fps);
            let video_state = Arc::new(SharedVideoState::new(max_w, max_h, target_fps));
            // Use WGC's default update interval so 60 Hz / 144 Hz displays are not double-paced
            // against `should_accept_paced_frame`, while `update_video_params` can switch
            // `30 <-> 60 FPS` dynamically without restarting the session.
            let min_interval = MinimumUpdateIntervalSettings::Default;

            let vs_clone = Arc::clone(&video_state);
            let source_id = config.source_id.clone();

            let parsed_source =
                parse_windows_source_id(&source_id).map_err(MediaEngineError::InvalidArgument)?;
            let wgc_control = match parsed_source {
                WindowsSourceId::Monitor(raw) => {
                    let hmonitor = raw as HMONITOR;
                    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
                    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
                    // SAFETY: `info.monitorInfo.cbSize` is initialized; `GetMonitorInfoW` validates `hmonitor`.
                    if unsafe { GetMonitorInfoW(hmonitor, &raw mut info.monitorInfo) } == 0 {
                        return Err(MediaEngineError::InvalidArgument(format!(
                            "invalid monitor handle: {source_id}"
                        )));
                    }
                    let monitor = Monitor::from_raw_hmonitor(raw as *mut std::ffi::c_void);
                    let settings = Settings::new(
                        monitor,
                        CursorCaptureSettings::Default,
                        DrawBorderSettings::Default,
                        SecondaryWindowSettings::Default,
                        min_interval,
                        DirtyRegionSettings::Default,
                        ColorFormat::Rgba8,
                        WgcFlags {
                            video_state: vs_clone,
                            is_window: false,
                        },
                    );
                    WgcHandler::start_free_threaded(settings).map_err(|err| {
                        video_state
                            .mark_closed(format!("Не удалось запустить захват монитора: {err}"));
                        MediaEngineError::OperationFailed(format!(
                            "failed to start WGC monitor capture: {err}"
                        ))
                    })?
                }
                WindowsSourceId::Window(raw) => {
                    let hwnd = raw as HWND;
                    // SAFETY: `IsWindow` safely validates whether `hwnd` refers to an existing window.
                    if unsafe { IsWindow(hwnd) } == 0 {
                        return Err(MediaEngineError::InvalidArgument(format!(
                            "invalid window handle: {source_id}"
                        )));
                    }
                    // SAFETY: `hwnd` was validated above; `IsIconic` checks whether it is minimized.
                    if unsafe { IsIconic(hwnd) } != 0 {
                        return Err(MediaEngineError::Unavailable(
                            "Выбранное окно свёрнуто. Разверните его перед началом демонстрации экрана"
                                .to_string(),
                        ));
                    }
                    let mut rect: RECT = unsafe { std::mem::zeroed() };
                    if unsafe { GetWindowRect(hwnd, &mut rect) } != 0
                        && is_minimized_window_rect(rect.left, rect.top, rect.right, rect.bottom)
                    {
                        return Err(MediaEngineError::Unavailable(
                            "Выбранное окно свёрнуто. Разверните его перед началом демонстрации экрана"
                                .to_string(),
                        ));
                    }
                    let window = Window::from_raw_hwnd(raw as *mut std::ffi::c_void);
                    let settings = Settings::new(
                        window,
                        CursorCaptureSettings::Default,
                        DrawBorderSettings::Default,
                        SecondaryWindowSettings::Default,
                        min_interval,
                        DirtyRegionSettings::Default,
                        ColorFormat::Rgba8,
                        WgcFlags {
                            video_state: vs_clone,
                            is_window: true,
                        },
                    );
                    WgcHandler::start_free_threaded(settings).map_err(|err| {
                        video_state.mark_closed(format!("Не удалось запустить захват окна: {err}"));
                        MediaEngineError::OperationFailed(format!(
                            "failed to start WGC window capture: {err}"
                        ))
                    })?
                }
            };

            let audio = if matches!(config.audio_mode, ScreenAudioMode::None) {
                None
            } else {
                Some(WasapiAudioWorker::start(config.audio_mode.clone()))
            };

            Ok(Self {
                source_id,
                video_state,
                wgc_control: Some(wgc_control),
                audio_mode: config.audio_mode.clone(),
                audio,
            })
        }
    }

    impl Drop for WindowsScreenCapture {
        fn drop(&mut self) {
            self.stop();
        }
    }

    impl ScreenCaptureSession for WindowsScreenCapture {
        fn source_id(&self) -> &str {
            &self.source_id
        }

        fn next_video_frame(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<CapturedVideoFrame>, ScreenCaptureError> {
            let Ok(mut guard) = self.video_state.slot.lock() else {
                return Err(ScreenCaptureError::Failed(
                    "WGC video slot mutex poisoned".to_string(),
                ));
            };
            if let Some(frame) = guard.latest.take() {
                return Ok(Some(frame));
            }
            if let Some(reason) = &guard.closed_reason {
                return Err(ScreenCaptureError::SourceClosed(reason.clone()));
            }
            if self
                .wgc_control
                .as_ref()
                .is_some_and(CaptureControl::is_finished)
            {
                let reason = "Источник экрана закрыт".to_string();
                guard.closed_reason = Some(reason.clone());
                self.video_state.stopped.store(true, Ordering::Release);
                return Err(ScreenCaptureError::SourceClosed(reason));
            }
            let Ok((mut guard, _)) = self.video_state.cond.wait_timeout(guard, timeout) else {
                return Err(ScreenCaptureError::Failed(
                    "WGC video condvar wait failed".to_string(),
                ));
            };
            if let Some(frame) = guard.latest.take() {
                return Ok(Some(frame));
            }
            if let Some(reason) = &guard.closed_reason {
                return Err(ScreenCaptureError::SourceClosed(reason.clone()));
            }
            if self
                .wgc_control
                .as_ref()
                .is_some_and(CaptureControl::is_finished)
            {
                let reason = "Источник экрана закрыт".to_string();
                guard.closed_reason = Some(reason.clone());
                self.video_state.stopped.store(true, Ordering::Release);
                return Err(ScreenCaptureError::SourceClosed(reason));
            }
            Ok(None)
        }

        fn next_audio_packet(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<ScreenAudioPacket>, ScreenCaptureError> {
            if matches!(self.audio_mode, ScreenAudioMode::None) {
                return Ok(None);
            }
            let Some(worker) = self.audio.as_ref() else {
                return Ok(None);
            };
            if !worker.active.load(Ordering::Acquire) {
                let reason = worker
                    .unavailable_reason
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .unwrap_or_else(|| "Звук экрана недоступен".to_string());
                return Err(ScreenCaptureError::AudioUnavailable(reason));
            }
            match worker.rx.recv_timeout(timeout) {
                Ok(pkt) => Ok(Some(pkt)),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    Err(ScreenCaptureError::AudioUnavailable(
                        "Поток захвата звука WASAPI завершён".to_string(),
                    ))
                }
            }
        }

        fn is_audio_active(&self) -> bool {
            self.audio
                .as_ref()
                .is_some_and(|w| w.active.load(Ordering::Acquire))
        }

        fn take_audio_unavailable_reason(&mut self) -> Option<String> {
            self.audio
                .as_ref()
                .and_then(|w| w.unavailable_reason.lock().ok()?.take())
        }

        fn update_video_params(
            &mut self,
            resolution: ScreenResolution,
            fps: ScreenFrameRate,
            _content_type: ScreenContentType,
        ) -> Result<(), MediaEngineError> {
            let (max_w, max_h) = target_bounding_box(resolution);
            self.video_state.max_w.store(max_w, Ordering::Release);
            self.video_state.max_h.store(max_h, Ordering::Release);
            self.video_state
                .target_fps
                .store(screen_frame_rate_fps(fps), Ordering::Release);
            Ok(())
        }

        fn update_audio_mode(
            &mut self,
            audio_mode: ScreenAudioMode,
        ) -> Result<bool, MediaEngineError> {
            if let Some(mut old) = self.audio.take() {
                old.stop();
            }
            self.audio_mode = audio_mode.clone();
            if matches!(audio_mode, ScreenAudioMode::None) {
                return Ok(false);
            }
            let worker = WasapiAudioWorker::start(audio_mode);
            let active = worker.active.load(Ordering::Acquire);
            self.audio = Some(worker);
            Ok(active)
        }

        fn stop(&mut self) {
            self.video_state
                .mark_closed("Windows screen capture stopped".to_string());
            if let Some(mut audio) = self.audio.take() {
                audio.stop();
            }
            if let Some(control) = self.wgc_control.take() {
                let _ = control.stop();
            }
        }
    }

    #[cfg(test)]
    mod windows_tests {
        use std::sync::atomic::Ordering;

        use rudis_core::traits::{
            MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
            ScreenResolution, ScreenShareConfig, ScreenSourceKind,
        };

        use super::{
            WasapiAudioWorker, WindowsScreenCapture, list_audio_app_sources, list_video_sources,
        };

        #[test]
        fn windows_list_video_and_audio_sources_valid_and_exclude_self_pid() {
            let self_pid = std::process::id();

            let video_sources = list_video_sources().expect("list_video_sources failed");
            for src in &video_sources {
                assert!(!src.id.is_empty(), "video source id must be non-empty");
                assert!(
                    !src.title.is_empty(),
                    "video source title must be non-empty"
                );
                assert!(
                    src.width > 0 && src.height > 0,
                    "video source {} has invalid dimensions {}x{}",
                    src.id,
                    src.width,
                    src.height
                );
                if src.kind == ScreenSourceKind::Window {
                    assert_ne!(
                        src.pid,
                        Some(self_pid),
                        "self PID must be excluded from window sources"
                    );
                }
            }

            let audio_sources = list_audio_app_sources().expect("list_audio_app_sources failed");
            for app in &audio_sources {
                assert!(
                    app.id.starts_with("win:pid:"),
                    "unexpected Windows audio source id: {}",
                    app.id
                );
                assert!(
                    !app.label.is_empty(),
                    "audio source label must be non-empty"
                );
                assert_ne!(
                    app.pid,
                    Some(self_pid),
                    "self PID must be excluded from audio app sources"
                );
            }
        }

        #[test]
        fn windows_screen_capture_open_rejects_invalid_source_ids() {
            for invalid_id in [
                "",
                "invalid",
                "window:-1",
                "window:0",
                "monitor:-1",
                "monitor:0",
                "win:monitor:-1",
                "win:monitor:0",
                "win:monitor:999999",
                "win:window:-1",
                "win:window:0",
                "win:window:999999",
                "win:monitor:notanumber",
            ] {
                let cfg = ScreenShareConfig {
                    source_id: invalid_id.to_string(),
                    source_kind: ScreenSourceKind::Monitor,
                    resolution: ScreenResolution::P720,
                    fps: ScreenFrameRate::Fps30,
                    content_type: ScreenContentType::Smoothness,
                    audio_mode: ScreenAudioMode::None,
                };
                match WindowsScreenCapture::open(&cfg) {
                    Err(MediaEngineError::InvalidArgument(_)) => {}
                    Ok(_) => {
                        panic!("expected InvalidArgument for source_id '{invalid_id}', got Ok")
                    }
                    Err(other) => panic!(
                        "expected InvalidArgument for source_id '{invalid_id}', got Err({other:?})"
                    ),
                }
            }
        }

        #[test]
        fn windows_wasapi_audio_worker_application_without_pid_is_unavailable() {
            let mut worker = WasapiAudioWorker::start(ScreenAudioMode::Application {
                pid: None,
                stream_id: Some("win:pid:0".to_string()),
                label: Some("missing-pid-test".to_string()),
            });
            assert!(
                !worker.active.load(Ordering::Acquire),
                "Application audio without PID must never become active or fall back to System"
            );
            let reason = worker
                .unavailable_reason
                .lock()
                .expect("unavailable_reason mutex")
                .take();
            assert!(
                reason.as_deref().is_some_and(|msg| !msg.is_empty()),
                "expected non-empty unavailable_reason for Application audio without PID, got {reason:?}"
            );
            worker.stop();
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::{WindowsScreenCapture, list_audio_app_sources, list_video_sources};

#[cfg(test)]
mod tests {
    use rudis_core::traits::ScreenFrameRate;

    use super::{screen_frame_rate_fps, should_accept_paced_frame};

    #[test]
    fn dynamic_fps_pacing_switches_30_to_60_to_30() {
        let mut target_fps = screen_frame_rate_fps(ScreenFrameRate::Fps30);
        assert_eq!(target_fps, 30);

        let mut last_emitted_us: Option<i64> = None;
        let mut accept = |ts_us: i64, fps: u32| -> bool {
            let ok = should_accept_paced_frame(last_emitted_us, ts_us, fps);
            if ok {
                last_emitted_us = Some(ts_us);
            }
            ok
        };

        // 30 FPS: ~33_333 us minimum interval.
        assert!(accept(0, target_fps));
        assert!(!accept(16_667, target_fps));
        assert!(accept(33_333, target_fps));

        // Switch 30 -> 60 FPS (~16_666 us minimum interval): takes effect immediately.
        target_fps = screen_frame_rate_fps(ScreenFrameRate::Fps60);
        assert_eq!(target_fps, 60);
        assert!(!accept(42_000, target_fps));
        assert!(accept(50_000, target_fps));
        assert!(accept(66_667, target_fps));

        // Switch 60 -> 30 FPS (~33_333 us minimum interval): drops 16.6 ms frames again.
        target_fps = screen_frame_rate_fps(ScreenFrameRate::Fps30);
        assert_eq!(target_fps, 30);
        assert!(!accept(83_334, target_fps));
        assert!(accept(100_000, target_fps));
    }

    #[test]
    fn paced_frame_accepts_60hz_and_30hz_jitter_and_drops_duplicates() {
        // 60 FPS with 16_000 us step (typical Windows WGC / 60 Hz timer jitter): all accepted.
        let mut last = None;
        for i in 0..10 {
            let ts = i * 16_000;
            assert!(
                should_accept_paced_frame(last, ts, 60),
                "60 FPS frame at {ts} us (step 16_000 us) must be accepted"
            );
            last = Some(ts);
        }

        // 60 FPS with 16_600 us step: all accepted.
        let mut last = None;
        for i in 0..10 {
            let ts = i * 16_600;
            assert!(
                should_accept_paced_frame(last, ts, 60),
                "60 FPS frame at {ts} us (step 16_600 us) must be accepted"
            );
            last = Some(ts);
        }

        // Near-duplicate frames arriving 2_000 us later are dropped for both 60 and 30 FPS.
        assert!(!should_accept_paced_frame(Some(100_000), 102_000, 60));
        assert!(!should_accept_paced_frame(Some(100_000), 102_000, 30));

        // 30 FPS with 33_000 us step: all accepted.
        let mut last = None;
        for i in 0..10 {
            let ts = i * 33_000;
            assert!(
                should_accept_paced_frame(last, ts, 30),
                "30 FPS frame at {ts} us (step 33_000 us) must be accepted"
            );
            last = Some(ts);
        }
    }

    #[test]
    fn minimized_window_rect_filters_sentinel_but_keeps_left_secondary_monitors() {
        use super::is_minimized_window_rect;

        // Windows minimized sentinel (-32000, -32000, -31840, -31972) and threshold boundary.
        assert!(is_minimized_window_rect(-32_000, -32_000, -31_840, -31_972));
        assert!(is_minimized_window_rect(-16_000, -16_000, -15_840, -15_972));

        // Empty or inverted rects are rejected.
        assert!(is_minimized_window_rect(100, 100, 100, 400));
        assert!(is_minimized_window_rect(100, 100, 400, 100));
        assert!(is_minimized_window_rect(400, 100, 100, 400));

        // Normal primary and negative-coordinate secondary monitors (left / top-left) pass.
        assert!(!is_minimized_window_rect(0, 0, 1920, 1080));
        assert!(!is_minimized_window_rect(-1920, 0, 0, 1080));
        assert!(!is_minimized_window_rect(-3840, -1080, -1920, 0));
        assert!(!is_minimized_window_rect(
            -15_999, -16_000, -15_000, -15_000
        ));
        assert!(!is_minimized_window_rect(
            -16_000, -15_999, -15_000, -15_000
        ));
    }
}
