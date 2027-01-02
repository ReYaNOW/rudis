//! Screen-share capture session abstraction, synthetic test backend, aspect-preserving
//! RGBA8 scaling, SIMD YUV (`libwebrtc::native::yuv_helper`) conversions, and stereo-to-mono
//! PCM downmixing.

pub mod linux_wayland;
pub mod linux_x11;
pub mod macos;
#[cfg(any(target_os = "macos", test))]
pub(crate) mod macos_audio;
pub mod synthetic;
pub mod windows;

use std::time::Duration;

#[cfg(feature = "worker")]
use libwebrtc::native::yuv_helper;
use rudis_core::traits::{
    AudioAppSourceInfo, MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
    ScreenResolution, ScreenShareConfig, ScreenSourceInfo,
};
use thiserror::Error;

#[cfg(feature = "worker")]
use crate::video::I420Planes;

pub use self::synthetic::{SYNTHETIC_SCREEN_AUDIO_FAIL_ID, SyntheticScreenCapture};

/// Prefix identifying synthetic screen-share capture sources.
pub const SYNTHETIC_SOURCE_PREFIX: &str = "rudis:synthetic:";

pub use crate::RUDIS_HOST_PID_ENV;

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", test))]
fn parsed_host_pid() -> Option<u32> {
    static HOST_PID: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *HOST_PID.get_or_init(|| {
        std::env::var(RUDIS_HOST_PID_ENV)
            .ok()
            .and_then(|raw| raw.trim().parse::<u32>().ok())
            .filter(|&pid| pid != 0)
    })
}

/// Pure helper checking whether `pid` belongs to either the current process (`self_pid`)
/// or the host `rudis-desktop` process (`host_pid`).
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", test))]
#[must_use]
pub(crate) fn is_excluded_rudis_pid_with(pid: u32, self_pid: u32, host_pid: Option<u32>) -> bool {
    pid == self_pid || host_pid == Some(pid)
}

/// Returns `true` if `pid` belongs to this process or to the parent `rudis-desktop` host
/// passed via `RUDIS_HOST_PID`.
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos", test))]
#[must_use]
pub(crate) fn is_excluded_rudis_pid(pid: u32) -> bool {
    is_excluded_rudis_pid_with(pid, std::process::id(), parsed_host_pid())
}

/// Sentinel error text returned when a user cancels the Wayland portal picker
/// (callers map this to `ScreenShareStopped { reason: None }`).
pub const PORTAL_CANCELLED_ERR: &str = "screen capture cancelled by user";

/// Returns `true` if `err` represents a user cancellation of the OS screen-capture picker.
#[must_use]
pub fn is_portal_cancelled_error(err: &MediaEngineError) -> bool {
    matches!(err, MediaEngineError::OperationFailed(msg) if msg == PORTAL_CANCELLED_ERR)
}

/// Maximum number of consecutive WASAPI device-invalidation reopen attempts before giving up.
pub const WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS: u32 = 3;

/// Decision for handling an error on an active Windows WASAPI loopback stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsAudioReopenDecision {
    /// Reopen the active loopback client (application, exclude-self-PID, or render loopback).
    Reopen,
    /// Stop retrying and surface audio as unavailable.
    GiveUp,
}

/// Decide whether a Windows WASAPI loopback stream should attempt a reopen after an error.
///
/// Reopen is allowed for every active loopback plan (`ApplicationLoopback`,
/// `SystemExcludeSelfPid`, `SystemRenderLoopback`) when the error is a device invalidation
/// (`AUDCLNT_E_DEVICE_INVALIDATED`) and `reopen_attempts` is below `max_attempts`.
#[must_use]
pub fn decide_windows_audio_reopen(
    plan: &windows::WindowsAudioPlan,
    device_invalidated: bool,
    reopen_attempts: u32,
    max_attempts: u32,
) -> WindowsAudioReopenDecision {
    let is_loopback_plan = matches!(
        plan,
        windows::WindowsAudioPlan::ApplicationLoopback { .. }
            | windows::WindowsAudioPlan::SystemExcludeSelfPid { .. }
            | windows::WindowsAudioPlan::SystemRenderLoopback { .. }
    );
    if is_loopback_plan && device_invalidated && reopen_attempts < max_attempts {
        WindowsAudioReopenDecision::Reopen
    } else {
        WindowsAudioReopenDecision::GiveUp
    }
}

/// Parsed Windows screen-capture source identifier (`win:monitor:<id>` or `win:window:<id>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowsSourceId {
    Monitor(isize),
    Window(isize),
}

/// Parse a Windows screen-capture source identifier (`win:monitor:<id>` or `win:window:<id>`).
///
/// Rejects empty/unknown prefixes, non-numeric IDs, and non-positive handle values (`<= 0`).
pub fn parse_windows_source_id(source_id: &str) -> Result<WindowsSourceId, String> {
    if let Some(rest) = source_id.strip_prefix("win:monitor:") {
        let raw = rest
            .parse::<isize>()
            .map_err(|_| format!("invalid monitor id: {source_id}"))?;
        if raw <= 0 {
            return Err(format!("invalid monitor id: {source_id}"));
        }
        Ok(WindowsSourceId::Monitor(raw))
    } else if let Some(rest) = source_id.strip_prefix("win:window:") {
        let raw = rest
            .parse::<isize>()
            .map_err(|_| format!("invalid window id: {source_id}"))?;
        if raw <= 0 {
            return Err(format!("invalid window id: {source_id}"));
        }
        Ok(WindowsSourceId::Window(raw))
    } else {
        Err(format!("unsupported Windows screen source id: {source_id}"))
    }
}

/// Detected Linux display server backend for screen capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinuxDisplayBackend {
    Wayland,
    X11,
    None,
}

/// Pure Linux display backend selection matching spec §4.3:
/// `WAYLAND_DISPLAY` or `XDG_SESSION_TYPE == "wayland"` -> `Wayland`;
/// otherwise non-empty `DISPLAY` -> `X11`; otherwise `None`.
#[must_use]
pub fn select_linux_backend(
    wayland_display: Option<&str>,
    xdg_session_type: Option<&str>,
    x11_display: Option<&str>,
) -> LinuxDisplayBackend {
    let has_wayland_display = wayland_display.is_some_and(|v| !v.trim().is_empty());
    let is_wayland_session =
        xdg_session_type.is_some_and(|v| v.trim().eq_ignore_ascii_case("wayland"));
    if has_wayland_display || is_wayland_session {
        return LinuxDisplayBackend::Wayland;
    }
    if x11_display.is_some_and(|v| !v.trim().is_empty()) {
        return LinuxDisplayBackend::X11;
    }
    LinuxDisplayBackend::None
}

/// Detect the active Linux display backend from process environment variables.
#[cfg(target_os = "linux")]
#[must_use]
pub fn detect_linux_backend() -> LinuxDisplayBackend {
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    let session = std::env::var("XDG_SESSION_TYPE").ok();
    let x11 = std::env::var("DISPLAY").ok();
    select_linux_backend(wayland.as_deref(), session.as_deref(), x11.as_deref())
}

#[cfg(target_os = "linux")]
pub(crate) struct LinuxScreenAudio {
    mode: ScreenAudioMode,
    active: std::sync::Arc<std::sync::atomic::AtomicBool>,
    unavailable_reason: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    audio_rx: Option<std::sync::mpsc::Receiver<ScreenAudioPacket>>,
    stream: Option<crate::pulse_linux::screen_audio::PulseScreenAudioStream>,
}

#[cfg(target_os = "linux")]
impl LinuxScreenAudio {
    pub(crate) fn new() -> Self {
        Self {
            mode: ScreenAudioMode::None,
            active: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            unavailable_reason: std::sync::Arc::new(std::sync::Mutex::new(None)),
            audio_rx: None,
            stream: None,
        }
    }

