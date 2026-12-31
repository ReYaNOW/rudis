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

    if matches!(audio_mode, ScreenAudioMode::None) {
        return Ok(ScStreamTopology {
            video_stream: base_video,
            audio_stream: None,
            audio_unavailable_reason: None,
        });
    }

    if !os_version.supports_audio() || !audio_selectors_supported {
        return Ok(ScStreamTopology {
            video_stream: base_video,
            audio_stream: None,
            audio_unavailable_reason: Some(
                "Захват звука экрана на macOS требует macOS 13.0 или новее".to_string(),
            ),
        });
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
        (ScreenSourceKind::Window, ScreenAudioMode::System) => Ok(ScStreamTopology {
            video_stream: base_video,
            audio_stream: Some(ScStreamSpec {
                filter: ScStreamFilterKind::DisplayExcludingRudis,
                captures_audio: true,
                excludes_current_process_audio: true,
                minimal_video_2x2: true,
            }),
            audio_unavailable_reason: None,
        }),
        (_, ScreenAudioMode::Application { pid, .. }) => {
            let Some(target_pid) = *pid else {
                // Privacy invariant: NEVER fall back to System when Application PID is missing.
                return Ok(ScStreamTopology {
                    video_stream: base_video,
                    audio_stream: None,
                    audio_unavailable_reason: Some(
                        "Не удалось определить процесс выбранного приложения для захвата звука"
                            .to_string(),
                    ),
                });
            };
            Ok(ScStreamTopology {
                video_stream: base_video,
                audio_stream: Some(ScStreamSpec {
                    filter: ScStreamFilterKind::DisplayIncludingApp { pid: target_pid },
                    captures_audio: true,
                    excludes_current_process_audio: true,
                    minimal_video_2x2: true,
                }),
                audio_unavailable_reason: None,
            })
        }
        (_, ScreenAudioMode::None) => Ok(ScStreamTopology {
            video_stream: base_video,
            audio_stream: None,
            audio_unavailable_reason: None,
        }),
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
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
        SCStreamConfiguration, SCStreamOutput, SCStreamOutputType, SCWindow,
    };
    use rudis_core::traits::{
        AudioAppSourceInfo, MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
        ScreenResolution, ScreenShareConfig, ScreenSourceInfo, ScreenSourceKind,
    };

    use super::{
        MacOsVersion, ScStreamFilterKind, ScStreamSpec, ScStreamTopology, plan_scstream_topology,
    };
    use crate::audio::{FRAME_SAMPLES_10MS, TARGET_SAMPLE_RATE};
    use crate::screen_capture::{
        CapturedVideoFrame, ScreenAudioPacket, ScreenCaptureError, ScreenCaptureSession,
        downmix_stereo_to_mono_i16, fit_even_dimensions, target_bounding_box,
    };

    const TCC_PERMISSION_ERROR: &str = "Нет разрешения на запись экрана (macOS Screen Recording). Откройте Системные настройки → Конфиденциальность и безопасность → Запись экрана и разрешите доступ Rudis.";
    const BGRA_PIXEL_FORMAT: u32 = 0x4247_5241; // kCVPixelFormatType_32BGRA ('BGRA')
    const K_CVPIXEL_BUFFER_LOCK_READ_ONLY: u64 = 1;
    const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
    const K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED: u32 = 1 << 5;
    const K_CMSAMPLE_BUFFER_FLAG_AUDIO_BUFFER_LIST_ASSURE_16_BYTE_ALIGNMENT: u32 = 1 << 0;
    const MAX_SC_DIM: usize = 16_384;
    const AUDIO_CHANNEL_CAPACITY: usize = 32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct AudioStreamBasicDescription {
        _sample_rate: f64,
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

    impl AudioBuffer {
        const fn empty() -> Self {
            Self {
                _number_channels: 0,
                data_byte_size: 0,
                data: std::ptr::null_mut(),
            }
        }
    }

    #[repr(C)]
    struct AudioBufferList2 {
        number_buffers: u32,
        buffers: [AudioBuffer; 2],
    }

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
            buffer_list_out: *mut AudioBufferList2,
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

    fn classify_tcc_error(err: &str) -> MediaEngineError {
        let lower = err.to_ascii_lowercase();
        if lower.contains("declined")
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

        let (tx, rx) = sync_channel::<Result<SendRetained<SCShareableContent>, String>>(1);
        let block = RcBlock::new(
            move |content: *mut SCShareableContent, error: *mut NSError| {
                if !error.is_null() {
                    // SAFETY: `error` is a valid NSError pointer passed by ScreenCaptureKit.
                    let desc = unsafe { (&*error).localizedDescription().to_string() };
                    let _ = tx.send(Err(desc));
                    return;
                }
                // SAFETY: `content` is a valid SCShareableContent pointer (or null) passed by ScreenCaptureKit.
                let Some(retained) = (unsafe { Retained::retain(content) }) else {
                    let _ = tx.send(Err("SCShareableContent returned nil".to_string()));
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
            Ok(Err(desc)) => Err(classify_tcc_error(&desc)),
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
        let (tx, rx) = sync_channel::<Result<(), String>>(1);
        let block = RcBlock::new(move |error: *mut NSError| {
            if !error.is_null() {
                // SAFETY: `error` is a valid NSError pointer passed by ScreenCaptureKit.
                let desc = unsafe { (&*error).localizedDescription().to_string() };
                let _ = tx.send(Err(desc));
            } else {
                let _ = tx.send(Ok(()));
            }
        });
        invoke(&block);
        match rx.recv_timeout(timeout) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(desc)) => Err(classify_tcc_error(&desc)),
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

        let self_pid = std::process::id() as i32;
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
            if pid == Some(self_pid) {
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

    fn f32_to_i16(sample: f32) -> i16 {
        if !sample.is_finite() {
            return 0;
        }
        (sample.clamp(-1.0, 1.0) * 32_767.0).round() as i16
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
        let total_bytes = row_bytes.checked_mul(height)?;
        let mut rgba = vec![0_u8; total_bytes];

        for y in 0..height {
            let src_offset = y.checked_mul(bytes_per_row)?;
            // SAFETY: `base_ptr` is valid for `height * bytes_per_row` bytes while locked.
            let src_row =
                unsafe { std::slice::from_raw_parts(base_ptr.add(src_offset), row_bytes) };
            let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
            for (src_px, dst_px) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                dst_px[0] = src_px[2];
                dst_px[1] = src_px[1];
                dst_px[2] = src_px[0];
                dst_px[3] = src_px[3];
            }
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

    fn extract_audio_mono_i16(sample_buffer: &CMSampleBuffer) -> Vec<i16> {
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

        let mut abl = AudioBufferList2 {
            number_buffers: 0,
            buffers: [AudioBuffer::empty(); 2],
        };
        let mut size_needed: usize = 0;
        let mut block_buf: *const c_void = std::ptr::null();
        // SAFETY: `abl` is large enough for up to 2 buffers (mono/stereo planar or interleaved).
        let status = unsafe {
            CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer(
                sample_buffer as *const _,
                &mut size_needed,
                &mut abl,
                std::mem::size_of::<AudioBufferList2>(),
                std::ptr::null(),
                std::ptr::null(),
                K_CMSAMPLE_BUFFER_FLAG_AUDIO_BUFFER_LIST_ASSURE_16_BYTE_ALIGNMENT,
                &mut block_buf,
            )
        };
        let block_guard = CfReleaseGuard(block_buf);
        if status != 0 || abl.number_buffers == 0 {
            return Vec::new();
        }

        let is_float =
            (asbd.format_flags & K_AUDIO_FORMAT_FLAG_IS_FLOAT) != 0 && asbd.bits_per_channel == 32;
        let is_i16 =
            (asbd.format_flags & K_AUDIO_FORMAT_FLAG_IS_FLOAT) == 0 && asbd.bits_per_channel == 16;
        let is_non_interleaved = (asbd.format_flags & K_AUDIO_FORMAT_FLAG_IS_NON_INTERLEAVED) != 0;
        let channels = (asbd.channels_per_frame as usize).max(1);

        if is_float && is_non_interleaved {
            if abl.number_buffers >= 2 {
                let (Some(left), Some(right)) = (
                    buffer_bytes(&abl.buffers[0], &block_guard),
                    buffer_bytes(&abl.buffers[1], &block_guard),
                ) else {
                    return Vec::new();
                };
                return left
                    .chunks_exact(4)
                    .zip(right.chunks_exact(4))
                    .map(|(lb, rb)| {
                        let l = f32::from_ne_bytes([lb[0], lb[1], lb[2], lb[3]]);
                        let r = f32::from_ne_bytes([rb[0], rb[1], rb[2], rb[3]]);
                        f32_to_i16(0.5 * (l + r))
                    })
                    .collect();
            }
            let Some(mono_bytes) = buffer_bytes(&abl.buffers[0], &block_guard) else {
                return Vec::new();
            };
            return mono_bytes
                .chunks_exact(4)
                .map(|b| f32_to_i16(f32::from_ne_bytes([b[0], b[1], b[2], b[3]])))
                .collect();
        }

        if is_float {
            let Some(bytes) = buffer_bytes(&abl.buffers[0], &block_guard) else {
                return Vec::new();
            };
            let floats: Vec<f32> = bytes
                .chunks_exact(4)
                .map(|b| f32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
                .collect();
            if channels == 1 {
                return floats.into_iter().map(f32_to_i16).collect();
            }
            return floats
                .chunks_exact(channels)
                .map(|frame| f32_to_i16(0.5 * (frame[0] + frame[1])))
                .collect();
        }

        if is_i16 && is_non_interleaved {
            if abl.number_buffers >= 2 {
                let (Some(left), Some(right)) = (
                    buffer_bytes(&abl.buffers[0], &block_guard),
                    buffer_bytes(&abl.buffers[1], &block_guard),
                ) else {
                    return Vec::new();
                };
                return left
                    .chunks_exact(2)
                    .zip(right.chunks_exact(2))
                    .map(|(lb, rb)| {
                        let l = i16::from_ne_bytes([lb[0], lb[1]]);
                        let r = i16::from_ne_bytes([rb[0], rb[1]]);
                        ((i32::from(l) + i32::from(r)) / 2) as i16
                    })
                    .collect();
            }
            let Some(mono_bytes) = buffer_bytes(&abl.buffers[0], &block_guard) else {
                return Vec::new();
            };
            return mono_bytes
                .chunks_exact(2)
                .map(|b| i16::from_ne_bytes([b[0], b[1]]))
                .collect();
        }

        if is_i16 {
            let Some(bytes) = buffer_bytes(&abl.buffers[0], &block_guard) else {
                return Vec::new();
            };
            let samples: Vec<i16> = bytes
                .chunks_exact(2)
                .map(|b| i16::from_ne_bytes([b[0], b[1]]))
                .collect();
            if channels == 1 {
                return samples;
            }
            if channels == 2 {
                let mut mono = Vec::with_capacity(samples.len() / 2);
                downmix_stereo_to_mono_i16(&samples, &mut mono);
                return mono;
            }
            return samples
                .chunks_exact(channels)
                .map(|frame| ((i32::from(frame[0]) + i32::from(frame[1])) / 2) as i16)
                .collect();
        }

        Vec::new()
    }

    struct SharedCaptureState {
        started_at: Instant,
        stopped: AtomicBool,
        audio_active: AtomicBool,
        audio_unavailable_reason: Mutex<Option<String>>,
        video_cond: Condvar,
        video_slot: Mutex<Option<CapturedVideoFrame>>,
        audio_tx: Mutex<Option<SyncSender<ScreenAudioPacket>>>,
        audio_accum: Mutex<Vec<i16>>,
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
                if let Some(frame) = extract_video_frame(sample_buffer, ivars.state.started_at)
                    && let Ok(mut slot) = ivars.state.video_slot.lock()
                {
                    *slot = Some(frame);
                    drop(slot);
                    ivars.state.video_cond.notify_one();
                }
            } else if output_type == SCStreamOutputType::Audio {
                if !ivars.accept_audio.load(Ordering::Acquire)
                    || !ivars.state.audio_active.load(Ordering::Acquire)
                {
                    return;
                }
                let mono = extract_audio_mono_i16(sample_buffer);
                if mono.is_empty() {
                    return;
                }
                let mut packets = Vec::new();
                if let Ok(mut accum) = ivars.state.audio_accum.lock() {
                    accum.extend_from_slice(&mono);
                    while accum.len() >= FRAME_SAMPLES_10MS {
                        let samples: Vec<i16> = accum.drain(..FRAME_SAMPLES_10MS).collect();
                        packets.push(ScreenAudioPacket {
                            samples,
                            sample_rate: TARGET_SAMPLE_RATE,
                        });
                    }
                }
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
    }

    struct ActiveScStream {
        stream: Retained<SCStream>,
        output: Retained<RudisScStreamOutput>,
        queue: DispatchRetained<DispatchQueue>,
        audio_output_registered: bool,
    }

    fn stop_sc_stream(active: ActiveScStream) {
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
        let displays = unsafe { content.displays() };
        let count = displays.count();
        if count == 0 {
            return Err(MediaEngineError::Unavailable(
                "Не найден доступный дисплей для захвата".to_string(),
            ));
        }
        if let Some(id_str) = source_id.strip_prefix("macos:display:")
            && let Ok(target_id) = id_str.parse::<u32>()
        {
            for idx in 0..count {
                let display = displays.objectAtIndex(idx);
                if unsafe { display.displayID() } == target_id {
                    return Ok(display);
                }
            }
            return Err(MediaEngineError::Unavailable(format!(
                "Выбранный дисплей ({source_id}) не найден"
            )));
        }
        Ok(displays.objectAtIndex(0))
    }

    fn find_target_window(
        content: &SCShareableContent,
        source_id: &str,
    ) -> Result<Retained<SCWindow>, MediaEngineError> {
        let target_id = source_id
            .strip_prefix("macos:window:")
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or_else(|| {
                MediaEngineError::Unavailable(format!(
                    "Некорректный идентификатор окна: {source_id}"
                ))
            })?;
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
        let self_pid = std::process::id() as i32;
        let windows = unsafe { content.windows() };
        let mut own = Vec::new();
        for idx in 0..windows.count() {
            let win = windows.objectAtIndex(idx);
            let pid = unsafe { win.owningApplication() }.map(|app| unsafe { app.processID() });
            if pid == Some(self_pid) {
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
    ) -> Result<(Retained<SCContentFilter>, (u32, u32)), MediaEngineError> {
        match filter_kind {
            ScStreamFilterKind::DesktopIndependentWindow => {
                let win = find_target_window(content, source_id)?;
                let frame = unsafe { win.frame() };
                let size = (
                    frame.size.width.max(0.0) as u32,
                    frame.size.height.max(0.0) as u32,
                );
                let filter = unsafe {
                    SCContentFilter::initWithDesktopIndependentWindow(
                        SCContentFilter::alloc(),
                        &win,
                    )
                };
                Ok((filter, size))
            }
            ScStreamFilterKind::DisplayExcludingRudis => {
                let display = find_target_display(content, source_id)?;
                let size = (
                    u32::try_from(unsafe { display.width() }).unwrap_or(0),
                    u32::try_from(unsafe { display.height() }).unwrap_or(0),
                );
                let excluded_windows = collect_rudis_windows(content);
                let filter = unsafe {
                    SCContentFilter::initWithDisplay_excludingWindows(
                        SCContentFilter::alloc(),
                        &display,
                        &excluded_windows,
                    )
                };
                Ok((filter, size))
            }
            ScStreamFilterKind::DisplayIncludingApp { pid } => {
                let display = find_target_display(content, source_id)?;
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
        // SAFETY: `filter` and `cfg` are valid ScreenCaptureKit objects.
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), filter, cfg, None)
        };

        let output_proto = ProtocolObject::from_ref(&*output);
        if accept_video {
            // SAFETY: `output_proto` implements `SCStreamOutput` and `queue` is a valid serial queue.
            unsafe {
                stream.addStreamOutput_type_sampleHandlerQueue_error(
                    output_proto,
                    SCStreamOutputType::Screen,
                    Some(&queue),
                )
            }
            .map_err(|err| classify_tcc_error(&err.localizedDescription().to_string()))?;
        }
        if accept_audio {
            // SAFETY: `output_proto` implements `SCStreamOutput` and `queue` is a valid serial queue.
            unsafe {
                stream.addStreamOutput_type_sampleHandlerQueue_error(
                    output_proto,
                    SCStreamOutputType::Audio,
                    Some(&queue),
                )
            }
            .map_err(|err| classify_tcc_error(&err.localizedDescription().to_string()))?;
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
            let ver = current_macos_version();
            let audio_selectors_ok = ver.supports_audio() && audio_selectors_available();
            let topology = plan_scstream_topology(
                config.source_kind,
                &config.audio_mode,
                ver,
                audio_selectors_ok,
            )
            .map_err(MediaEngineError::Unavailable)?;

            let content = fetch_shareable_content()?;
            let (video_filter, source_size) =
                build_content_filter(&content, topology.video_stream.filter, &config.source_id)?;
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
                audio_active: AtomicBool::new(want_audio),
                audio_unavailable_reason: Mutex::new(topology.audio_unavailable_reason.clone()),
                video_cond: Condvar::new(),
                video_slot: Mutex::new(None),
                audio_tx: Mutex::new(Some(audio_tx)),
                audio_accum: Mutex::new(Vec::with_capacity(FRAME_SAMPLES_10MS * 2)),
            });

            // Register audio output on the video stream when Monitor+System uses 1-stream capture,
            // or keep `accept_audio = true` on Monitor so `update_audio_mode` can toggle audio on.
            let video_accept_audio = topology.video_stream.captures_audio;
            let video_stream = start_sc_stream(
                &video_filter,
                &video_cfg,
                Arc::clone(&state),
                true,
                video_accept_audio,
                "com.rudis.screencapture.video",
            )?;

            let mut audio_stream = None;
            if let Some(audio_spec) = topology.audio_stream {
                let audio_filter_res =
                    build_content_filter(&content, audio_spec.filter, &config.source_id);
                match audio_filter_res {
                    Ok((audio_filter, _)) => {
                        let audio_cfg = build_stream_configuration(
                            audio_spec,
                            (2, 2),
                            config.resolution,
                            config.fps,
                            audio_selectors_ok,
                        );
                        match start_sc_stream(
                            &audio_filter,
                            &audio_cfg,
                            Arc::clone(&state),
                            false,
                            true,
                            "com.rudis.screencapture.audio",
                        ) {
                            Ok(stream) => {
                                audio_stream = Some(stream);
                            }
                            Err(err) => {
                                state.audio_active.store(false, Ordering::Release);
                                if let Ok(mut guard) = state.audio_unavailable_reason.lock() {
                                    *guard = Some(err.to_string());
                                }
                            }
                        }
                    }
                    Err(err) => {
                        // Privacy invariant: never fall back to System if Application target is missing.
                        state.audio_active.store(false, Ordering::Release);
                        if let Ok(mut guard) = state.audio_unavailable_reason.lock() {
                            *guard = Some(err.to_string());
                        }
                    }
                }
            }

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
            if self.state.stopped.load(Ordering::Acquire) {
                return Err(ScreenCaptureError::SourceClosed(
                    "macOS screen capture stopped".to_string(),
                ));
            }
            let Ok(mut guard) = self.state.video_slot.lock() else {
                return Err(ScreenCaptureError::Failed(
                    "macOS video slot mutex poisoned".to_string(),
                ));
            };
            if let Some(frame) = guard.take() {
                return Ok(Some(frame));
            }
            let Ok((mut guard, _)) = self.state.video_cond.wait_timeout(guard, timeout) else {
                return Err(ScreenCaptureError::Failed(
                    "macOS video condvar wait failed".to_string(),
                ));
            };
            if self.state.stopped.load(Ordering::Acquire) {
                return Err(ScreenCaptureError::SourceClosed(
                    "macOS screen capture stopped".to_string(),
                ));
            }
            Ok(guard.take())
        }

        fn next_audio_packet(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<ScreenAudioPacket>, ScreenCaptureError> {
            if self.state.stopped.load(Ordering::Acquire) {
                return Err(ScreenCaptureError::SourceClosed(
                    "macOS screen capture stopped".to_string(),
                ));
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
            run_stream_completion(Duration::from_secs(5), "updateConfiguration", |block| {
                // SAFETY: `video_stream.stream`, `cfg`, and `block` are valid Objective-C objects.
                unsafe {
                    video_stream
                        .stream
                        .updateConfiguration_completionHandler(&cfg, Some(block));
                }
            })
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
            let next = plan_scstream_topology(source_kind, &audio_mode, ver, selectors_ok)
                .map_err(MediaEngineError::Unavailable)?;

            // Stop previous helper audio stream and drop the sender before reconfiguring so no stale samples leak.
            self.state.audio_active.store(false, Ordering::Release);
            if let Some(old_audio) = self.audio_stream.take() {
                stop_sc_stream(old_audio);
            }
            if let Ok(mut tx_slot) = self.state.audio_tx.lock() {
                *tx_slot = None;
            }
            if let Ok(mut accum) = self.state.audio_accum.lock() {
                accum.clear();
            }
            self.audio_rx = None;
            if let Ok(mut reason) = self.state.audio_unavailable_reason.lock() {
                *reason = next.audio_unavailable_reason.clone();
            }

            // Update video stream configuration if its embedded audio capture flag changed.
            if next.video_stream.captures_audio != self.topology.video_stream.captures_audio
                && let Some(video_stream) = self.video_stream.as_mut()
            {
                video_stream
                    .output
                    .ivars()
                    .accept_audio
                    .store(next.video_stream.captures_audio, Ordering::Release);
                if next.video_stream.captures_audio && !video_stream.audio_output_registered {
                    let output_proto = ProtocolObject::from_ref(&*video_stream.output);
                    // SAFETY: Registering the existing `SCStreamOutput` for audio samples on the video stream.
                    unsafe {
                        video_stream
                            .stream
                            .addStreamOutput_type_sampleHandlerQueue_error(
                                output_proto,
                                SCStreamOutputType::Audio,
                                Some(&video_stream.queue),
                            )
                    }
                    .map_err(|err| classify_tcc_error(&err.localizedDescription().to_string()))?;
                    video_stream.audio_output_registered = true;
                }
                let cfg = build_stream_configuration(
                    next.video_stream,
                    self.source_size,
                    self.resolution,
                    self.fps,
                    selectors_ok,
                );
                run_stream_completion(Duration::from_secs(5), "updateConfiguration", |block| {
                    // SAFETY: `video_stream.stream`, `cfg`, and `block` are valid Objective-C objects.
                    unsafe {
                        video_stream
                            .stream
                            .updateConfiguration_completionHandler(&cfg, Some(block));
                    }
                })?;
            }

            let (new_tx, new_rx) = sync_channel(AUDIO_CHANNEL_CAPACITY);
            if let Ok(mut tx_slot) = self.state.audio_tx.lock() {
                *tx_slot = Some(new_tx);
            }
            if let Ok(mut accum) = self.state.audio_accum.lock() {
                accum.clear();
            }
            self.audio_rx = Some(new_rx);

            let mut active = next.video_stream.captures_audio;
            if let Some(audio_spec) = next.audio_stream {
                let content = fetch_shareable_content()?;
                match build_content_filter(&content, audio_spec.filter, &self.source_id) {
                    Ok((audio_filter, _)) => {
                        let audio_cfg = build_stream_configuration(
                            audio_spec,
                            (2, 2),
                            self.resolution,
                            self.fps,
                            selectors_ok,
                        );
                        match start_sc_stream(
                            &audio_filter,
                            &audio_cfg,
                            Arc::clone(&self.state),
                            false,
                            true,
                            "com.rudis.screencapture.audio",
                        ) {
                            Ok(stream) => {
                                self.audio_stream = Some(stream);
                                active = true;
                            }
                            Err(err) => {
                                active = false;
                                if let Ok(mut reason) = self.state.audio_unavailable_reason.lock() {
                                    *reason = Some(err.to_string());
                                }
                            }
                        }
                    }
                    Err(err) => {
                        active = false;
                        if let Ok(mut reason) = self.state.audio_unavailable_reason.lock() {
                            *reason = Some(err.to_string());
                        }
                    }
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
            self.state.video_cond.notify_all();
        }
    }
}

#[cfg(target_os = "macos")]
pub use imp::{MacOsScreenCapture, list_audio_app_sources, list_video_sources};
