//! macOS ScreenCaptureKit backend (`objc2-screen-capture-kit = "0.3"`).
//!
//! The 6-cell `SCStream` topology matrix (`plan_scstream_topology`) is compiled on all
//! platforms so unit tests verify every `(Window|Monitor) x (None|Application|System)` cell
//! and macOS `12.3..12.7` fallback behavior on Linux CI.

use rudis_core::traits::{ScreenAudioMode, ScreenSourceKind};

/// Parsed macOS version (`NSProcessInfo.operatingSystemVersion`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct MacOsVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl MacOsVersion {
    #[must_use]
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    /// ScreenCaptureKit video capture requires macOS 12.3+.
    #[must_use]
    pub const fn supports_screencapturekit(self) -> bool {
        self.major > 12 || (self.major == 12 && self.minor >= 3)
    }

    /// ScreenCaptureKit audio capture (`capturesAudio` / `excludesCurrentProcessAudio`)
    /// requires macOS 13.0+.
    #[must_use]
    pub const fn supports_audio(self) -> bool {
        self.major >= 13
    }
}

/// Parsed macOS ScreenCaptureKit source identifier (`macos:display:<u32>` or `macos:window:<u32>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacOsSourceId {
    Display(u32),
    Window(u32),
}

/// Validate and parse a macOS screen-capture `source_id` against `source_kind` before calling
/// `SCShareableContent`, so malformed IDs deterministically fail with `InvalidArgument` even
/// without TCC Screen Recording permission.
pub fn parse_macos_source_id(
    source_id: &str,
    source_kind: ScreenSourceKind,
) -> Result<MacOsSourceId, String> {
    match source_kind {
        ScreenSourceKind::Monitor => {
            let id = source_id
                .strip_prefix("macos:display:")
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&id| id > 0)
                .ok_or_else(|| format!("Некорректный идентификатор дисплея: {source_id}"))?;
            Ok(MacOsSourceId::Display(id))
        }
        ScreenSourceKind::Window => {
            let id = source_id
                .strip_prefix("macos:window:")
                .and_then(|s| s.parse::<u32>().ok())
                .filter(|&id| id > 0)
                .ok_or_else(|| format!("Некорректный идентификатор окна: {source_id}"))?;
            Ok(MacOsSourceId::Window(id))
        }
        ScreenSourceKind::Portal => Err(format!(
            "Портальный источник не поддерживается на macOS: {source_id}"
        )),
    }
}

/// Content filter flavor for an `SCStream`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScStreamFilterKind {
    /// `SCContentFilter(desktopIndependentWindow: target_window)`.
    DesktopIndependentWindow,
    /// `SCContentFilter(display:excludingApplications:[rudis_app] exceptingWindows:[])`.
    DisplayExcludingRudis,
    /// `SCContentFilter(display:includingApplications:[target_app] exceptingWindows:[])`.
    DisplayIncludingApp { pid: u32 },
}

/// Configuration specification for a single `SCStream` instance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScStreamSpec {
    pub filter: ScStreamFilterKind,
    pub captures_audio: bool,
    pub excludes_current_process_audio: bool,
    /// Light audio-only helper stream (`width = 2`, `height = 2`, rare `minimumFrameInterval`,
    /// video sample buffers discarded).
    pub minimal_video_2x2: bool,
}

/// Complete 1-stream or 2-stream ScreenCaptureKit topology for a capture session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScStreamTopology {
    pub video_stream: ScStreamSpec,
    pub audio_stream: Option<ScStreamSpec>,
    pub audio_unavailable_reason: Option<String>,
}