    fn reset_for_mode(&mut self, mode: ScreenAudioMode) {
        // Tear down any previous monitor stream and drop queued packets first.
        self.stream = None;
        self.audio_rx = None;
        self.active
            .store(false, std::sync::atomic::Ordering::Release);
        self.mode = mode;

        if let Ok(mut g) = self.unavailable_reason.lock() {
            *g = None;
        }
    }

    fn activate_stream<F>(&mut self, error_prefix: &str, start: F) -> bool
    where
        F: FnOnce(
            std::sync::mpsc::SyncSender<ScreenAudioPacket>,
            std::sync::Arc<std::sync::atomic::AtomicBool>,
            std::sync::Arc<std::sync::Mutex<Option<String>>>,
        ) -> Result<
            Option<crate::pulse_linux::screen_audio::PulseScreenAudioStream>,
            String,
        >,
    {
        use std::sync::atomic::Ordering;

        let (tx, rx) = std::sync::mpsc::sync_channel(32);
        // Mark active before starting the backend so an early `on_unavailable` callback
        // firing during stream setup is never overwritten back to `true`.
        self.active.store(true, Ordering::Release);
        let active_flag = std::sync::Arc::clone(&self.active);
        let reason_slot = std::sync::Arc::clone(&self.unavailable_reason);

        match start(tx, active_flag, reason_slot) {
            Ok(stream) => {
                if self.active.load(Ordering::Acquire) {
                    self.stream = stream;
                    self.audio_rx = Some(rx);
                    true
                } else {
                    false
                }
            }
            Err(err) => {
                self.active.store(false, Ordering::Release);
                if let Ok(mut g) = self.unavailable_reason.lock() {
                    *g = Some(format!("{error_prefix}: {err}"));
                }
                false
            }
        }
    }

    pub(crate) fn apply_mode(&mut self, mode: ScreenAudioMode) -> bool {
        self.reset_for_mode(mode.clone());

        match mode {
            ScreenAudioMode::None => false,
            ScreenAudioMode::Application { pid, stream_id, .. } => {
                let sink_input_index =
                    crate::pulse_linux::screen_audio::parse_sink_input_index(stream_id.as_deref())
                        .or_else(|| {
                            let target_pid = pid?;
                            let list = crate::pulse_linux::screen_audio::list_sink_inputs().ok()?;
                            list.into_iter().find_map(|entry| {
                                (entry.pid == Some(target_pid)).then(|| {
                                    crate::pulse_linux::screen_audio::parse_sink_input_index(
                                        entry.stream_id.as_deref(),
                                    )
                                })?
                            })
                        });

                let Some(idx) = sink_input_index else {
                    // Privacy invariant: NEVER fall back to System `.monitor` on Application failure.
                    if let Ok(mut g) = self.unavailable_reason.lock() {
                        *g =
                            Some("Не найден активный аудиопоток выбранного приложения".to_string());
                    }
                    return false;
                };

                // Privacy invariant: NEVER fall back to System `.monitor` on Application failure.
                self.activate_stream(
                    "Изоляция звука приложения недоступна",
                    |tx, active_flag, reason_slot| {
                        use std::sync::atomic::Ordering;

                        let mut accum =
                            Vec::<i16>::with_capacity(crate::audio::FRAME_SAMPLES_10MS * 2);
                        crate::pulse_linux::screen_audio::start_sink_input_monitor(
                            idx,
                            move |mono| {
                                accum.extend_from_slice(mono);
                                while accum.len() >= crate::audio::FRAME_SAMPLES_10MS {
                                    let samples: Vec<i16> =
                                        accum.drain(..crate::audio::FRAME_SAMPLES_10MS).collect();
                                    let _ = tx.try_send(ScreenAudioPacket {
                                        samples,
                                        sample_rate: crate::audio::TARGET_SAMPLE_RATE,
                                    });
                                }
                            },
                            move |reason| {
                                active_flag.store(false, Ordering::Release);
                                if let Ok(mut g) = reason_slot.lock() {
                                    *g = Some(reason);
                                }
                            },
                        )
                        .map(Some)
                        .map_err(|err| err.to_string())
                    },
                )
            }
            ScreenAudioMode::System => self.activate_stream(
                "Захват системного звука недоступен",
                |tx, _active_flag, _reason_slot| {
                    let mut accum = Vec::<i16>::with_capacity(crate::audio::FRAME_SAMPLES_10MS * 2);
                    crate::pulse_linux::screen_audio::start_default_sink_monitor(move |mono| {
                        accum.extend_from_slice(mono);
                        while accum.len() >= crate::audio::FRAME_SAMPLES_10MS {
                            let samples: Vec<i16> =
                                accum.drain(..crate::audio::FRAME_SAMPLES_10MS).collect();
                            let _ = tx.try_send(ScreenAudioPacket {
                                samples,
                                sample_rate: crate::audio::TARGET_SAMPLE_RATE,
                            });
                        }
                    })
                    .map(Some)
                    .map_err(|err| err.to_string())
                },
            ),
        }
    }

    pub(crate) fn next_audio_packet(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<ScreenAudioPacket>, ScreenCaptureError> {
        use std::sync::atomic::Ordering;

        if matches!(self.mode, ScreenAudioMode::None) {
            return Ok(None);
        }
        if !self.active.load(Ordering::Acquire) {
            let reason = self
                .unavailable_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "Звук экрана недоступен".to_string());
            return Err(ScreenCaptureError::AudioUnavailable(reason));
        }
        let Some(rx) = self.audio_rx.as_ref() else {
            self.active.store(false, Ordering::Release);
            let reason = self
                .unavailable_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "Поток захвата звука экрана закрыт".to_string());
            return Err(ScreenCaptureError::AudioUnavailable(reason));
        };
        match rx.recv_timeout(timeout) {
            Ok(pkt) => Ok(Some(pkt)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                self.active.store(false, Ordering::Release);
                self.audio_rx = None;
                let reason = self
                    .unavailable_reason
                    .lock()
                    .ok()
                    .and_then(|g| g.clone())
                    .unwrap_or_else(|| "Поток захвата звука экрана закрыт".to_string());
                Err(ScreenCaptureError::AudioUnavailable(reason))
            }
        }
    }

    pub(crate) fn is_audio_active(&self) -> bool {
        self.active.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn take_audio_unavailable_reason(&mut self) -> Option<String> {
        self.unavailable_reason.lock().ok()?.take()
    }

    pub(crate) fn stop(&mut self) {
        self.stream = None;
        self.audio_rx = None;
        self.active
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(target_os = "linux")]
impl Drop for LinuxScreenAudio {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Generous upper bound for raw desktop/ultrawide capture dimensions prior to downscaling.
const MAX_CAPTURE_DIM: u32 = 16_384;

/// A captured desktop/window RGBA8 video frame (`[R, G, B, A]` bytes per pixel).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedVideoFrame {
    pub width: u32,
    pub height: u32,
    /// Packed RGBA8 pixel data (`width * height * 4` bytes, row-major).
    pub rgba: Vec<u8>,
    /// Monotonic capture timestamp in microseconds.
    pub timestamp_us: i64,
}

/// A captured screen-share audio packet (48 kHz mono `i16` PCM).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenAudioPacket {
    pub samples: Vec<i16>,
    pub sample_rate: u32,
}

/// Errors emitted by an active [`ScreenCaptureSession`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ScreenCaptureError {
    #[error("capture source closed: {0}")]
    SourceClosed(String),
    #[error("screen audio unavailable: {0}")]
    AudioUnavailable(String),
    #[error("capture failed: {0}")]
    Failed(String),
}

/// Platform-independent screen video + optional audio capture session.
///
/// Implementations hold the live OS capture handle (portal/PipeWire, X11, WGC, ScreenCaptureKit,
/// or synthetic generator) so video/audio quality parameters can be updated on the fly without
/// reopening the source.
pub trait ScreenCaptureSession: Send {
    /// Stable identifier of the captured video source.
    fn source_id(&self) -> &str;

    /// Pull the next captured RGBA8 video frame, waiting up to `timeout`.
    fn next_video_frame(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<CapturedVideoFrame>, ScreenCaptureError>;

    /// Pull the next captured 48 kHz mono `i16` audio packet, waiting up to `timeout`.
    fn next_audio_packet(
        &mut self,
        timeout: Duration,
    ) -> Result<Option<ScreenAudioPacket>, ScreenCaptureError>;

    /// Whether screen-share audio capture is currently active.
    fn is_audio_active(&self) -> bool;

    /// Take the latest audio unavailability warning, if any (e.g., isolated app exited or
    /// per-application capture could not be initialized).
    fn take_audio_unavailable_reason(&mut self) -> Option<String>;

    /// Update target video resolution, frame rate, and content type without closing the source.
    fn update_video_params(
        &mut self,
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        content_type: ScreenContentType,
    ) -> Result<(), MediaEngineError>;

    /// Update the accompanying audio capture mode; returns whether audio is active afterward.
    fn update_audio_mode(&mut self, audio_mode: ScreenAudioMode) -> Result<bool, MediaEngineError>;

    /// Stop capture and release underlying resources.
    fn stop(&mut self);
}

/// Return the target `(max_width, max_height)` bounding box for `resolution`.
#[must_use]
pub const fn target_bounding_box(resolution: ScreenResolution) -> (u32, u32) {
    match resolution {
        ScreenResolution::P720 => (1280, 720),
        ScreenResolution::P1080 => (1920, 1080),
    }
}

fn synthetic_env_enabled() -> bool {
    std::env::var("RUDIS_SYNTHETIC_MEDIA")
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false)
}

/// Enumerate available screen-share video sources.
pub fn list_video_sources() -> Result<Vec<ScreenSourceInfo>, MediaEngineError> {
    if synthetic_env_enabled() {
        return Ok(synthetic::list_synthetic_video_sources());
    }
    #[cfg(target_os = "linux")]
    {
        match detect_linux_backend() {
            LinuxDisplayBackend::Wayland => linux_wayland::list_video_sources(),
            LinuxDisplayBackend::X11 => linux_x11::list_video_sources(),
            LinuxDisplayBackend::None => Ok(Vec::new()),
        }
    }
    #[cfg(target_os = "windows")]
    {
        windows::list_video_sources()
    }
    #[cfg(target_os = "macos")]
    {
        macos::list_video_sources()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Ok(Vec::new())
    }
}

/// Enumerate available application audio sources for screen sharing.
pub fn list_audio_app_sources() -> Result<Vec<AudioAppSourceInfo>, MediaEngineError> {
    if synthetic_env_enabled() {
        return Ok(synthetic::list_synthetic_audio_app_sources());
    }
    #[cfg(target_os = "linux")]
    {
        match crate::pulse_linux::screen_audio::list_sink_inputs() {
            Ok(sources) => Ok(sources),
            Err(crate::pulse_linux::PulseError::Unavailable(_)) => Ok(Vec::new()),
            Err(err) => Err(MediaEngineError::from(err)),
        }
    }
    #[cfg(target_os = "windows")]
    {
        windows::list_audio_app_sources()
    }
    #[cfg(target_os = "macos")]
    {
        macos::list_audio_app_sources()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Ok(Vec::new())
    }
}

/// Open a [`ScreenCaptureSession`] for `config`.
///
/// Routes `rudis:synthetic:*` sources (or `RUDIS_SYNTHETIC_MEDIA=1`) to [`SyntheticScreenCapture`],
/// and dispatches real sources to the active OS backend (Linux Wayland/X11, Windows WGC/WASAPI,
/// or macOS ScreenCaptureKit).
pub fn open_capture_session(
    config: &ScreenShareConfig,
) -> Result<Box<dyn ScreenCaptureSession>, MediaEngineError> {
    if config.source_id.starts_with(SYNTHETIC_SOURCE_PREFIX) || synthetic_env_enabled() {
        let session = SyntheticScreenCapture::open(config)?;
        return Ok(Box::new(session));
    }
    #[cfg(target_os = "linux")]
    {
        use rudis_core::traits::ScreenSourceKind;

        if config.source_id.starts_with("wayland:")
            || config.source_kind == ScreenSourceKind::Portal
        {
            let session = linux_wayland::WaylandScreenCapture::open(config)?;
            return Ok(Box::new(session));
        }
        if config.source_id.starts_with(linux_x11::X11_MONITOR_PREFIX)
            || config.source_id.starts_with(linux_x11::X11_WINDOW_PREFIX)
        {
            let session = linux_x11::X11ScreenCapture::open(config)?;
            return Ok(Box::new(session));
        }
        match detect_linux_backend() {
            LinuxDisplayBackend::Wayland => {
                let session = linux_wayland::WaylandScreenCapture::open(config)?;
                Ok(Box::new(session))
            }
            LinuxDisplayBackend::X11 => {
                let session = linux_x11::X11ScreenCapture::open(config)?;
                Ok(Box::new(session))
            }
            LinuxDisplayBackend::None => Err(MediaEngineError::Unavailable(format!(
                "no Wayland or X11 display available for source '{}'",
                config.source_id
            ))),
        }
    }
    #[cfg(target_os = "windows")]
    {
        let session = windows::WindowsScreenCapture::open(config)?;
        Ok(Box::new(session))
    }
    #[cfg(target_os = "macos")]
    {
        let session = macos::MacOsScreenCapture::open(config)?;
        Ok(Box::new(session))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Err(MediaEngineError::Unavailable(format!(
            "screen capture backend is not available for source '{}'",
            config.source_id
        )))
    }
}

fn checked_capture_rgba_len(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 || width > MAX_CAPTURE_DIM || height > MAX_CAPTURE_DIM {
        return None;
    }
    usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(4)
}