/// Plan the exact 1-stream vs 2-stream ScreenCaptureKit topology per spec §4.4:
///
/// - **Window + None:** 1 stream (`DesktopIndependentWindow`, `captures_audio = false`).
/// - **Window + Application (macOS 13+):** 2 streams — window video (`captures_audio = false`)
///   + light 2×2 audio stream (`DisplayIncludingApp`, `captures_audio = true`, `excludes_current_process_audio = true`).
/// - **Window + System (macOS 13+):** 2 streams — window video (`captures_audio = false`)
///   + light 2×2 audio stream (`DisplayExcludingRudis`, `captures_audio = true`, `excludes_current_process_audio = true`).
/// - **Monitor + None:** 1 stream (`DisplayExcludingRudis`, `captures_audio = false`).
/// - **Monitor + System (macOS 13+):** 1 stream (`DisplayExcludingRudis`, `captures_audio = true`, `excludes_current_process_audio = true`).
/// - **Monitor + Application (macOS 13+):** 2 streams — monitor video (`captures_audio = false`)
///   + light 2×2 audio stream (`DisplayIncludingApp`, `captures_audio = true`, `excludes_current_process_audio = true`).
/// - **macOS 12.3..12.7 (or missing audio selectors):** video works (1 stream, `captures_audio = false`);
///   any non-`None` audio request returns `audio_unavailable_reason = Some(...)`.
/// - **Privacy invariant:** `Application` without a target PID never falls back to `System`.
pub fn plan_scstream_topology(
    source_kind: ScreenSourceKind,
    audio_mode: &ScreenAudioMode,
    os_version: MacOsVersion,
    audio_selectors_supported: bool,
) -> Result<ScStreamTopology, String> {
    if !os_version.supports_screencapturekit() {
        return Err(format!(
            "ScreenCaptureKit требует macOS 12.3+ (текущая версия {}.{}.{})",
            os_version.major, os_version.minor, os_version.patch
        ));
    }

    let video_filter = match source_kind {
        ScreenSourceKind::Window => ScStreamFilterKind::DesktopIndependentWindow,
        ScreenSourceKind::Monitor | ScreenSourceKind::Portal => {
            ScStreamFilterKind::DisplayExcludingRudis
        }
    };

    let base_video = ScStreamSpec {
        filter: video_filter,
        captures_audio: false,
        excludes_current_process_audio: false,
        minimal_video_2x2: false,
    };

    let video_only = |reason: Option<&str>| {
        Ok(ScStreamTopology {
            video_stream: base_video,
            audio_stream: None,
            audio_unavailable_reason: reason.map(str::to_string),
        })
    };
    let with_audio_helper = |filter| {
        Ok(ScStreamTopology {
            video_stream: base_video,
            audio_stream: Some(ScStreamSpec {
                filter,
                captures_audio: true,
                excludes_current_process_audio: true,
                minimal_video_2x2: true,
            }),
            audio_unavailable_reason: None,
        })
    };

    if matches!(audio_mode, ScreenAudioMode::None) {
        return video_only(None);
    }
    if !os_version.supports_audio() || !audio_selectors_supported {
        return video_only(Some(
            "Захват звука экрана на macOS требует macOS 13.0 или новее",
        ));
    }

    match (source_kind, audio_mode) {
        (ScreenSourceKind::Monitor | ScreenSourceKind::Portal, ScreenAudioMode::System) => {
            Ok(ScStreamTopology {
                video_stream: ScStreamSpec {
                    filter: ScStreamFilterKind::DisplayExcludingRudis,
                    captures_audio: true,
                    excludes_current_process_audio: true,
                    minimal_video_2x2: false,
                },
                audio_stream: None,
                audio_unavailable_reason: None,
            })
        }
        (ScreenSourceKind::Window, ScreenAudioMode::System) => {
            with_audio_helper(ScStreamFilterKind::DisplayExcludingRudis)
        }
        (_, ScreenAudioMode::Application { pid, .. }) => {
            let Some(target_pid) = *pid else {
                // Privacy invariant: NEVER fall back to System when Application PID is missing.
                return video_only(Some(
                    "Не удалось определить процесс выбранного приложения для захвата звука",
                ));
            };
            with_audio_helper(ScStreamFilterKind::DisplayIncludingApp { pid: target_pid })
        }
        (_, ScreenAudioMode::None) => video_only(None),
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum StreamStopEffect {
    StopVideo(String),
    DisableAudio(String),
    Ignore,
}

#[cfg(any(target_os = "macos", test))]
fn classify_stream_stop(accept_video: bool, accept_audio: bool, detail: &str) -> StreamStopEffect {
    let reason = if detail.trim().is_empty() {
        "macOS screen capture stopped".to_string()
    } else {
        detail.to_string()
    };
    if accept_video {
        StreamStopEffect::StopVideo(reason)
    } else if accept_audio {
        StreamStopEffect::DisableAudio(reason)
    } else {
        StreamStopEffect::Ignore
    }
}

#[cfg(any(target_os = "macos", test))]
fn convert_bgra_to_rgba_rows(
    src: &[u8],
    src_stride: usize,
    width: usize,
    height: usize,
    dst: &mut Vec<u8>,
) -> bool {
    let Some(row_bytes) = width.checked_mul(4) else {
        dst.clear();
        return false;
    };
    if width == 0 || height == 0 || src_stride < row_bytes {
        dst.clear();
        return false;
    }
    let Some(required_src) = (height - 1)
        .checked_mul(src_stride)
        .and_then(|offset| offset.checked_add(row_bytes))
    else {
        dst.clear();
        return false;
    };
    if src.len() < required_src {
        dst.clear();
        return false;
    }
    let Some(total_bytes) = row_bytes.checked_mul(height) else {
        dst.clear();
        return false;
    };
    dst.resize(total_bytes, 0);
    for y in 0..height {
        let src_start = y * src_stride;
        let src_row = &src[src_start..src_start + row_bytes];
        let dst_row = &mut dst[y * row_bytes..(y + 1) * row_bytes];
        for (src_px, dst_px) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0)
        {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = src_px[3];
        }
    }
    true
}

/// Convert logical macOS points (`SCWindow.frame().size` / `SCDisplay.width()/height()`)
/// into physical pixel dimensions using the display's backing scale factor.
///
/// Non-finite or non-positive scale factors safely fall back to `1.0`. Zero input
/// dimensions return `(0, 0)`.
#[must_use]
pub fn scale_logical_size_for_backing(
    logical_w: u32,
    logical_h: u32,
    backing_scale: f64,
) -> (u32, u32) {
    if logical_w == 0 || logical_h == 0 {
        return (0, 0);
    }
    let scale = if backing_scale.is_finite() && backing_scale > 0.0 {
        backing_scale
    } else {
        1.0
    };
    let max_dim = f64::from(u32::MAX);
    let w = (f64::from(logical_w) * scale).round().clamp(1.0, max_dim) as u32;
    let h = (f64::from(logical_h) * scale).round().clamp(1.0, max_dim) as u32;
    (w, h)
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use block2::{DynBlock, RcBlock};
    use dispatch2::{DispatchQueue, DispatchRetained};
    use objc2::rc::Retained;
    use objc2::runtime::ProtocolObject;
    use objc2::{AnyThread, DefinedClass, Message, define_class, msg_send, sel};
    use objc2_core_media::{CMSampleBuffer, CMTime};
    use objc2_foundation::{
        NSArray, NSError, NSInteger, NSObject, NSObjectProtocol, NSProcessInfo,
    };
    use objc2_screen_capture_kit::{
        SCContentFilter, SCDisplay, SCRunningApplication, SCShareableContent, SCStream,
        SCStreamConfiguration, SCStreamDelegate, SCStreamOutput, SCStreamOutputType, SCWindow,
    };
    use rudis_core::traits::{
        AudioAppSourceInfo, MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
        ScreenResolution, ScreenShareConfig, ScreenSourceInfo, ScreenSourceKind,
    };

    use super::{
        MacOsVersion, ScStreamFilterKind, ScStreamSpec, ScStreamTopology, plan_scstream_topology,
    };
    use crate::audio::TARGET_SAMPLE_RATE;
    use crate::screen_capture::macos_audio::{
        MacOsAudioPipeline, classify_asbd_pcm_format, sanitize_sample_rate,
        validate_audio_buffer_list_count, validate_audio_buffer_list_size,
    };
    use crate::screen_capture::{
        CapturedVideoFrame, ScreenAudioPacket, ScreenCaptureError, ScreenCaptureSession,
        fit_even_dimensions, target_bounding_box,
    };

    const TCC_PERMISSION_ERROR: &str = "Нет разрешения на запись экрана (macOS Screen Recording). Откройте Системные настройки → Конфиденциальность и безопасность → Запись экрана и разрешите доступ Rudis.";
    const SC_STREAM_ERROR_USER_DECLINED: NSInteger = -3801;
    const BGRA_PIXEL_FORMAT: u32 = 0x4247_5241; // kCVPixelFormatType_32BGRA ('BGRA')
    const K_CVPIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
    const K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;
    const K_CMSAMPLE_BUFFER_FLAG_AUDIO_BUFFER_LIST_ASSURE_16_BYTE_ALIGNMENT: u32 = 1 << 0;
    const MAX_SC_DIM: usize = 16_384;
    const AUDIO_CHANNEL_CAPACITY: usize = 32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioStreamBasicDescription {
        sample_rate: f64,
        _format_id: u32,
        format_flags: u32,
        _bytes_per_packet: u32,
        _frames_per_packet: u32,
        _bytes_per_frame: u32,
        channels_per_frame: u32,
        bits_per_channel: u32,
        _reserved: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioBuffer {
        _number_channels: u32,
        data_byte_size: u32,
        data: *mut c_void,
    }

    #[repr(C)]
    struct AudioBufferListHeader {
        _number_buffers: u32,
        buffers: [AudioBuffer; 1],
    }

    #[repr(C, align(16))]
    #[derive(Clone, Copy)]
    struct Aligned16([u8; 16]);

    #[link(name = "CoreMedia", kind = "framework")]
    unsafe extern "C" {
        fn CMTimeMake(value: i64, timescale: i32) -> CMTime;
        fn CMSampleBufferGetImageBuffer(sbuf: *const CMSampleBuffer) -> *mut c_void;
        fn CMSampleBufferGetFormatDescription(sbuf: *const CMSampleBuffer) -> *const c_void;
        fn CMAudioFormatDescriptionGetStreamBasicDescription(
            desc: *const c_void,
        ) -> *const AudioStreamBasicDescription;
        fn CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
            sbuf: *const CMSampleBuffer,
            buffer_list_size_needed_out: *mut usize,
            buffer_list_out: *mut c_void,
            buffer_list_size: usize,
            block_buffer_structure_allocator: *const c_void,
            block_buffer_memory_allocator: *const c_void,
            flags: u32,
            block_buffer_out: *mut *const c_void,
        ) -> i32;
    }

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferLockBaseAddress(pixel_buffer: *mut c_void, lock_flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(pixel_buffer: *mut c_void, unlock_flags: u64) -> i32;
        fn CVPixelBufferGetBaseAddress(pixel_buffer: *mut c_void) -> *const u8;
        fn CVPixelBufferGetBytesPerRow(pixel_buffer: *mut c_void) -> usize;
        fn CVPixelBufferGetWidth(pixel_buffer: *mut c_void) -> usize;
        fn CVPixelBufferGetHeight(pixel_buffer: *mut c_void) -> usize;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDisplayCopyDisplayMode(display: u32) -> *const c_void;
        fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
        fn CGDisplayModeGetWidth(mode: *const c_void) -> usize;
        fn CGDisplayModeRelease(mode: *const c_void);
    }

    fn filter_backing_scale(filter: &SCContentFilter) -> Option<f64> {
        // SAFETY: `respondsToSelector:` safely probes macOS 14+ `pointPixelScale`.
        let supported = unsafe { filter.respondsToSelector(sel!(pointPixelScale)) };
        if !supported {
            return None;
        }
        // SAFETY: Selector availability verified above.
        let scale = f64::from(unsafe { filter.pointPixelScale() });
        if scale.is_finite() && scale > 0.0 {
            Some(scale)
        } else {
            None
        }
    }

    fn display_backing_scale(display_id: u32) -> f64 {
        // SAFETY: `CGDisplayCopyDisplayMode` returns a retained mode or null.
        let mode = unsafe { CGDisplayCopyDisplayMode(display_id) };
        if mode.is_null() {
            return 1.0;
        }
        // SAFETY: `mode` is non-null until released below.
        let (pixel_w, logical_w) = unsafe {
            (
                CGDisplayModeGetPixelWidth(mode),
                CGDisplayModeGetWidth(mode),
            )
        };
        // SAFETY: Paired with `CGDisplayCopyDisplayMode`.
        unsafe {
            CGDisplayModeRelease(mode);
        }
        if pixel_w > 0 && logical_w > 0 {
            let scale = (pixel_w as f64) / (logical_w as f64);
            if scale.is_finite() && scale > 0.0 {
                return scale;
            }
        }
        1.0
    }

    fn fallback_window_backing_scale(
        content: &SCShareableContent,
        origin_x: f64,
        origin_y: f64,
        width: f64,
        height: f64,
    ) -> f64 {
        let displays = unsafe { content.displays() };
        let count = displays.count();
        if count == 0 {
            return 1.0;
        }
        let cx = origin_x + width * 0.5;
        let cy = origin_y + height * 0.5;
        for idx in 0..count {
            let display = displays.objectAtIndex(idx);
            let dframe = unsafe { display.frame() };
            let in_x = cx >= dframe.origin.x && cx < dframe.origin.x + dframe.size.width;
            let in_y = cy >= dframe.origin.y && cy < dframe.origin.y + dframe.size.height;
            if in_x && in_y {
                return display_backing_scale(unsafe { display.displayID() });
            }
        }
        let primary = displays.objectAtIndex(0);
        display_backing_scale(unsafe { primary.displayID() })
    }

    struct PixelBufferLockGuard(*mut c_void);

    impl Drop for PixelBufferLockGuard {
        fn drop(&mut self) {
            // SAFETY: Paired with a successful `CVPixelBufferLockBaseAddress` on `self.0`.
            unsafe {
                let _ = CVPixelBufferUnlockBaseAddress(self.0, K_CVPIXEL_BUFFER_LOCK_READ_ONLY);
            }
        }
    }

    struct CfReleaseGuard(*const c_void);

    impl Drop for CfReleaseGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was retained by CoreMedia and is released once on drop.
                unsafe {
                    CFRelease(self.0);
                }
            }
        }
    }

    /// Single-shot cross-thread transfer wrapper for immutable `Retained<T>` Objective-C snapshots.
    struct SendRetained<T: Message>(Retained<T>);

    // SAFETY: Transferred once across threads via a single-shot channel.
    unsafe impl<T: Message> Send for SendRetained<T> {}

    fn current_macos_version() -> MacOsVersion {
        let info = NSProcessInfo::processInfo();
        let ver = info.operatingSystemVersion();
        MacOsVersion::new(
            u32::try_from(ver.majorVersion).unwrap_or(0),
            u32::try_from(ver.minorVersion).unwrap_or(0),
            u32::try_from(ver.patchVersion).unwrap_or(0),
        )
    }

    fn audio_selectors_available() -> bool {
        // SAFETY: `SCStreamConfiguration::new()` allocates a fresh configuration object,
        // and `respondsToSelector:` safely probes macOS 13+ audio selectors at runtime.
        unsafe {
            let cfg = SCStreamConfiguration::new();
            cfg.respondsToSelector(sel!(setCapturesAudio:))
                && cfg.respondsToSelector(sel!(setExcludesCurrentProcessAudio:))
        }
    }

    fn classify_tcc_error(code: Option<NSInteger>, err: &str) -> MediaEngineError {
        let lower = err.to_ascii_lowercase();
        if code == Some(SC_STREAM_ERROR_USER_DECLINED)
            || lower.contains("declined")
            || lower.contains("permission")
            || lower.contains("tcc")
            || lower.contains("not authorized")
            || lower.contains("user declined")
        {
            MediaEngineError::Unavailable(TCC_PERMISSION_ERROR.to_string())
        } else {
            MediaEngineError::OperationFailed(format!("ScreenCaptureKit error: {err}"))
        }
    }

    fn fetch_shareable_content() -> Result<Retained<SCShareableContent>, MediaEngineError> {
        let ver = current_macos_version();
        if !ver.supports_screencapturekit() {
            return Err(MediaEngineError::Unavailable(format!(
                "ScreenCaptureKit требует macOS 12.3+ (текущая версия {}.{}.{})",
                ver.major, ver.minor, ver.patch
            )));
        }

        type ContentError = (Option<NSInteger>, String);
        let (tx, rx) = sync_channel::<Result<SendRetained<SCShareableContent>, ContentError>>(1);
        let block = RcBlock::new(
            move |content: *mut SCShareableContent, error: *mut NSError| {
                if !error.is_null() {
                    // SAFETY: `error` is a valid NSError pointer passed by ScreenCaptureKit.
                    let (code, desc) = unsafe {
                        let err = &*error;
                        (Some(err.code()), err.localizedDescription().to_string())
                    };
                    let _ = tx.send(Err((code, desc)));
                    return;
                }
                // SAFETY: `content` is a valid SCShareableContent pointer (or null) passed by ScreenCaptureKit.
                let Some(retained) = (unsafe { Retained::retain(content) }) else {
                    let _ = tx.send(Err((None, "SCShareableContent returned nil".to_string())));
                    return;
                };
                let _ = tx.send(Ok(SendRetained(retained)));
            },
        );

        // SAFETY: Invoking ScreenCaptureKit class completion handler with a valid RcBlock.
        unsafe {
            SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
                true,
                true,
                &block,
            );
        }

        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(SendRetained(content))) => Ok(content),
            Ok(Err((code, desc))) => Err(classify_tcc_error(code, &desc)),
            Err(_) => Err(MediaEngineError::Unavailable(
                "Таймаут перечисления источников ScreenCaptureKit".to_string(),
            )),
        }
    }

    fn run_stream_completion(
        timeout: Duration,
        op_name: &str,
        invoke: impl FnOnce(&DynBlock<dyn Fn(*mut NSError)>),
    ) -> Result<(), MediaEngineError> {
        let (tx, rx) = sync_channel::<Result<(), (NSInteger, String)>>(1);
        let block = RcBlock::new(move |error: *mut NSError| {
            if !error.is_null() {
                // SAFETY: `error` is a valid NSError pointer passed by ScreenCaptureKit.
                let (code, desc) = unsafe {
                    let err = &*error;
                    (err.code(), err.localizedDescription().to_string())
                };
                let _ = tx.send(Err((code, desc)));
            } else {
                let _ = tx.send(Ok(()));
            }
        });
        invoke(&block);
        match rx.recv_timeout(timeout) {
            Ok(Ok(())) => Ok(()),
            Ok(Err((code, desc))) => Err(classify_tcc_error(Some(code), &desc)),
            Err(_) => Err(MediaEngineError::OperationFailed(format!(
                "Таймаут ScreenCaptureKit ({op_name})"
            ))),
        }
    }

    /// Enumerate macOS displays and windows via ScreenCaptureKit.
    pub fn list_video_sources() -> Result<Vec<ScreenSourceInfo>, MediaEngineError> {
        let content = fetch_shareable_content()?;
        let mut out = Vec::new();
        let displays = unsafe { content.displays() };
        for idx in 0..displays.count() {
            let display = displays.objectAtIndex(idx);
            let display_id = unsafe { display.displayID() };
            let width = u32::try_from(unsafe { display.width() }).unwrap_or(0);
            let height = u32::try_from(unsafe { display.height() }).unwrap_or(0);
            out.push(ScreenSourceInfo {
                id: format!("macos:display:{display_id}"),
                kind: ScreenSourceKind::Monitor,
                title: format!("Display {}", idx + 1),
                app_name: None,
                pid: None,
                width,
                height,
                is_primary: idx == 0,
            });
        }

        let windows = unsafe { content.windows() };
        for idx in 0..windows.count() {
            let win = windows.objectAtIndex(idx);
            if !unsafe { win.isOnScreen() } {
                continue;
            }
            let frame = unsafe { win.frame() };
            let width = frame.size.width.max(0.0) as u32;
            let height = frame.size.height.max(0.0) as u32;
            if width < 16 || height < 16 {
                continue;
            }
            let app = unsafe { win.owningApplication() };
            let pid = app.as_ref().map(|a| unsafe { a.processID() });
            if pid
                .and_then(|p| u32::try_from(p).ok())
                .is_some_and(crate::screen_capture::is_excluded_rudis_pid)
            {
                continue;
            }
            let title = unsafe { win.title() }
                .map(|t| t.to_string())
                .unwrap_or_default();
            if title.trim().is_empty() {
                continue;
            }
            let app_name = app
                .as_ref()
                .map(|a| unsafe { a.applicationName().to_string() });
            let win_id = unsafe { win.windowID() };
            out.push(ScreenSourceInfo {
                id: format!("macos:window:{win_id}"),
                kind: ScreenSourceKind::Window,
                title,
                app_name,
                pid: pid.and_then(|p| u32::try_from(p).ok()),
                width,
                height,
                is_primary: false,
            });
        }
        Ok(out)
    }

    /// Enumerate running applications for macOS per-app ScreenCaptureKit audio isolation.
    pub fn list_audio_app_sources() -> Result<Vec<AudioAppSourceInfo>, MediaEngineError> {
        let sources = list_video_sources()?;
        let mut seen = std::collections::BTreeSet::new();
        let mut apps = Vec::new();
        for src in sources {
            if src.kind == ScreenSourceKind::Window
                && let Some(pid) = src.pid
                && seen.insert(pid)
            {
                apps.push(AudioAppSourceInfo {
                    id: format!("macos:app:{pid}"),
                    pid: Some(pid),
                    stream_id: None,
                    label: src.app_name.unwrap_or(src.title),
                });
            }
        }
        Ok(apps)
    }

    fn extract_video_frame(
        sample_buffer: &CMSampleBuffer,
        started_at: Instant,
    ) -> Option<CapturedVideoFrame> {
        // SAFETY: `sample_buffer` is a valid CMSampleBuffer reference from ScreenCaptureKit.
        let pixel_buf = unsafe { CMSampleBufferGetImageBuffer(sample_buffer as *const _) };
        if pixel_buf.is_null() {
            return None;
        }
        // SAFETY: `pixel_buf` is a non-null CVPixelBufferRef owned by `sample_buffer`.
        if unsafe { CVPixelBufferLockBaseAddress(pixel_buf, K_CVPIXEL_BUFFER_LOCK_READ_ONLY) } != 0
        {
            return None;
        }
        let _lock_guard = PixelBufferLockGuard(pixel_buf);

        // SAFETY: Base address is locked read-only until `_lock_guard` drops.
        let (width, height, bytes_per_row, base_ptr) = unsafe {
            (
                CVPixelBufferGetWidth(pixel_buf),
                CVPixelBufferGetHeight(pixel_buf),
                CVPixelBufferGetBytesPerRow(pixel_buf),
                CVPixelBufferGetBaseAddress(pixel_buf),
            )
        };
        if width == 0
            || height == 0
            || width > MAX_SC_DIM
            || height > MAX_SC_DIM
            || base_ptr.is_null()
        {
            return None;
        }
        let row_bytes = width.checked_mul(4)?;
        if bytes_per_row < row_bytes {
            return None;
        }
        let src_total = height.checked_mul(bytes_per_row)?;
        // SAFETY: `base_ptr` is valid for `height * bytes_per_row` bytes while locked.
        let src_bytes = unsafe { std::slice::from_raw_parts(base_ptr, src_total) };
        let mut rgba = Vec::new();
        if !super::convert_bgra_to_rgba_rows(src_bytes, bytes_per_row, width, height, &mut rgba) {
            return None;
        }

        let timestamp_us = i64::try_from(started_at.elapsed().as_micros()).unwrap_or(i64::MAX);
        Some(CapturedVideoFrame {
            width: u32::try_from(width).ok()?,
            height: u32::try_from(height).ok()?,
            rgba,
            timestamp_us,
        })
    }

    fn buffer_bytes<'a>(buf: &AudioBuffer, _guard: &'a CfReleaseGuard) -> Option<&'a [u8]> {
        let len = usize::try_from(buf.data_byte_size).ok()?;
        if len == 0 || buf.data.is_null() {
            return None;
        }
        // SAFETY: `buf.data` is valid for `len` bytes while the retained CMBlockBuffer is alive.
        Some(unsafe { std::slice::from_raw_parts(buf.data.cast::<u8>(), len) })
    }

    fn extract_audio_packets(
        sample_buffer: &CMSampleBuffer,
        audio_pipeline: &Mutex<MacOsAudioPipeline>,
    ) -> Vec<ScreenAudioPacket> {
        // SAFETY: `sample_buffer` is a valid CMSampleBuffer reference from ScreenCaptureKit.
        let fmt_desc = unsafe { CMSampleBufferGetFormatDescription(sample_buffer as *const _) };
        if fmt_desc.is_null() {
            return Vec::new();
        }
        // SAFETY: `fmt_desc` is a valid audio format description belonging to `sample_buffer`.
        let asbd_ptr = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(fmt_desc) };
        if asbd_ptr.is_null() {
            return Vec::new();
        }
        // SAFETY: `asbd_ptr` is non-null and valid for the lifetime of `fmt_desc`.
        let asbd = unsafe { *asbd_ptr };

        let Some(pcm_format) = classify_asbd_pcm_format(asbd.format_flags, asbd.bits_per_channel)
        else {
            return Vec::new();
        };
        if sanitize_sample_rate(asbd.sample_rate).is_none() {
            return Vec::new();
        }

        let mut size_needed: usize = 0;
        // SAFETY: Passing `buffer_list_out = null_mut()` and `buffer_list_size = 0` queries
        // the required `AudioBufferList` byte size without retaining a block buffer.
        let query_status = unsafe {
            CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
                sample_buffer as *const _,
                &mut size_needed,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
            )
        };
        let buffers_offset = std::mem::offset_of!(AudioBufferListHeader, buffers);
        if query_status != 0 {
            return Vec::new();
        }
        let Some(valid_size) = validate_audio_buffer_list_size(size_needed, buffers_offset) else {
            return Vec::new();
        };

        let block_size = std::mem::size_of::<Aligned16>();
        let mut storage = vec![Aligned16([0_u8; 16]); valid_size.div_ceil(block_size)];
        let allocated_bytes = storage.len() * block_size;
        let mut size_needed_actual: usize = 0;
        let mut block_buf: *const c_void = std::ptr::null();
        // SAFETY: `storage` is 16-byte aligned (>= align_of::<AudioBufferListHeader>()) and
        // provides `allocated_bytes >= valid_size` writable zeroed bytes.
        let status = unsafe {
            CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
                sample_buffer as *const _,
                &mut size_needed_actual,
                storage.as_mut_ptr().cast::<c_void>(),
                allocated_bytes,
                std::ptr::null(),
                std::ptr::null(),
                K_CMSAMPLE_BUFFER_FLAG_AUDIO_BUFFER_LIST_ASSURE_16_BYTE_ALIGNMENT,
                &mut block_buf,
            )
        };
        let block_guard = CfReleaseGuard(block_buf);
        if status != 0 {
            return Vec::new();
        }

        // SAFETY: `storage` is 16-byte aligned and `allocated_bytes >= buffers_offset >= 4`, so
        // reading `mNumberBuffers` (`u32` at offset 0) is aligned and in-bounds.
        let number_buffers = unsafe { *storage.as_ptr().cast::<u32>() };
        let Some(buffer_count) = validate_audio_buffer_list_count(
            number_buffers,
            buffers_offset,
            std::mem::size_of::<AudioBuffer>(),
            allocated_bytes,
        ) else {
            return Vec::new();
        };

        // SAFETY: `storage` is 16-byte aligned (>= align_of::<AudioBuffer>()), `buffers_offset` is
        // a multiple of `align_of::<AudioBuffer>()`, and
        // `buffers_offset + buffer_count * size_of::<AudioBuffer>() <= allocated_bytes`.
        let audio_buffers = unsafe {
            let ptr = storage
                .as_ptr()
                .cast::<u8>()
                .add(buffers_offset)
                .cast::<AudioBuffer>();
            std::slice::from_raw_parts(ptr, buffer_count)
        };

        let mut slices = Vec::with_capacity(audio_buffers.len());
        for buf in audio_buffers {
            if let Some(bytes) = buffer_bytes(buf, &block_guard) {
                slices.push(bytes);
            }
        }
        if slices.is_empty() {
            return Vec::new();
        }

        let is_non_interleaved = (asbd.format_flags & K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED) != 0;
        let channels = asbd.channels_per_frame as usize;
        let mut packets = Vec::new();
        if let Ok(mut pipeline) = audio_pipeline.lock() {
            pipeline.push_pcm_and_drain_packets(
                &slices,
                pcm_format,
                is_non_interleaved,
                channels,
                asbd.sample_rate,
                &mut packets,
            );
        }
        packets
    }

    struct SharedCaptureState {
        started_at: Instant,
        stopped: AtomicBool,
        stop_reason: Mutex<Option<String>>,
        audio_active: AtomicBool,
        audio_unavailable_reason: Mutex<Option<String>>,
        video_cond: Condvar,
        video_slot: Mutex<Option<CapturedVideoFrame>>,
        last_frame_width: AtomicU32,
        last_frame_height: AtomicU32,
        audio_tx: Mutex<Option<SyncSender<ScreenAudioPacket>>>,
        audio_pipeline: Mutex<MacOsAudioPipeline>,
    }

    struct OutputIvars {
        state: Arc<SharedCaptureState>,
        accept_video: bool,
        accept_audio: AtomicBool,
    }

    define_class!(
        // SAFETY:
        // - The superclass `NSObject` has no subclassing requirements.
        // - `RudisScStreamOutput` does not implement `Drop`.
        #[unsafe(super(NSObject))]
        #[ivars = OutputIvars]
        struct RudisScStreamOutput;

        unsafe impl NSObjectProtocol for RudisScStreamOutput {}

        unsafe impl SCStreamOutput for RudisScStreamOutput {
            #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
            fn stream_did_output_sample_buffer(
                &self,
                _stream: &SCStream,
                sample_buffer: &CMSampleBuffer,
                output_type: SCStreamOutputType,
            ) {
                self.handle_sample_buffer(sample_buffer, output_type);
            }
        }

        unsafe impl SCStreamDelegate for RudisScStreamOutput {
            #[unsafe(method(stream:didStopWithError:))]
            fn stream_did_stop_with_error(&self, _stream: &SCStream, error: &NSError) {
                self.handle_stream_stopped(error);
            }
        }
    );

    impl RudisScStreamOutput {
        fn new(
            state: Arc<SharedCaptureState>,
            accept_video: bool,
            accept_audio: bool,
        ) -> Retained<Self> {
            let this = Self::alloc().set_ivars(OutputIvars {
                state,
                accept_video,
                accept_audio: AtomicBool::new(accept_audio),
            });
            // SAFETY: `NSObject::init` is valid on a freshly allocated subclass instance.
            unsafe { msg_send![super(this), init] }
        }

        fn handle_sample_buffer(
            &self,
            sample_buffer: &CMSampleBuffer,
            output_type: SCStreamOutputType,
        ) {
            let ivars = self.ivars();
            if ivars.state.stopped.load(Ordering::Acquire) {
                return;
            }
            if output_type == SCStreamOutputType::Screen {
                if !ivars.accept_video {
                    return;
                }
                if let Some(frame) = extract_video_frame(sample_buffer, ivars.state.started_at) {
                    ivars
                        .state
                        .last_frame_width
                        .store(frame.width, Ordering::Release);
                    ivars
                        .state
                        .last_frame_height
                        .store(frame.height, Ordering::Release);
                    if let Ok(mut slot) = ivars.state.video_slot.lock() {
                        *slot = Some(frame);
                        drop(slot);
                        ivars.state.video_cond.notify_one();
                    }
                }
            } else if output_type == SCStreamOutputType::Audio {
                if !ivars.accept_audio.load(Ordering::Acquire)
                    || !ivars.state.audio_active.load(Ordering::Acquire)
                {
                    return;
                }
                let packets = extract_audio_packets(sample_buffer, &ivars.state.audio_pipeline);
                if !packets.is_empty()
                    && let Ok(guard) = ivars.state.audio_tx.lock()
                    && let Some(tx) = guard.as_ref()
                {
                    for pkt in packets {
                        let _ = tx.try_send(pkt);
                    }
                }
            }
        }

        fn handle_stream_stopped(&self, error: &NSError) {
            let ivars = self.ivars();
            let detail = error.localizedDescription().to_string();
            match super::classify_stream_stop(
                ivars.accept_video,
                ivars.accept_audio.load(Ordering::Acquire),
                &detail,
            ) {
                super::StreamStopEffect::StopVideo(reason) => {
                    if let Ok(mut guard) = ivars.state.stop_reason.lock()
                        && guard.is_none()
                    {
                        *guard = Some(reason);
                    }
                    ivars.state.stopped.store(true, Ordering::Release);
                    let _wake_lock = ivars.state.video_slot.lock();
                    ivars.state.video_cond.notify_all();
                }
                super::StreamStopEffect::DisableAudio(reason) => {
                    ivars.state.audio_active.store(false, Ordering::Release);
                    if let Ok(mut guard) = ivars.state.audio_unavailable_reason.lock() {
                        *guard = Some(reason);
                    }
                }
                super::StreamStopEffect::Ignore => {}
            }
        }
    }

    struct ActiveScStream {
        stream: Retained<SCStream>,
        output: Retained<RudisScStreamOutput>,
        queue: DispatchRetained<DispatchQueue>,
        audio_output_registered: bool,
    }

    fn stop_sc_stream(active: ActiveScStream) {
        active
            .output
            .ivars()
            .accept_audio
            .store(false, Ordering::Release);
        let _ = run_stream_completion(Duration::from_secs(2), "stopCapture", |block| {
            // SAFETY: `active.stream` and `block` are valid Objective-C objects.
            unsafe {
                active.stream.stopCaptureWithCompletionHandler(Some(block));
            }
        });
        drop(active);
    }

    fn find_target_display(
        content: &SCShareableContent,
        source_id: &str,
    ) -> Result<Retained<SCDisplay>, MediaEngineError> {
        let super::MacOsSourceId::Display(target_id) =
            super::parse_macos_source_id(source_id, ScreenSourceKind::Monitor)
                .map_err(MediaEngineError::InvalidArgument)?
        else {
            return Err(MediaEngineError::InvalidArgument(format!(
                "Некорректный идентификатор дисплея: {source_id}"
            )));
        };
        let displays = unsafe { content.displays() };
        let count = displays.count();
        if count == 0 {
            return Err(MediaEngineError::Unavailable(
                "Не найден доступный дисплей для захвата".to_string(),
            ));
        }
        for idx in 0..count {
            let display = displays.objectAtIndex(idx);
            if unsafe { display.displayID() } == target_id {
                return Ok(display);
            }
        }
        Err(MediaEngineError::Unavailable(format!(
            "Выбранный дисплей ({source_id}) не найден"
        )))
    }

    fn find_audio_anchor_display(
        content: &SCShareableContent,
        source_id: &str,
    ) -> Result<Retained<SCDisplay>, MediaEngineError> {
        if source_id.starts_with("macos:display:") {
            return find_target_display(content, source_id);
        }
        let displays = unsafe { content.displays() };
        if displays.count() == 0 {
            return Err(MediaEngineError::Unavailable(
                "Не найден доступный дисплей для захвата звука".to_string(),
            ));
        }
        Ok(displays.objectAtIndex(0))
    }

    fn find_target_window(
        content: &SCShareableContent,
        source_id: &str,
    ) -> Result<Retained<SCWindow>, MediaEngineError> {
        let super::MacOsSourceId::Window(target_id) =
            super::parse_macos_source_id(source_id, ScreenSourceKind::Window)
                .map_err(MediaEngineError::InvalidArgument)?
        else {
            return Err(MediaEngineError::InvalidArgument(format!(
                "Некорректный идентификатор окна: {source_id}"
            )));
        };
        let windows = unsafe { content.windows() };
        for idx in 0..windows.count() {
            let win = windows.objectAtIndex(idx);
            if unsafe { win.windowID() } == target_id {
                return Ok(win);
            }
        }
        Err(MediaEngineError::Unavailable(
            "Выбранное окно не найдено или было закрыто".to_string(),
        ))
    }

    fn collect_rudis_windows(content: &SCShareableContent) -> Retained<NSArray<SCWindow>> {
        let windows = unsafe { content.windows() };
        let mut own = Vec::new();
        for idx in 0..windows.count() {
            let win = windows.objectAtIndex(idx);
            let pid = unsafe { win.owningApplication() }.map(|app| unsafe { app.processID() });
            if pid
                .and_then(|p| u32::try_from(p).ok())
                .is_some_and(crate::screen_capture::is_excluded_rudis_pid)
            {
                own.push(win);
            }
        }
        NSArray::from_retained_slice(&own)
    }

    fn find_running_app(
        content: &SCShareableContent,
        target_pid: u32,
    ) -> Option<Retained<SCRunningApplication>> {
        let pid_i32 = i32::try_from(target_pid).ok()?;
        let apps = unsafe { content.applications() };
        for idx in 0..apps.count() {
            let app = apps.objectAtIndex(idx);
            if unsafe { app.processID() } == pid_i32 {
                return Some(app);
            }
        }
        None
    }

    fn build_content_filter(
        content: &SCShareableContent,
        filter_kind: ScStreamFilterKind,
        source_id: &str,
        is_audio_helper: bool,
    ) -> Result<(Retained<SCContentFilter>, (u32, u32)), MediaEngineError> {
        match filter_kind {
            ScStreamFilterKind::DesktopIndependentWindow => {
                let win = find_target_window(content, source_id)?;
                let frame = unsafe { win.frame() };
                let filter = unsafe {
                    SCContentFilter::initWithDesktopIndependentWindow(
                        SCContentFilter::alloc(),
                        &win,
                    )
                };
                let logical_w = frame.size.width.max(0.0).round() as u32;
                let logical_h = frame.size.height.max(0.0).round() as u32;
                let backing_scale = filter_backing_scale(&filter).unwrap_or_else(|| {
                    fallback_window_backing_scale(
                        content,
                        frame.origin.x,
                        frame.origin.y,
                        frame.size.width,
                        frame.size.height,
                    )
                });
                let size =
                    super::scale_logical_size_for_backing(logical_w, logical_h, backing_scale);
                Ok((filter, size))
            }
            ScStreamFilterKind::DisplayExcludingRudis => {
                let display = if is_audio_helper {
                    find_audio_anchor_display(content, source_id)?
                } else {
                    find_target_display(content, source_id)?
                };
                let excluded_windows = collect_rudis_windows(content);
                let filter = unsafe {
                    SCContentFilter::initWithDisplay_excludingWindows(
                        SCContentFilter::alloc(),
                        &display,
                        &excluded_windows,
                    )
                };
                let logical_w = u32::try_from(unsafe { display.width() }).unwrap_or(0);
                let logical_h = u32::try_from(unsafe { display.height() }).unwrap_or(0);
                let backing_scale = filter_backing_scale(&filter)
                    .unwrap_or_else(|| display_backing_scale(unsafe { display.displayID() }));
                let size =
                    super::scale_logical_size_for_backing(logical_w, logical_h, backing_scale);
                Ok((filter, size))
            }
            ScStreamFilterKind::DisplayIncludingApp { pid } => {
                let display = find_audio_anchor_display(content, source_id)?;
                let Some(app) = find_running_app(content, pid) else {
                    return Err(MediaEngineError::Unavailable(
                        "Не найдено запущенное приложение для захвата звука".to_string(),
                    ));
                };
                let apps = NSArray::from_retained_slice(&[app]);
                let empty_windows = NSArray::<SCWindow>::from_slice(&[]);
                let filter = unsafe {
                    SCContentFilter::initWithDisplay_includingApplications_exceptingWindows(
                        SCContentFilter::alloc(),
                        &display,
                        &apps,
                        &empty_windows,
                    )
                };
                Ok((filter, (2, 2)))
            }
        }
    }

    fn build_stream_configuration(
        spec: ScStreamSpec,
        source_size: (u32, u32),
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        audio_selectors_ok: bool,
    ) -> Retained<SCStreamConfiguration> {
        let (width, height, fps_val, shows_cursor) = if spec.minimal_video_2x2 {
            (2_usize, 2_usize, 1_i32, false)
        } else {
            let (max_w, max_h) = target_bounding_box(resolution);
            let (dst_w, dst_h) = if source_size.0 > 0 && source_size.1 > 0 {
                fit_even_dimensions(source_size.0, source_size.1, max_w, max_h)
                    .unwrap_or((max_w, max_h))
            } else {
                (max_w, max_h)
            };
            let fps_val = match fps {
                ScreenFrameRate::Fps30 => 30,
                ScreenFrameRate::Fps60 => 60,
            };
            (dst_w as usize, dst_h as usize, fps_val, true)
        };

        // SAFETY: `CMTimeMake` and `SCStreamConfiguration` setters configure a newly created
        // stream configuration. macOS 13+ audio selectors are guarded by `audio_selectors_ok`.
        unsafe {
            let cfg = SCStreamConfiguration::new();
            cfg.setWidth(width);
            cfg.setHeight(height);
            cfg.setMinimumFrameInterval(CMTimeMake(1, fps_val));
            cfg.setPixelFormat(BGRA_PIXEL_FORMAT);
            cfg.setShowsCursor(shows_cursor);
            if audio_selectors_ok {
                cfg.setCapturesAudio(spec.captures_audio);
                if spec.captures_audio {
                    cfg.setExcludesCurrentProcessAudio(spec.excludes_current_process_audio);
                    cfg.setSampleRate(TARGET_SAMPLE_RATE as NSInteger);
                    cfg.setChannelCount(2);
                }
            }
            cfg
        }
    }

    fn add_stream_output(
        stream: &SCStream,
        output: &RudisScStreamOutput,
        queue: &DispatchQueue,
        kind: SCStreamOutputType,
    ) -> Result<(), MediaEngineError> {
        let proto: &ProtocolObject<dyn SCStreamOutput> = ProtocolObject::from_ref(output);
        // SAFETY: `proto` implements `SCStreamOutput` and `queue` is a valid serial queue.
        unsafe { stream.addStreamOutput_type_sampleHandlerQueue_error(proto, kind, Some(queue)) }
            .map_err(|err| {
                classify_tcc_error(Some(err.code()), &err.localizedDescription().to_string())
            })
    }

    fn update_stream_config(
        stream: &SCStream,
        cfg: &SCStreamConfiguration,
    ) -> Result<(), MediaEngineError> {
        run_stream_completion(Duration::from_secs(5), "updateConfiguration", |block| {
            // SAFETY: `stream`, `cfg`, and `block` are valid Objective-C objects.
            unsafe {
                stream.updateConfiguration_completionHandler(cfg, Some(block));
            }
        })
    }

    fn start_sc_stream(
        filter: &SCContentFilter,
        cfg: &SCStreamConfiguration,
        state: Arc<SharedCaptureState>,
        accept_video: bool,
        accept_audio: bool,
        queue_label: &str,
    ) -> Result<ActiveScStream, MediaEngineError> {
        let output = RudisScStreamOutput::new(state, accept_video, accept_audio);
        let queue = DispatchQueue::new(queue_label, None);
        let delegate_proto: &ProtocolObject<dyn SCStreamDelegate> =
            ProtocolObject::from_ref(&*output);
        // SAFETY: `filter`, `cfg`, and `delegate_proto` are valid ScreenCaptureKit objects.
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(
                SCStream::alloc(),
                filter,
                cfg,
                Some(delegate_proto),
            )
        };
        if accept_video {
            add_stream_output(&stream, &output, &queue, SCStreamOutputType::Screen)?;
        }
        if accept_audio {
            add_stream_output(&stream, &output, &queue, SCStreamOutputType::Audio)?;
        }
        run_stream_completion(Duration::from_secs(5), "startCapture", |block| {
            // SAFETY: `stream` and `block` are valid Objective-C objects.
            unsafe {
                stream.startCaptureWithCompletionHandler(Some(block));
            }
        })?;
        Ok(ActiveScStream {
            stream,
            output,
            queue,
            audio_output_registered: accept_audio,
        })
    }

    fn start_helper_audio_stream(
        content: &SCShareableContent,
        spec: ScStreamSpec,
        source_id: &str,
        res: ScreenResolution,
        fps: ScreenFrameRate,
        selectors_ok: bool,
        state: &Arc<SharedCaptureState>,
    ) -> Option<ActiveScStream> {
        let result =
            build_content_filter(content, spec.filter, source_id, true).and_then(|(filter, _)| {
                let cfg = build_stream_configuration(spec, (2, 2), res, fps, selectors_ok);
                start_sc_stream(
                    &filter,
                    &cfg,
                    Arc::clone(state),
                    false,
                    true,
                    "com.rudis.screencapture.audio",
                )
            });
        match result {
            Ok(stream) => Some(stream),
            Err(err) => {
                // Privacy invariant: never fall back to System if Application target is missing.
                state.audio_active.store(false, Ordering::Release);
                if let Ok(mut guard) = state.audio_unavailable_reason.lock() {
                    *guard = Some(err.to_string());
                }
                None
            }
        }
    }

    /// Active macOS ScreenCaptureKit session holding 1 or 2 `SCStream` instances per `ScStreamTopology`.
    pub struct MacOsScreenCapture {
        source_id: String,
        source_size: (u32, u32),
        resolution: ScreenResolution,
        fps: ScreenFrameRate,
        audio_selectors_ok: bool,
        topology: ScStreamTopology,
        video_stream: Option<ActiveScStream>,
        audio_stream: Option<ActiveScStream>,
        audio_rx: Option<Receiver<ScreenAudioPacket>>,
        state: Arc<SharedCaptureState>,
    }

    // SAFETY: Retained SCStream handles are owned exclusively by `MacOsScreenCapture`
    // and torn down cleanly via `stopCaptureWithCompletionHandler:` in `stop()`/`Drop`.
    unsafe impl Send for MacOsScreenCapture {}

    impl MacOsScreenCapture {
        /// Open a ScreenCaptureKit session for `config` following the 6-cell topology matrix.
        pub fn open(config: &ScreenShareConfig) -> Result<Self, MediaEngineError> {
            // Validate source_id syntax before touching SCShareableContent so malformed IDs
            // deterministically return `InvalidArgument` even without TCC permission.
            super::parse_macos_source_id(&config.source_id, config.source_kind)
                .map_err(MediaEngineError::InvalidArgument)?;

            let ver = current_macos_version();
            let audio_selectors_ok = ver.supports_audio() && audio_selectors_available();
            let mut topology = plan_scstream_topology(
                config.source_kind,
                &config.audio_mode,
                ver,
                audio_selectors_ok,
            )
            .map_err(MediaEngineError::Unavailable)?;

            let content = fetch_shareable_content()?;
            let (video_filter, source_size) = build_content_filter(
                &content,
                topology.video_stream.filter,
                &config.source_id,
                false,
            )?;
            let video_cfg = build_stream_configuration(
                topology.video_stream,
                source_size,
                config.resolution,
                config.fps,
                audio_selectors_ok,
            );

            let (audio_tx, audio_rx) = sync_channel(AUDIO_CHANNEL_CAPACITY);
            let want_audio = topology.video_stream.captures_audio
                || topology
                    .audio_stream
                    .as_ref()
                    .is_some_and(|s| s.captures_audio);

            let state = Arc::new(SharedCaptureState {
                started_at: Instant::now(),
                stopped: AtomicBool::new(false),
                stop_reason: Mutex::new(None),
                audio_active: AtomicBool::new(want_audio),
                audio_unavailable_reason: Mutex::new(topology.audio_unavailable_reason.clone()),
                video_cond: Condvar::new(),
                video_slot: Mutex::new(None),
                last_frame_width: AtomicU32::new(0),
                last_frame_height: AtomicU32::new(0),
                audio_tx: Mutex::new(Some(audio_tx)),
                audio_pipeline: Mutex::new(MacOsAudioPipeline::new(TARGET_SAMPLE_RATE)),
            });

            // Register audio output on the video stream when Monitor+System uses 1-stream capture.
            // If embedded audio setup/start fails, degrade cleanly to video-only instead of aborting.
            let video_stream = if topology.video_stream.captures_audio {
                match start_sc_stream(
                    &video_filter,
                    &video_cfg,
                    Arc::clone(&state),
                    true,
                    true,
                    "com.rudis.screencapture.video",
                ) {
                    Ok(stream) => stream,
                    Err(audio_err) => {
                        tracing::warn!(
                            error = %audio_err,
                            "macOS embedded screen audio failed on start; falling back to video-only"
                        );
                        topology.video_stream.captures_audio = false;
                        state.audio_active.store(false, Ordering::Release);
                        if let Ok(mut guard) = state.audio_unavailable_reason.lock() {
                            *guard = Some(format!(
                                "Захват системного звука экрана недоступен: {audio_err}"
                            ));
                        }
                        let fallback_cfg = build_stream_configuration(
                            topology.video_stream,
                            source_size,
                            config.resolution,
                            config.fps,
                            audio_selectors_ok,
                        );
                        start_sc_stream(
                            &video_filter,
                            &fallback_cfg,
                            Arc::clone(&state),
                            true,
                            false,
                            "com.rudis.screencapture.video",
                        )?
                    }
                }
            } else {
                start_sc_stream(
                    &video_filter,
                    &video_cfg,
                    Arc::clone(&state),
                    true,
                    false,
                    "com.rudis.screencapture.video",
                )?
            };

            let audio_stream = topology.audio_stream.and_then(|audio_spec| {
                start_helper_audio_stream(
                    &content,
                    audio_spec,
                    &config.source_id,
                    config.resolution,
                    config.fps,
                    audio_selectors_ok,
                    &state,
                )
            });

            Ok(Self {
                source_id: config.source_id.clone(),
                source_size,
                resolution: config.resolution,
                fps: config.fps,
                audio_selectors_ok,
                topology,
                video_stream: Some(video_stream),
                audio_stream,
                audio_rx: Some(audio_rx),
                state,
            })
        }

        fn refresh_source_size(&mut self) {
            if let Ok(content) = fetch_shareable_content()
                && let Ok((_, size)) = build_content_filter(
                    &content,
                    self.topology.video_stream.filter,
                    &self.source_id,
                    false,
                )
                && size.0 > 0
                && size.1 > 0
            {
                self.source_size = size;
                return;
            }
            if self.source_size == (0, 0) {
                let fw = self.state.last_frame_width.load(Ordering::Acquire);
                let fh = self.state.last_frame_height.load(Ordering::Acquire);
                if fw > 0 && fh > 0 {
                    self.source_size = (fw, fh);
                }
            }
        }

        fn stop_reason(&self) -> String {
            self.state
                .stop_reason
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "macOS screen capture stopped".to_string())
        }
    }

    impl Drop for MacOsScreenCapture {
        fn drop(&mut self) {
            self.stop();
        }
    }

    impl ScreenCaptureSession for MacOsScreenCapture {
        fn source_id(&self) -> &str {
            &self.source_id
        }

        fn next_video_frame(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<CapturedVideoFrame>, ScreenCaptureError> {
            let Ok(mut guard) = self.state.video_slot.lock() else {
                return Err(ScreenCaptureError::Failed(
                    "macOS video slot mutex poisoned".to_string(),
                ));
            };
            if self.state.stopped.load(Ordering::Acquire) {
                return Err(ScreenCaptureError::SourceClosed(self.stop_reason()));
            }
            if let Some(frame) = guard.take() {
                return Ok(Some(frame));
            }
            let Ok((mut guard, _)) = self.state.video_cond.wait_timeout(guard, timeout) else {
                return Err(ScreenCaptureError::Failed(
                    "macOS video condvar wait failed".to_string(),
                ));
            };
            if self.state.stopped.load(Ordering::Acquire) {
                return Err(ScreenCaptureError::SourceClosed(self.stop_reason()));
            }
            Ok(guard.take())
        }

        fn next_audio_packet(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<ScreenAudioPacket>, ScreenCaptureError> {
            if self.state.stopped.load(Ordering::Acquire) {
                return Err(ScreenCaptureError::SourceClosed(self.stop_reason()));
            }
            if !self.state.audio_active.load(Ordering::Acquire) {
                if let Ok(guard) = self.state.audio_unavailable_reason.lock()
                    && let Some(reason) = guard.as_ref()
                {
                    return Err(ScreenCaptureError::AudioUnavailable(reason.clone()));
                }
                return Ok(None);
            }
            let Some(rx) = self.audio_rx.as_ref() else {
                return Ok(None);
            };
            match rx.recv_timeout(timeout) {
                Ok(pkt) => Ok(Some(pkt)),
                Err(RecvTimeoutError::Timeout) => Ok(None),
                Err(RecvTimeoutError::Disconnected) => Err(ScreenCaptureError::AudioUnavailable(
                    "Поток захвата звука экрана macOS закрыт".to_string(),
                )),
            }
        }

        fn is_audio_active(&self) -> bool {
            self.state.audio_active.load(Ordering::Acquire)
        }

        fn take_audio_unavailable_reason(&mut self) -> Option<String> {
            self.state.audio_unavailable_reason.lock().ok()?.take()
        }

        fn update_video_params(
            &mut self,
            resolution: ScreenResolution,
            fps: ScreenFrameRate,
            _content_type: ScreenContentType,
        ) -> Result<(), MediaEngineError> {
            self.resolution = resolution;
            self.fps = fps;
            self.refresh_source_size();
            let Some(video_stream) = self.video_stream.as_ref() else {
                return Ok(());
            };
            let cfg = build_stream_configuration(
                self.topology.video_stream,
                self.source_size,
                resolution,
                fps,
                self.audio_selectors_ok,
            );
            update_stream_config(&video_stream.stream, &cfg)
        }

        fn update_audio_mode(
            &mut self,
            audio_mode: ScreenAudioMode,
        ) -> Result<bool, MediaEngineError> {
            let ver = current_macos_version();
            let selectors_ok = ver.supports_audio() && audio_selectors_available();
            self.audio_selectors_ok = selectors_ok;
            let source_kind = match self.topology.video_stream.filter {
                ScStreamFilterKind::DesktopIndependentWindow => ScreenSourceKind::Window,
                _ => ScreenSourceKind::Monitor,
            };
            let mut next = plan_scstream_topology(source_kind, &audio_mode, ver, selectors_ok)
                .map_err(MediaEngineError::Unavailable)?;

            let prev_audio_active = self.state.audio_active.load(Ordering::Acquire);
            // Stop previous helper audio stream and drop the sender before reconfiguring so no stale samples leak.
            self.state.audio_active.store(false, Ordering::Release);
            if let Some(old_audio) = self.audio_stream.take() {
                stop_sc_stream(old_audio);
            }
            if let Ok(mut tx_slot) = self.state.audio_tx.lock() {
                *tx_slot = None;
            }
            if let Ok(mut pipeline) = self.state.audio_pipeline.lock() {
                pipeline.reset();
            }
            self.audio_rx = None;
            if let Ok(mut reason) = self.state.audio_unavailable_reason.lock() {
                *reason = next.audio_unavailable_reason.clone();
            }

            // Update video stream configuration if its embedded audio capture flag changed, or if
            // embedded audio is requested again after previously degrading/stopping to video-only.
            if (next.video_stream.captures_audio != self.topology.video_stream.captures_audio
                || (next.video_stream.captures_audio && !prev_audio_active))
                && self.video_stream.is_some()
            {
                self.refresh_source_size();
            }
            if (next.video_stream.captures_audio != self.topology.video_stream.captures_audio
                || (next.video_stream.captures_audio && !prev_audio_active))
                && let Some(video_stream) = self.video_stream.as_mut()
            {
                if !next.video_stream.captures_audio {
                    video_stream
                        .output
                        .ivars()
                        .accept_audio
                        .store(false, Ordering::Release);
                }
                if next.video_stream.captures_audio && !video_stream.audio_output_registered {
                    if let Err(err) = add_stream_output(
                        &video_stream.stream,
                        &video_stream.output,
                        &video_stream.queue,
                        SCStreamOutputType::Audio,
                    ) {
                        video_stream
                            .output
                            .ivars()
                            .accept_audio
                            .store(false, Ordering::Release);
                        self.topology.video_stream.captures_audio = false;
                        self.topology.audio_stream = None;
                        self.state.audio_active.store(false, Ordering::Release);
                        if let Ok(mut reason) = self.state.audio_unavailable_reason.lock() {
                            *reason =
                                Some(format!("Не удалось подключить аудиовыход экрана: {err}"));
                        }
                        return Err(err);
                    }
                    video_stream.audio_output_registered = true;
                }
                let cfg = build_stream_configuration(
                    next.video_stream,
                    self.source_size,
                    self.resolution,
                    self.fps,
                    selectors_ok,
                );
                if let Err(err) = update_stream_config(&video_stream.stream, &cfg) {
                    video_stream
                        .output
                        .ivars()
                        .accept_audio
                        .store(false, Ordering::Release);
                    self.topology.video_stream.captures_audio = false;
                    self.topology.audio_stream = None;
                    self.state.audio_active.store(false, Ordering::Release);
                    if let Ok(mut reason) = self.state.audio_unavailable_reason.lock() {
                        *reason = Some(format!(
                            "Не удалось обновить конфигурацию звука экрана: {err}"
                        ));
                    }
                    return Err(err);
                }
                self.topology.video_stream.captures_audio = next.video_stream.captures_audio;
                video_stream
                    .output
                    .ivars()
                    .accept_audio
                    .store(next.video_stream.captures_audio, Ordering::Release);
            }

            let (new_tx, new_rx) = sync_channel(AUDIO_CHANNEL_CAPACITY);
            if let Ok(mut tx_slot) = self.state.audio_tx.lock() {
                *tx_slot = Some(new_tx);
            }
            self.audio_rx = Some(new_rx);

            let mut active = next.video_stream.captures_audio;
            if let Some(audio_spec) = next.audio_stream {
                let content = match fetch_shareable_content() {
                    Ok(content) => content,
                    Err(err) => {
                        self.state.audio_active.store(false, Ordering::Release);
                        self.audio_rx = None;
                        if let Ok(mut tx_slot) = self.state.audio_tx.lock() {
                            *tx_slot = None;
                        }
                        self.topology.audio_stream = None;
                        if let Ok(mut reason) = self.state.audio_unavailable_reason.lock() {
                            *reason = Some(format!(
                                "Не удалось получить список источников для звука экрана: {err}"
                            ));
                        }
                        return Err(err);
                    }
                };
                self.audio_stream = start_helper_audio_stream(
                    &content,
                    audio_spec,
                    &self.source_id,
                    self.resolution,
                    self.fps,
                    selectors_ok,
                    &self.state,
                );
                active = self.audio_stream.is_some();
                if !active {
                    next.audio_stream = None;
                }
            }

            self.state.audio_active.store(active, Ordering::Release);
            self.topology = next;
            Ok(active)
        }

        fn stop(&mut self) {
            self.state.stopped.store(true, Ordering::Release);
            self.state.audio_active.store(false, Ordering::Release);
            if let Ok(mut tx_slot) = self.state.audio_tx.lock() {
                *tx_slot = None;
            }
            if let Some(stream) = self.audio_stream.take() {
                stop_sc_stream(stream);
            }
            if let Some(stream) = self.video_stream.take() {
                stop_sc_stream(stream);
            }
            self.audio_rx = None;
            let _wake_lock = self.state.video_slot.lock();
            self.state.video_cond.notify_all();
        }
    }

    #[cfg(test)]
    mod macos_tests {
        use std::time::{Duration, Instant};

        use rudis_core::traits::MediaEngineError;

        use super::{
            SC_STREAM_ERROR_USER_DECLINED, TCC_PERMISSION_ERROR, audio_selectors_available,
            classify_tcc_error, current_macos_version, list_video_sources,
        };

        #[test]
        fn macos_classify_tcc_error_recognizes_user_declined_code() {
            let err = classify_tcc_error(
                Some(SC_STREAM_ERROR_USER_DECLINED),
                "Пользователь отклонил запись экрана",
            );
            assert_eq!(
                err,
                MediaEngineError::Unavailable(TCC_PERMISSION_ERROR.to_string())
            );
            let other = classify_tcc_error(Some(-3802), "unexpected failure");
            assert!(matches!(other, MediaEngineError::OperationFailed(_)));
        }

        #[test]
        fn macos_version_and_audio_selectors_supported() {
            let ver = current_macos_version();
            assert!(ver.major >= 13, "expected macOS 13+, got {ver:?}");
            assert!(ver.supports_screencapturekit());
            assert!(ver.supports_audio());
            assert!(audio_selectors_available());
        }

        #[test]
        fn macos_list_video_sources_returns_valid_or_tcc_error_without_hang() {
            let started = Instant::now();
            let result = list_video_sources();
            let elapsed = started.elapsed();
            assert!(
                elapsed < Duration::from_secs(10),
                "list_video_sources took too long ({elapsed:?}), possible RcBlock hang"
            );
            let self_pid = std::process::id();
            match result {
                Ok(sources) => {
                    for src in &sources {
                        assert!(!src.id.is_empty(), "macOS source id must be non-empty");
                        assert!(
                            !src.title.is_empty(),
                            "macOS source title must be non-empty"
                        );
                        assert!(
                            src.width > 0 && src.height > 0,
                            "macOS source {} has invalid dimensions {}x{}",
                            src.id,
                            src.width,
                            src.height
                        );
                        assert_ne!(
                            src.pid,
                            Some(self_pid),
                            "macOS source {} must exclude self PID {}",
                            src.id,
                            self_pid
                        );
                    }
                }
                Err(MediaEngineError::Unavailable(msg))
                | Err(MediaEngineError::OperationFailed(msg)) => {
                    assert!(
                        !msg.trim().is_empty(),
                        "error message from list_video_sources must be non-empty"
                    );
                }
                Err(other) => {
                    panic!("expected Ok(sources), Unavailable, or OperationFailed, got {other:?}");
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
pub use imp::{MacOsScreenCapture, list_audio_app_sources, list_video_sources};

#[cfg(test)]
mod tests {
    use super::{StreamStopEffect, classify_stream_stop, convert_bgra_to_rgba_rows};

    #[test]
    fn delegate_stop_routes_video_and_helper_audio_correctly() {
        assert_eq!(
            classify_stream_stop(true, false, "User stopped sharing"),
            StreamStopEffect::StopVideo("User stopped sharing".to_string())
        );
        assert_eq!(
            classify_stream_stop(true, true, "   "),
            StreamStopEffect::StopVideo("macOS screen capture stopped".to_string())
        );
        assert_eq!(
            classify_stream_stop(false, true, "Audio target terminated"),
            StreamStopEffect::DisableAudio("Audio target terminated".to_string())
        );
        assert_eq!(
            classify_stream_stop(false, false, "Stale helper stop"),
            StreamStopEffect::Ignore
        );
    }

    #[test]
    fn convert_bgra_to_rgba_rows_handles_padded_stride_and_short_buffers() {
        // 2x2 BGRA with 4-byte non-zero padding per row (`src_stride = 12`, `row_bytes = 8`).
        let src = [
            10, 20, 30, 255, 40, 50, 60, 128, 0xEE, 0xEE, 0xEE, 0xEE, // row 0 + padding
            70, 80, 90, 64, 100, 110, 120, 0, 0xDD, 0xDD, 0xDD, 0xDD, // row 1 + padding
        ];
        let mut dst = vec![99_u8; 4];
        assert!(convert_bgra_to_rgba_rows(&src, 12, 2, 2, &mut dst));
        assert_eq!(
            dst,
            vec![
                30, 20, 10, 255, 60, 50, 40, 128, // row 0 RGBA
                90, 80, 70, 64, 120, 110, 100, 0, // row 1 RGBA
            ]
        );

        // Short, empty, zero-dimension, and invalid-stride inputs degrade without panicking.
        assert!(!convert_bgra_to_rgba_rows(&[], 8, 2, 2, &mut dst));
        assert!(dst.is_empty());
        assert!(!convert_bgra_to_rgba_rows(&src[..19], 12, 2, 2, &mut dst));
        assert!(dst.is_empty());
        assert!(!convert_bgra_to_rgba_rows(&src, 12, 0, 2, &mut dst));
        assert!(!convert_bgra_to_rgba_rows(&src, 12, 2, 0, &mut dst));
        assert!(!convert_bgra_to_rgba_rows(&src, 4, 2, 2, &mut dst));
    }

    #[test]
    fn parse_macos_source_id_validates_prefix_kind_and_positive_ids() {
        use rudis_core::traits::ScreenSourceKind;

        use super::{MacOsSourceId, parse_macos_source_id};

        assert_eq!(
            parse_macos_source_id("macos:display:1", ScreenSourceKind::Monitor),
            Ok(MacOsSourceId::Display(1))
        );
        assert_eq!(
            parse_macos_source_id("macos:window:42", ScreenSourceKind::Window),
            Ok(MacOsSourceId::Window(42))
        );

        let invalid_cases = [
            ("", ScreenSourceKind::Monitor),
            ("mac:display:1", ScreenSourceKind::Monitor),
            ("display:1", ScreenSourceKind::Monitor),
            ("macos:display:0", ScreenSourceKind::Monitor),
            ("macos:display:-1", ScreenSourceKind::Monitor),
            ("macos:display:abc", ScreenSourceKind::Monitor),
            ("macos:window:1", ScreenSourceKind::Monitor),
            ("", ScreenSourceKind::Window),
            ("window:1", ScreenSourceKind::Window),
            ("macos:window:0", ScreenSourceKind::Window),
            ("macos:window:-1", ScreenSourceKind::Window),
            ("macos:window:abc", ScreenSourceKind::Window),
            ("macos:display:1", ScreenSourceKind::Window),
        ];
        for (source_id, kind) in invalid_cases {
            assert!(
                parse_macos_source_id(source_id, kind).is_err(),
                "expected Err for macOS source_id '{source_id}' with kind {kind:?}"
            );
        }
    }

    #[test]
    fn scale_logical_size_for_backing_handles_retina_and_edge_cases() {
        use super::scale_logical_size_for_backing;

        // Standard 1x and Retina 2x / fractional backing scales.
        assert_eq!(scale_logical_size_for_backing(800, 600, 1.0), (800, 600));
        assert_eq!(scale_logical_size_for_backing(800, 600, 2.0), (1600, 1200));
        assert_eq!(scale_logical_size_for_backing(1001, 501, 1.5), (1502, 752));

        // Invalid scales (zero, negative, NaN, infinities) safely fall back to 1.0.
        assert_eq!(scale_logical_size_for_backing(800, 600, 0.0), (800, 600));
        assert_eq!(scale_logical_size_for_backing(800, 600, -2.0), (800, 600));
        assert_eq!(
            scale_logical_size_for_backing(800, 600, f64::NAN),
            (800, 600)
        );
        assert_eq!(
            scale_logical_size_for_backing(800, 600, f64::INFINITY),
            (800, 600)
        );
        assert_eq!(
            scale_logical_size_for_backing(800, 600, f64::NEG_INFINITY),
            (800, 600)
        );

        // Zero logical dimensions always return (0, 0).
        assert_eq!(scale_logical_size_for_backing(0, 600, 2.0), (0, 0));
        assert_eq!(scale_logical_size_for_backing(800, 0, 2.0), (0, 0));
        assert_eq!(scale_logical_size_for_backing(0, 0, 2.0), (0, 0));
    }
}