/// Compute aspect-preserving, even `(width, height)` fitting within `(max_w, max_h)` without
/// upscaling smaller sources.
#[must_use]
pub fn fit_even_dimensions(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> Option<(u32, u32)> {
    if src_w == 0
        || src_h == 0
        || max_w < 2
        || max_h < 2
        || src_w > MAX_CAPTURE_DIM
        || src_h > MAX_CAPTURE_DIM
        || max_w > MAX_CAPTURE_DIM
        || max_h > MAX_CAPTURE_DIM
    {
        return None;
    }
    let cap_w = max_w & !1;
    let cap_h = max_h & !1;
    let scale = (f64::from(cap_w) / f64::from(src_w))
        .min(f64::from(cap_h) / f64::from(src_h))
        .min(1.0);
    let raw_w = (f64::from(src_w) * scale).floor() as u32;
    let raw_h = (f64::from(src_h) * scale).floor() as u32;
    let dst_w = (raw_w & !1).clamp(2, cap_w);
    let dst_h = (raw_h & !1).clamp(2, cap_h);
    Some((dst_w, dst_h))
}

/// Scale packed RGBA8 `src` (`src_w x src_h`) into `dst` so it fits within `(max_w, max_h)`
/// preserving aspect ratio with even output dimensions.
///
/// Reuses `dst`'s allocation. Returns `None` on invalid dimensions or a too-short input buffer.
pub fn scale_rgba_fit(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
    dst: &mut Vec<u8>,
) -> Option<(u32, u32)> {
    let expected_src = checked_capture_rgba_len(src_w, src_h)?;
    let src_bytes = src.get(..expected_src)?;
    let (dst_w, dst_h) = fit_even_dimensions(src_w, src_h, max_w, max_h)?;
    let dst_len = checked_capture_rgba_len(dst_w, dst_h)?;

    if dst_w == src_w && dst_h == src_h {
        dst.clear();
        dst.extend_from_slice(src_bytes);
        return Some((dst_w, dst_h));
    }

    dst.resize(dst_len, 0);

    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let src_stride = sw * 4;
    let dst_stride = dw * 4;

    // Precompute 16.16 fixed-point X coordinates and 8-bit bilinear weights (0..=256).
    let max_sx_fp = i64::from(src_w - 1) << 16;
    let sw_u64 = u64::from(src_w);
    let dw_u64 = u64::from(dst_w);
    let mut x_table = Vec::with_capacity(dw);
    for dx in 0..dw {
        let num = (2 * (dx as u64) + 1) * sw_u64 * 32_768;
        let sx_fp = ((num / dw_u64) as i64 - 32_768).clamp(0, max_sx_fp) as u32;
        let x0 = (sx_fp >> 16) as usize;
        let x1 = (x0 + 1).min(sw - 1);
        let wx = ((sx_fp & 0xFFFF) + 128) >> 8;
        x_table.push((x0 * 4, x1 * 4, wx));
    }

    let max_sy_fp = i64::from(src_h - 1) << 16;
    let sh_u64 = u64::from(src_h);
    let dh_u64 = u64::from(dst_h);

    for (dy, dst_row) in dst.chunks_exact_mut(dst_stride).enumerate() {
        let num = (2 * (dy as u64) + 1) * sh_u64 * 32_768;
        let sy_fp = ((num / dh_u64) as i64 - 32_768).clamp(0, max_sy_fp) as u32;
        let y0 = (sy_fp >> 16) as usize;
        let y1 = (y0 + 1).min(sh - 1);
        let wy = ((sy_fp & 0xFFFF) + 128) >> 8;
        let inv_wy = 256 - wy;

        let (Some(row0), Some(row1)) = (
            src_bytes.get(y0 * src_stride..(y0 + 1) * src_stride),
            src_bytes.get(y1 * src_stride..(y1 + 1) * src_stride),
        ) else {
            return None;
        };

        for (dst_px, &(x0, x1, wx)) in dst_row.as_chunks_mut::<4>().0.iter_mut().zip(&x_table) {
            let (Some(p00), Some(p10), Some(p01), Some(p11)) = (
                row0.get(x0..x0 + 4),
                row0.get(x1..x1 + 4),
                row1.get(x0..x0 + 4),
                row1.get(x1..x1 + 4),
            ) else {
                return None;
            };
            let inv_wx = 256 - wx;
            for c in 0..4 {
                let top = u32::from(p00[c]) * inv_wx + u32::from(p10[c]) * wx;
                let bot = u32::from(p01[c]) * inv_wx + u32::from(p11[c]) * wx;
                dst_px[c] = ((top * inv_wy + bot * wy + 32_768) >> 16) as u8;
            }
        }
    }

    Some((dst_w, dst_h))
}

/// Convert packed RGBA8 (`[R, G, B, A]` bytes in memory) to planar I420 using SIMD
/// `libwebrtc::native::yuv_helper::abgr_to_i420` (in libyuv little-endian naming, `ABGR`
/// corresponds to `[R, G, B, A]` byte order).
///
/// Requires non-zero even `width` and `height` and `rgba.len() >= width * height * 4`.
/// Returns `false` on invalid inputs without panicking.
#[cfg(feature = "worker")]
pub fn rgba_to_i420(
    rgba: &[u8],
    width: u32,
    height: u32,
    y_out: &mut Vec<u8>,
    u_out: &mut Vec<u8>,
    v_out: &mut Vec<u8>,
) -> bool {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return false;
    }
    let Some(expected_rgba) = checked_capture_rgba_len(width, height) else {
        return false;
    };
    if rgba.len() < expected_rgba {
        return false;
    }
    let Ok(w_i32) = i32::try_from(width) else {
        return false;
    };
    let Ok(h_i32) = i32::try_from(height) else {
        return false;
    };
    let Some(src_stride) = width.checked_mul(4) else {
        return false;
    };

    let w = width as usize;
    let h = height as usize;
    let cw = w / 2;
    let ch = h / 2;
    let Some(y_len) = w.checked_mul(h) else {
        return false;
    };
    let Some(c_len) = cw.checked_mul(ch) else {
        return false;
    };

    y_out.resize(y_len, 0);
    u_out.resize(c_len, 128);
    v_out.resize(c_len, 128);

    yuv_helper::abgr_to_i420(
        &rgba[..expected_rgba],
        src_stride,
        y_out,
        width,
        u_out,
        width / 2,
        v_out,
        width / 2,
        w_i32,
        h_i32,
    );
    true
}

/// Convert planar I420 to packed RGBA8 (`[R, G, B, A]` bytes in memory) using SIMD
/// `libwebrtc::native::yuv_helper::i420_to_abgr`.
///
/// Validates all dimensions, strides, and plane lengths before invoking libyuv so malformed
/// inputs return `false` without panicking.
#[cfg(feature = "worker")]
pub fn i420_to_abgr(planes: &I420Planes<'_>, rgba_out: &mut Vec<u8>) -> bool {
    let width = planes.width;
    let height = planes.height;
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return false;
    }
    let Some(expected_rgba) = checked_capture_rgba_len(width, height) else {
        return false;
    };
    let Ok(w_i32) = i32::try_from(width) else {
        return false;
    };
    let Ok(h_i32) = i32::try_from(height) else {
        return false;
    };
    let Some(dst_stride) = width.checked_mul(4) else {
        return false;
    };
    let Ok(stride_y) = u32::try_from(planes.stride_y) else {
        return false;
    };
    let Ok(stride_u) = u32::try_from(planes.stride_u) else {
        return false;
    };
    let Ok(stride_v) = u32::try_from(planes.stride_v) else {
        return false;
    };

    let cw = width / 2;
    let ch = height / 2;
    if stride_y < width || stride_u < cw || stride_v < cw {
        return false;
    }
    let Some(min_y) = planes.stride_y.checked_mul(height as usize) else {
        return false;
    };
    let Some(min_u) = planes.stride_u.checked_mul(ch as usize) else {
        return false;
    };
    let Some(min_v) = planes.stride_v.checked_mul(ch as usize) else {
        return false;
    };
    if planes.y.len() < min_y || planes.u.len() < min_u || planes.v.len() < min_v {
        return false;
    }

    rgba_out.resize(expected_rgba, 0);
    yuv_helper::i420_to_abgr(
        planes.y, stride_y, planes.u, stride_u, planes.v, stride_v, rgba_out, dst_stride, w_i32,
        h_i32,
    );
    true
}

/// Downmix interleaved stereo `i16` PCM (`[L0, R0, L1, R1, ...]`) to mono `i16` using
/// `0.5 * (L + R)` without overflow or dropping either channel.
pub fn downmix_stereo_to_mono_i16(stereo: &[i16], mono_out: &mut Vec<i16>) {
    mono_out.clear();
    mono_out.reserve(stereo.len() / 2);
    for pair in stereo.as_chunks::<2>().0 {
        let sum = i32::from(pair[0]) + i32::from(pair[1]);
        mono_out.push((sum / 2) as i16);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::SYNTHETIC_SCREEN_ID;
    use rudis_core::traits::ScreenSourceKind;

    #[test]
    fn scale_rgba_fit_preserves_aspect_and_even_dims() {
        // 16:9 2560x1440 -> 720p bounding box = 1280x720.
        assert_eq!(
            fit_even_dimensions(2560, 1440, 1280, 720),
            Some((1280, 720))
        );

        // 21:9 ultrawide 3440x1440 -> 1080p bounding box = 1920x802 (even, aspect preserved).
        let (w, h) = fit_even_dimensions(3440, 1440, 1920, 1080).expect("ultrawide fit");
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        assert!(w <= 1920 && h <= 1080);
        assert_eq!((w, h), (1920, 802));
        let src_ar = 3440.0 / 1440.0;
        let dst_ar = f64::from(w) / f64::from(h);
        assert!((src_ar - dst_ar).abs() < 0.02);

        // Portrait 1080x1920 -> 720p bounding box = 404x720.
        let (pw, ph) = fit_even_dimensions(1080, 1920, 1280, 720).expect("portrait fit");
        assert_eq!(pw % 2, 0);
        assert_eq!(ph % 2, 0);
        assert_eq!((pw, ph), (404, 720));

        // Smaller odd source 101x51 -> no upscaling, rounded down to even 100x50.
        let src = vec![200_u8; 101 * 51 * 4];
        let mut dst = Vec::new();
        let out_dims = scale_rgba_fit(&src, 101, 51, 1280, 720, &mut dst).expect("odd small scale");
        assert_eq!(out_dims, (100, 50));
        assert_eq!(dst.len(), 100 * 50 * 4);
        assert_eq!(dst[0], 200);

        // Negative cases: zero dimensions, max < 2, short source buffer.
        assert_eq!(scale_rgba_fit(&[], 0, 720, 1280, 720, &mut dst), None);
        assert_eq!(scale_rgba_fit(&[], 1280, 0, 1280, 720, &mut dst), None);
        assert_eq!(scale_rgba_fit(&[0; 16], 2, 2, 1, 720, &mut dst), None);
        assert_eq!(scale_rgba_fit(&[0; 8], 2, 2, 1280, 720, &mut dst), None);
    }

    #[test]
    fn scale_rgba_fit_fixed_point_fast_path_downscale_and_edges() {
        let mut dst = Vec::new();

        // 1. Fast-path: equal dimensions copy verbatim.
        let src_eq: Vec<u8> = (0..(8 * 6 * 4)).map(|i| (i % 251) as u8).collect();
        assert_eq!(scale_rgba_fit(&src_eq, 8, 6, 8, 6, &mut dst), Some((8, 6)));
        assert_eq!(dst, src_eq);

        // 2. Uniform 4x4 -> 2x2 stays exact.
        let uniform = [12_u8, 34, 56, 255].repeat(16);
        assert_eq!(scale_rgba_fit(&uniform, 4, 4, 2, 2, &mut dst), Some((2, 2)));
        assert_eq!(dst, [12_u8, 34, 56, 255].repeat(4));

        // 3. Gradient 4x4 -> 2x2 produces exact bilinear averages.
        let mut grad = Vec::with_capacity(4 * 4 * 4);
        for y in 0..4_u8 {
            for x in 0..4_u8 {
                grad.extend_from_slice(&[x * 80, y * 80, 128, 255]);
            }
        }
        assert_eq!(scale_rgba_fit(&grad, 4, 4, 2, 2, &mut dst), Some((2, 2)));
        assert_eq!(
            dst,
            vec![
                40, 40, 128, 255, // (0, 0)
                200, 40, 128, 255, // (1, 0)
                40, 200, 128, 255, // (0, 1)
                200, 200, 128, 255, // (1, 1)
            ]
        );

        // 4. 2560x1440 -> 1920x1080 uniform downscale.
        let src_1440 = [21_u8, 42, 84, 255].repeat(2560 * 1440);
        assert_eq!(
            scale_rgba_fit(&src_1440, 2560, 1440, 1920, 1080, &mut dst),
            Some((1920, 1080))
        );
        assert_eq!(dst.len(), 1920 * 1080 * 4);
        assert_eq!(&dst[..4], &[21, 42, 84, 255]);
        let mid = (540 * 1920 + 960) * 4;
        assert_eq!(&dst[mid..mid + 4], &[21, 42, 84, 255]);
        assert_eq!(&dst[dst.len() - 4..], &[21, 42, 84, 255]);

        // 5. Edge dimensions: 0x0 rejected, 1x1 clamps to even 2x2 preserving pixel.
        assert_eq!(scale_rgba_fit(&[], 0, 0, 1920, 1080, &mut dst), None);
        assert_eq!(
            scale_rgba_fit(&[10, 20, 30, 255], 1, 1, 1920, 1080, &mut dst),
            Some((2, 2))
        );
        assert_eq!(dst, [10_u8, 20, 30, 255].repeat(4));
    }

    #[cfg(feature = "worker")]
    #[test]
    fn simd_yuv_roundtrip_rgba_channel_order() {
        // 8x4 image split into four 2x4 vertical bands: pure Red, pure Green, pure Blue, White.
        let width = 8_u32;
        let height = 4_u32;
        let mut src = vec![0_u8; (width * height * 4) as usize];
        let colors: [(u8, u8, u8, u8); 4] = [
            (255, 0, 0, 255),
            (0, 255, 0, 255),
            (0, 0, 255, 255),
            (255, 255, 255, 255),
        ];
        for row in 0..height as usize {
            for col in 0..width as usize {
                let (r, g, b, a) = colors[col / 2];
                let off = (row * width as usize + col) * 4;
                src[off] = r;
                src[off + 1] = g;
                src[off + 2] = b;
                src[off + 3] = a;
            }
        }

        let mut y = Vec::new();
        let mut u = Vec::new();
        let mut v = Vec::new();
        assert!(rgba_to_i420(&src, width, height, &mut y, &mut u, &mut v));
        assert_eq!(y.len(), (width * height) as usize);
        assert_eq!(u.len(), ((width / 2) * (height / 2)) as usize);
        assert_eq!(v.len(), ((width / 2) * (height / 2)) as usize);

        // Cross-check I420 chroma polarity directly so R/B swaps cannot cancel out in roundtrip.
        assert!(
            v[0] > u[0] && v[0] > 180 && u[0] < 120,
            "expected Red I420 chroma v > u, got u={}, v={}",
            u[0],
            v[0]
        );
        assert!(
            u[2] > v[2] && u[2] > 180 && v[2] < 120,
            "expected Blue I420 chroma u > v, got u={}, v={}",
            u[2],
            v[2]
        );

        let mut dst = Vec::new();
        let planes = I420Planes {
            width,
            height,
            y: &y,
            stride_y: width as usize,
            u: &u,
            stride_u: (width / 2) as usize,
            v: &v,
            stride_v: (width / 2) as usize,
        };
        assert!(i420_to_abgr(&planes, &mut dst));
        assert_eq!(dst.len(), src.len());

        // Check channel order on row 1 (interior): R, G, B must not be swapped!
        let px = |col: usize| -> [u8; 4] {
            let off = (width as usize + col) * 4;
            [dst[off], dst[off + 1], dst[off + 2], dst[off + 3]]
        };
        let red = px(0);
        assert!(
            red[0] > 220 && red[1] < 35 && red[2] < 35 && red[3] == 255,
            "expected pure red, got {red:?}"
        );
        let green = px(2);
        assert!(
            green[1] > 220 && green[0] < 35 && green[2] < 35 && green[3] == 255,
            "expected pure green, got {green:?}"
        );
        let blue = px(4);
        assert!(
            blue[2] > 220 && blue[0] < 35 && blue[1] < 35 && blue[3] == 255,
            "expected pure blue, got {blue:?}"
        );
        let white = px(6);
        assert!(
            white[0] > 240 && white[1] > 240 && white[2] > 240 && white[3] == 255,
            "expected white, got {white:?}"
        );

        // Negative cases: zero/odd dimensions, short buffers, undersized strides.
        assert!(!i420_to_abgr(
            &I420Planes {
                stride_y: (width - 1) as usize,
                ..planes
            },
            &mut dst
        ));
        assert!(!i420_to_abgr(
            &I420Planes {
                y: &y[..4],
                ..planes
            },
            &mut dst
        ));
        assert!(!i420_to_abgr(&I420Planes { width: 3, ..planes }, &mut dst));
        assert!(!rgba_to_i420(&src, 0, height, &mut y, &mut u, &mut v));
        assert!(!rgba_to_i420(&src, 3, 4, &mut y, &mut u, &mut v));
        assert!(!rgba_to_i420(
            &src[..4],
            width,
            height,
            &mut y,
            &mut u,
            &mut v
        ));
    }

    #[test]
    fn synthetic_screen_capture_emits_video_and_440hz_audio() {
        let cfg = ScreenShareConfig {
            source_id: SYNTHETIC_SCREEN_ID.to_string(),
            source_kind: ScreenSourceKind::Monitor,
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::Application {
                pid: None,
                stream_id: Some("rudis:synthetic:screen_audio".to_string()),
                label: Some("Synthetic".to_string()),
            },
        };
        let mut session = open_capture_session(&cfg).expect("open synthetic screen");
        assert!(session.is_audio_active());
        assert!(session.take_audio_unavailable_reason().is_none());

        let f0 = session
            .next_video_frame(Duration::from_millis(10))
            .expect("frame 0")
            .expect("some frame 0");
        let f1 = session
            .next_video_frame(Duration::from_millis(10))
            .expect("frame 1")
            .expect("some frame 1");
        assert_eq!((f0.width, f0.height), (1280, 720));
        assert_eq!(f0.rgba.len(), 1280 * 720 * 4);
        assert!(f1.timestamp_us > f0.timestamp_us);

        // Collect 100 ms (10 packets * 480 samples = 4800 samples) and verify ~440 Hz via zero crossings.
        let mut pcm = Vec::new();
        for _ in 0..10 {
            let pkt = session
                .next_audio_packet(Duration::from_millis(10))
                .expect("audio packet")
                .expect("some audio packet");
            assert_eq!(pkt.sample_rate, 48_000);
            assert_eq!(pkt.samples.len(), 480);
            pcm.extend_from_slice(&pkt.samples);
        }
        let rising_crossings = pcm.windows(2).filter(|w| w[0] <= 0 && w[1] > 0).count();
        // 440 Hz * 0.1 s = 44 full cycles.
        assert!(
            (42..=46).contains(&rising_crossings),
            "expected ~44 rising zero crossings for 440 Hz in 100 ms, got {rising_crossings}"
        );

        // `rudis:synthetic:screen-audio-fail`: video still succeeds, audio fails without fallback.
        let fail_cfg = ScreenShareConfig {
            source_id: SYNTHETIC_SCREEN_AUDIO_FAIL_ID.to_string(),
            ..cfg
        };
        let mut fail_session = open_capture_session(&fail_cfg).expect("open audio-fail synthetic");
        assert!(!fail_session.is_audio_active());
        assert!(fail_session.take_audio_unavailable_reason().is_some());
        assert!(
            fail_session
                .next_video_frame(Duration::from_millis(10))
                .expect("video still works")
                .is_some()
        );
        assert!(matches!(
            fail_session.next_audio_packet(Duration::from_millis(10)),
            Err(ScreenCaptureError::AudioUnavailable(_))
        ));
    }

    #[test]
    fn stereo_to_mono_downmix_preserves_both_channels() {
        let mut mono = Vec::new();

        // Left-only signal must survive at 0.5x amplitude.
        downmix_stereo_to_mono_i16(&[10_000, 0, -10_000, 0], &mut mono);
        assert_eq!(mono, vec![5_000, -5_000]);

        // Right-only signal must ALSO survive at 0.5x amplitude (not dropped!).
        downmix_stereo_to_mono_i16(&[0, 10_000, 0, -10_000], &mut mono);
        assert_eq!(mono, vec![5_000, -5_000]);

        // Extreme values must not overflow i16.
        downmix_stereo_to_mono_i16(&[i16::MAX, i16::MAX, i16::MIN, i16::MIN], &mut mono);
        assert_eq!(mono, vec![i16::MAX, i16::MIN]);

        // Empty and trailing odd sample handled cleanly without panic.
        downmix_stereo_to_mono_i16(&[], &mut mono);
        assert!(mono.is_empty());
        downmix_stereo_to_mono_i16(&[1000, 3000, 9999], &mut mono);
        assert_eq!(mono, vec![2000]);
    }

    #[test]
    fn linux_wayland_cursor_mode_selection() {
        use self::linux_wayland::{
            WaylandCursorCapabilities, WaylandCursorMode, select_wayland_cursor_mode,
        };

        // Prefers Embedded when supported alongside other modes.
        assert_eq!(
            select_wayland_cursor_mode(WaylandCursorCapabilities {
                hidden: true,
                embedded: true,
                metadata: true,
            }),
            Some(WaylandCursorMode::Embedded)
        );
        // Falls back to Metadata when Embedded is not supported.
        assert_eq!(
            select_wayland_cursor_mode(WaylandCursorCapabilities {
                hidden: true,
                embedded: false,
                metadata: true,
            }),
            Some(WaylandCursorMode::Metadata)
        );
        // Falls back to Hidden when only Hidden is supported.
        assert_eq!(
            select_wayland_cursor_mode(WaylandCursorCapabilities {
                hidden: true,
                embedded: false,
                metadata: false,
            }),
            Some(WaylandCursorMode::Hidden)
        );
        // Returns None when portal advertises no cursor modes (prevents portal closing session).
        assert_eq!(
            select_wayland_cursor_mode(WaylandCursorCapabilities {
                hidden: false,
                embedded: false,
                metadata: false,
            }),
            None
        );
    }

    #[test]
    fn linux_wayland_framerate_mapping() {
        use self::linux_wayland::wayland_framerate_for;

        assert_eq!(wayland_framerate_for(ScreenFrameRate::Fps30), (30, 1));
        assert_eq!(wayland_framerate_for(ScreenFrameRate::Fps60), (60, 1));
    }

    #[test]
    fn linux_backend_selector_wayland_vs_x11() {
        assert_eq!(
            select_linux_backend(Some("wayland-0"), Some("x11"), Some(":0")),
            LinuxDisplayBackend::Wayland
        );
        assert_eq!(
            select_linux_backend(None, Some("wayland"), Some(":0")),
            LinuxDisplayBackend::Wayland
        );
        assert_eq!(
            select_linux_backend(Some(""), Some("WAYLAND"), None),
            LinuxDisplayBackend::Wayland
        );
        assert_eq!(
            select_linux_backend(None, Some("x11"), Some(":0")),
            LinuxDisplayBackend::X11
        );
        assert_eq!(
            select_linux_backend(Some("   "), None, Some(":1")),
            LinuxDisplayBackend::X11
        );
        assert_eq!(
            select_linux_backend(None, Some("tty"), None),
            LinuxDisplayBackend::None
        );
        assert_eq!(
            select_linux_backend(Some(""), Some(""), Some("")),
            LinuxDisplayBackend::None
        );
    }

    #[test]
    fn windows_audio_mode_never_falls_back_to_system_on_app_failure() {
        use self::windows::{WindowsAudioPlan, resolve_windows_audio_plan};

        let app_mode = ScreenAudioMode::Application {
            pid: Some(4242),
            stream_id: None,
            label: Some("Game".to_string()),
        };

        // Windows 11 / Server 2022+ (build >= 20348) with successful activation -> ApplicationLoopback.
        assert_eq!(
            resolve_windows_audio_plan(&app_mode, 22621, true, true, 100),
            WindowsAudioPlan::ApplicationLoopback { pid: 4242 }
        );

        // Activation error on modern Windows -> Unavailable, NEVER System!
        assert!(matches!(
            resolve_windows_audio_plan(&app_mode, 22621, false, true, 100),
            WindowsAudioPlan::Unavailable { .. }
        ));

        // Older Windows (< 20348) -> Unavailable, NEVER System!
        assert!(matches!(
            resolve_windows_audio_plan(&app_mode, 19045, false, false, 100),
            WindowsAudioPlan::Unavailable { .. }
        ));

        // Missing PID in Application mode -> Unavailable, NEVER System!
        let app_no_pid = ScreenAudioMode::Application {
            pid: None,
            stream_id: None,
            label: None,
        };
        assert!(matches!(
            resolve_windows_audio_plan(&app_no_pid, 22621, true, true, 100),
            WindowsAudioPlan::Unavailable { .. }
        ));

        // Explicit System on build >= 20348 -> exclude-self-PID process loopback.
        assert_eq!(
            resolve_windows_audio_plan(&ScreenAudioMode::System, 22621, true, true, 100),
            WindowsAudioPlan::SystemExcludeSelfPid { self_pid: 100 }
        );

        // Explicit System on build < 20348 -> render-device loopback with echo warning.
        assert!(matches!(
            resolve_windows_audio_plan(&ScreenAudioMode::System, 19045, false, false, 100),
            WindowsAudioPlan::SystemRenderLoopback {
                echo_warning: Some(_)
            }
        ));

        // None -> Disabled.
        assert_eq!(
            resolve_windows_audio_plan(&ScreenAudioMode::None, 22621, true, true, 100),
            WindowsAudioPlan::Disabled
        );
    }

    #[test]
    fn macos_scstream_topology_matrix() {
        use self::macos::{MacOsVersion, ScStreamFilterKind, plan_scstream_topology};

        let macos_13 = MacOsVersion::new(13, 0, 0);
        let macos_12_5 = MacOsVersion::new(12, 5, 0);
        let macos_12_2 = MacOsVersion::new(12, 2, 0);

        let app_mode = ScreenAudioMode::Application {
            pid: Some(777),
            stream_id: None,
            label: Some("App".to_string()),
        };

        // 1. (Window, None) on macOS 13+: 1 stream, DesktopIndependentWindow, captures_audio = false.
        let t = plan_scstream_topology(
            ScreenSourceKind::Window,
            &ScreenAudioMode::None,
            macos_13,
            true,
        )
        .expect("Window + None");
        assert_eq!(
            t.video_stream.filter,
            ScStreamFilterKind::DesktopIndependentWindow
        );
        assert!(!t.video_stream.captures_audio);
        assert!(t.audio_stream.is_none());
        assert!(t.audio_unavailable_reason.is_none());

        // 2. (Window, Application) on macOS 13+: 2 streams (window video + 2x2 DisplayIncludingApp audio).
        let t = plan_scstream_topology(ScreenSourceKind::Window, &app_mode, macos_13, true)
            .expect("Window + Application");
        assert_eq!(
            t.video_stream.filter,
            ScStreamFilterKind::DesktopIndependentWindow
        );
        assert!(!t.video_stream.captures_audio);
        let audio = t.audio_stream.expect("separate audio stream");
        assert_eq!(
            audio.filter,
            ScStreamFilterKind::DisplayIncludingApp { pid: 777 }
        );
        assert!(audio.captures_audio);
        assert!(audio.excludes_current_process_audio);
        assert!(audio.minimal_video_2x2);
        assert!(t.audio_unavailable_reason.is_none());

        // 3. (Window, System) on macOS 13+: 2 streams (window video + 2x2 DisplayExcludingRudis audio).
        let t = plan_scstream_topology(
            ScreenSourceKind::Window,
            &ScreenAudioMode::System,
            macos_13,
            true,
        )
        .expect("Window + System");
        assert_eq!(
            t.video_stream.filter,
            ScStreamFilterKind::DesktopIndependentWindow
        );
        assert!(!t.video_stream.captures_audio);
        let audio = t.audio_stream.expect("separate system audio stream");
        assert_eq!(audio.filter, ScStreamFilterKind::DisplayExcludingRudis);
        assert!(audio.captures_audio);
        assert!(audio.excludes_current_process_audio);
        assert!(audio.minimal_video_2x2);
        assert!(t.audio_unavailable_reason.is_none());

        // 4. (Monitor, None) on macOS 13+: 1 stream, DisplayExcludingRudis, captures_audio = false.
        let t = plan_scstream_topology(
            ScreenSourceKind::Monitor,
            &ScreenAudioMode::None,
            macos_13,
            true,
        )
        .expect("Monitor + None");
        assert_eq!(
            t.video_stream.filter,
            ScStreamFilterKind::DisplayExcludingRudis
        );
        assert!(!t.video_stream.captures_audio);
        assert!(t.audio_stream.is_none());
        assert!(t.audio_unavailable_reason.is_none());

        // 5. (Monitor, System) on macOS 13+: 1 stream, DisplayExcludingRudis, captures_audio = true.
        let t = plan_scstream_topology(
            ScreenSourceKind::Monitor,
            &ScreenAudioMode::System,
            macos_13,
            true,
        )
        .expect("Monitor + System");
        assert_eq!(
            t.video_stream.filter,
            ScStreamFilterKind::DisplayExcludingRudis
        );
        assert!(t.video_stream.captures_audio);
        assert!(t.video_stream.excludes_current_process_audio);
        assert!(!t.video_stream.minimal_video_2x2);
        assert!(t.audio_stream.is_none());
        assert!(t.audio_unavailable_reason.is_none());

        // 6. (Monitor, Application) on macOS 13+: 2 streams (monitor video + 2x2 DisplayIncludingApp audio).
        let t = plan_scstream_topology(ScreenSourceKind::Monitor, &app_mode, macos_13, true)
            .expect("Monitor + Application");
        assert_eq!(
            t.video_stream.filter,
            ScStreamFilterKind::DisplayExcludingRudis
        );
        assert!(!t.video_stream.captures_audio);
        let audio = t.audio_stream.expect("separate app audio stream");
        assert_eq!(
            audio.filter,
            ScStreamFilterKind::DisplayIncludingApp { pid: 777 }
        );
        assert!(audio.captures_audio);
        assert!(audio.excludes_current_process_audio);
        assert!(audio.minimal_video_2x2);
        assert!(t.audio_unavailable_reason.is_none());

        // macOS 12.3..12.7: video works (1 stream, no audio), audio requests yield audio_unavailable_reason.
        for kind in [ScreenSourceKind::Window, ScreenSourceKind::Monitor] {
            let t_none = plan_scstream_topology(kind, &ScreenAudioMode::None, macos_12_5, false)
                .expect("macOS 12.5 None");
            assert!(!t_none.video_stream.captures_audio);
            assert!(t_none.audio_stream.is_none());
            assert!(t_none.audio_unavailable_reason.is_none());

            for mode in [&app_mode, &ScreenAudioMode::System] {
                let t_aud = plan_scstream_topology(kind, mode, macos_12_5, false)
                    .expect("macOS 12.5 audio requested");
                assert!(!t_aud.video_stream.captures_audio);
                assert!(t_aud.audio_stream.is_none());
                assert!(t_aud.audio_unavailable_reason.is_some());
            }
        }

        // Application without PID never falls back to System.
        let app_no_pid = ScreenAudioMode::Application {
            pid: None,
            stream_id: None,
            label: None,
        };
        let t_no_pid =
            plan_scstream_topology(ScreenSourceKind::Monitor, &app_no_pid, macos_13, true)
                .expect("Monitor + Application(no pid)");
        assert!(!t_no_pid.video_stream.captures_audio);
        assert!(t_no_pid.audio_stream.is_none());
        assert!(t_no_pid.audio_unavailable_reason.is_some());

        // macOS < 12.3 is unsupported.
        assert!(
            plan_scstream_topology(
                ScreenSourceKind::Monitor,
                &ScreenAudioMode::None,
                macos_12_2,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn screen_capture_drop_stops_session_cleanly() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        struct DropTrackedSession {
            inner: Box<dyn ScreenCaptureSession>,
            stopped: Arc<AtomicBool>,
        }

        impl Drop for DropTrackedSession {
            fn drop(&mut self) {
                self.inner.stop();
                self.stopped.store(true, Ordering::Release);
            }
        }

        let cfg = ScreenShareConfig {
            source_id: SYNTHETIC_SCREEN_ID.to_string(),
            source_kind: ScreenSourceKind::Monitor,
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::System,
        };

        let stopped = Arc::new(AtomicBool::new(false));
        {
            let mut session = open_capture_session(&cfg).expect("open synthetic");
            assert!(
                session
                    .next_video_frame(Duration::from_millis(10))
                    .expect("video frame")
                    .is_some()
            );
            let tracked = DropTrackedSession {
                inner: session,
                stopped: Arc::clone(&stopped),
            };
            drop(tracked);
        }
        assert!(stopped.load(Ordering::Acquire));

        // Direct stop() followed by next_video_frame returns SourceClosed and disables audio.
        let mut session = open_capture_session(&cfg).expect("open synthetic 2");
        assert!(session.is_audio_active());
        session.stop();
        assert!(!session.is_audio_active());
        assert!(matches!(
            session.next_video_frame(Duration::from_millis(10)),
            Err(ScreenCaptureError::SourceClosed(_))
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_screen_audio_mode_switch_clears_queue_and_preserves_early_unavailable() {
        use std::sync::atomic::Ordering;

        let mut audio = LinuxScreenAudio::new();

        // 1. Enqueue stale System packets, then switch to Application: old queue must be dropped.
        let mut sys_tx_hold = None;
        audio.reset_for_mode(ScreenAudioMode::System);
        assert!(audio.activate_stream("sys", |tx, _, _| {
            tx.try_send(ScreenAudioPacket {
                samples: vec![111; 4],
                sample_rate: 48_000,
            })
            .expect("send system packet");
            sys_tx_hold = Some(tx);
            Ok(None)
        }));

        let mut app_tx_hold = None;
        audio.reset_for_mode(ScreenAudioMode::Application {
            pid: Some(42),
            stream_id: Some("sink-input:7".to_string()),
            label: None,
        });
        assert!(audio.activate_stream("app", |tx, _, _| {
            tx.try_send(ScreenAudioPacket {
                samples: vec![222; 4],
                sample_rate: 48_000,
            })
            .expect("send app packet");
            app_tx_hold = Some(tx);
            Ok(None)
        }));
        drop(sys_tx_hold);

        let pkt = audio
            .next_audio_packet(Duration::from_millis(10))
            .expect("app packet ok")
            .expect("app packet some");
        assert_eq!(pkt.samples, vec![222; 4]);

        // 2. Dropping the callback sender makes `next_audio_packet` observe `Disconnected`.
        drop(app_tx_hold);
        assert!(matches!(
            audio.next_audio_packet(Duration::from_millis(10)),
            Err(ScreenCaptureError::AudioUnavailable(_))
        ));
        assert!(!audio.is_audio_active());

        // 3. Early `on_unavailable` during stream setup must not be overwritten by `active = true`.
        audio.reset_for_mode(ScreenAudioMode::Application {
            pid: Some(42),
            stream_id: Some("sink-input:8".to_string()),
            label: None,
        });
        let started = audio.activate_stream("app", |_tx, active_flag, reason_slot| {
            active_flag.store(false, Ordering::Release);
            *reason_slot.lock().expect("reason lock") =
                Some("Поток приложения завершился при старте".to_string());
            Ok(None)
        });
        assert!(!started);
        assert!(!audio.is_audio_active());
        assert_eq!(
            audio.next_audio_packet(Duration::from_millis(10)),
            Err(ScreenCaptureError::AudioUnavailable(
                "Поток приложения завершился при старте".to_string()
            ))
        );

        // 4. Backend `Err` resets `active` back to `false` and records the error reason.
        audio.reset_for_mode(ScreenAudioMode::Application {
            pid: Some(42),
            stream_id: Some("sink-input:9".to_string()),
            label: None,
        });
        let failed = audio.activate_stream("app", |_tx, _, _| Err("denied".to_string()));
        assert!(!failed);
        assert!(!audio.is_audio_active());
        assert_eq!(
            audio.next_audio_packet(Duration::from_millis(10)),
            Err(ScreenCaptureError::AudioUnavailable(
                "app: denied".to_string()
            ))
        );
    }

    #[test]
    fn windows_audio_reopen_decision_table_covers_all_plans_and_retry_bounds() {
        use super::windows::WindowsAudioPlan;
        use super::{
            WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS, WindowsAudioReopenDecision,
            decide_windows_audio_reopen,
        };

        let app_plan = WindowsAudioPlan::ApplicationLoopback { pid: 4242 };
        let exclude_self_plan = WindowsAudioPlan::SystemExcludeSelfPid { self_pid: 1001 };
        let render_plan = WindowsAudioPlan::SystemRenderLoopback { echo_warning: None };
        let disabled_plan = WindowsAudioPlan::Disabled;
        let unavail_plan = WindowsAudioPlan::Unavailable {
            reason: "denied".to_string(),
        };

        let cases: &[(
            &WindowsAudioPlan,
            bool,
            u32,
            u32,
            WindowsAudioReopenDecision,
        )] = &[
            // All active loopback plans reopen on device invalidation while below max_attempts.
            (
                &app_plan,
                true,
                0,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::Reopen,
            ),
            (
                &app_plan,
                true,
                2,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::Reopen,
            ),
            (
                &app_plan,
                true,
                3,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::GiveUp,
            ),
            (
                &exclude_self_plan,
                true,
                0,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::Reopen,
            ),
            (
                &exclude_self_plan,
                true,
                2,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::Reopen,
            ),
            (
                &exclude_self_plan,
                true,
                3,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::GiveUp,
            ),
            (
                &render_plan,
                true,
                0,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::Reopen,
            ),
            (
                &render_plan,
                true,
                3,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::GiveUp,
            ),
            // Non-invalidation errors never trigger reopen.
            (
                &app_plan,
                false,
                0,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::GiveUp,
            ),
            (
                &exclude_self_plan,
                false,
                0,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::GiveUp,
            ),
            (
                &render_plan,
                false,
                0,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::GiveUp,
            ),
            // Disabled / Unavailable plans never trigger reopen.
            (
                &disabled_plan,
                true,
                0,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::GiveUp,
            ),
            (
                &unavail_plan,
                true,
                0,
                WINDOWS_AUDIO_MAX_REOPEN_ATTEMPTS,
                WindowsAudioReopenDecision::GiveUp,
            ),
            // Zero retry budget gives up immediately.
            (&app_plan, true, 0, 0, WindowsAudioReopenDecision::GiveUp),
        ];

        for &(plan, invalidated, attempts, max_attempts, expected) in cases {
            assert_eq!(
                decide_windows_audio_reopen(plan, invalidated, attempts, max_attempts),
                expected,
                "plan={plan:?} invalidated={invalidated} attempts={attempts} max={max_attempts}"
            );
        }
    }

    #[test]
    fn parse_windows_source_id_table_validates_prefixes_and_positive_handles() {
        use super::{WindowsSourceId, parse_windows_source_id};

        let valid_cases = [
            ("win:monitor:1", WindowsSourceId::Monitor(1)),
            ("win:monitor:65537", WindowsSourceId::Monitor(65_537)),
            ("win:window:42", WindowsSourceId::Window(42)),
            ("win:window:131072", WindowsSourceId::Window(131_072)),
        ];
        for (input, expected) in valid_cases {
            assert_eq!(
                parse_windows_source_id(input),
                Ok(expected),
                "expected Ok for '{input}'"
            );
        }

        let invalid_cases = [
            "",
            "invalid",
            "monitor:1",
            "window:1",
            "monitor:0",
            "monitor:-1",
            "window:0",
            "window:-1",
            "win:monitor:",
            "win:window:",
            "win:monitor:0",
            "win:monitor:-1",
            "win:monitor:-42",
            "win:window:0",
            "win:window:-1",
            "win:window:-99",
            "win:monitor:abc",
            "win:window:notanumber",
            "win:monitor: 1",
            "win:window:1 ",
        ];
        for input in invalid_cases {
            assert!(
                parse_windows_source_id(input).is_err(),
                "expected Err for invalid Windows source_id '{input}'"
            );
        }
    }

    #[test]
    fn is_excluded_rudis_pid_with_matches_self_and_host_pids() {
        use super::{is_excluded_rudis_pid, is_excluded_rudis_pid_with};

        assert!(is_excluded_rudis_pid_with(100, 100, None));
        assert!(!is_excluded_rudis_pid_with(200, 100, None));

        assert!(is_excluded_rudis_pid_with(100, 100, Some(200)));
        assert!(is_excluded_rudis_pid_with(200, 100, Some(200)));
        assert!(!is_excluded_rudis_pid_with(300, 100, Some(200)));

        assert!(is_excluded_rudis_pid(std::process::id()));
    }
}
