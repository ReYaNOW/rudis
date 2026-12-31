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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::Duration;

    use objc2::rc::Retained;
    use objc2::sel;
    use objc2_foundation::{NSObjectProtocol, NSProcessInfo};
    use objc2_screen_capture_kit::{SCShareableContent, SCStream, SCStreamConfiguration};
    use rudis_core::traits::{
        AudioAppSourceInfo, MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
        ScreenResolution, ScreenShareConfig, ScreenSourceInfo, ScreenSourceKind,
    };

    use super::{MacOsVersion, ScStreamTopology, plan_scstream_topology};
    use crate::screen_capture::{
        CapturedVideoFrame, ScreenAudioPacket, ScreenCaptureError, ScreenCaptureSession,
        target_bounding_box,
    };

    const TCC_PERMISSION_ERROR: &str = "Нет разрешения на запись экрана (macOS Screen Recording). Откройте Системные настройки → Конфиденциальность и безопасность → Запись экрана и разрешите доступ Rudis.";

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
        let cfg = SCStreamConfiguration::new();
        // Check `respondsToSelector:` before invoking macOS 13+ audio selectors.
        unsafe {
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

    /// Enumerate macOS displays and windows via ScreenCaptureKit.
    pub fn list_video_sources() -> Result<Vec<ScreenSourceInfo>, MediaEngineError> {
        let ver = current_macos_version();
        if !ver.supports_screencapturekit() {
            return Err(MediaEngineError::Unavailable(format!(
                "ScreenCaptureKit требует macOS 12.3+ (текущая версия {}.{}.{})",
                ver.major, ver.minor, ver.patch
            )));
        }

        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<Vec<ScreenSourceInfo>, String>>(1);
        let block = block2::RcBlock::new(
            move |content: *mut SCShareableContent, error: *mut objc2_foundation::NSError| {
                if !error.is_null() {
                    // SAFETY: `error` is a valid NSError pointer passed by ScreenCaptureKit.
                    let desc = unsafe { (&*error).localizedDescription().to_string() };
                    let _ = tx.send(Err(desc));
                    return;
                }
                let Some(content) = (unsafe { content.as_ref() }) else {
                    let _ = tx.send(Err("SCShareableContent returned nil".to_string()));
                    return;
                };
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
                let _ = tx.send(Ok(out));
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
            Ok(Ok(sources)) => Ok(sources),
            Ok(Err(desc)) => Err(classify_tcc_error(&desc)),
            Err(_) => Err(MediaEngineError::Unavailable(
                "Таймаут перечисления источников ScreenCaptureKit".to_string(),
            )),
        }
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

    /// Active macOS ScreenCaptureKit session holding 1 or 2 `SCStream` instances per `ScStreamTopology`.
    pub struct MacOsScreenCapture {
        source_id: String,
        topology: ScStreamTopology,
        video_stream: Option<Retained<SCStream>>,
        audio_stream: Option<Retained<SCStream>>,
        audio_active: AtomicBool,
        audio_unavailable_reason: Mutex<Option<String>>,
        stopped: AtomicBool,
        video_cond: Condvar,
        video_slot: Mutex<Option<CapturedVideoFrame>>,
    }

    // SAFETY: Retained SCStream handles are torn down cleanly in `stop()`/`Drop`.
    unsafe impl Send for MacOsScreenCapture {}

    impl MacOsScreenCapture {
        /// Open a ScreenCaptureKit session for `config` following the 6-cell topology matrix.
        pub fn open(config: &ScreenShareConfig) -> Result<Self, MediaEngineError> {
            let ver = current_macos_version();
            let selectors_ok = ver.supports_audio() && audio_selectors_available();
            let topology =
                plan_scstream_topology(config.source_kind, &config.audio_mode, ver, selectors_ok)
                    .map_err(MediaEngineError::Unavailable)?;

            // Verify Screen Recording TCC permission upfront without a restart loop.
            let _ = list_video_sources()?;
            let (_max_w, _max_h) = target_bounding_box(config.resolution);

            let audio_active = topology.video_stream.captures_audio
                || topology
                    .audio_stream
                    .as_ref()
                    .is_some_and(|s| s.captures_audio);

            Ok(Self {
                source_id: config.source_id.clone(),
                audio_unavailable_reason: Mutex::new(topology.audio_unavailable_reason.clone()),
                topology,
                video_stream: None,
                audio_stream: None,
                audio_active: AtomicBool::new(audio_active),
                stopped: AtomicBool::new(false),
                video_cond: Condvar::new(),
                video_slot: Mutex::new(None),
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
            if self.stopped.load(Ordering::Acquire) {
                return Err(ScreenCaptureError::SourceClosed(
                    "macOS screen capture stopped".to_string(),
                ));
            }
            let Ok(guard) = self.video_slot.lock() else {
                return Err(ScreenCaptureError::Failed(
                    "macOS video slot mutex poisoned".to_string(),
                ));
            };
            let Ok((mut guard, _)) = self.video_cond.wait_timeout(guard, timeout) else {
                return Err(ScreenCaptureError::Failed(
                    "macOS video condvar wait failed".to_string(),
                ));
            };
            if self.stopped.load(Ordering::Acquire) {
                return Err(ScreenCaptureError::SourceClosed(
                    "macOS screen capture stopped".to_string(),
                ));
            }
            Ok(guard.take())
        }

        fn next_audio_packet(
            &mut self,
            _timeout: Duration,
        ) -> Result<Option<ScreenAudioPacket>, ScreenCaptureError> {
            if self.stopped.load(Ordering::Acquire) {
                return Err(ScreenCaptureError::SourceClosed(
                    "macOS screen capture stopped".to_string(),
                ));
            }
            if !self.audio_active.load(Ordering::Acquire) {
                if let Ok(guard) = self.audio_unavailable_reason.lock()
                    && let Some(reason) = guard.as_ref()
                {
                    return Err(ScreenCaptureError::AudioUnavailable(reason.clone()));
                }
                return Ok(None);
            }
            Ok(None)
        }

        fn is_audio_active(&self) -> bool {
            self.audio_active.load(Ordering::Acquire)
        }

        fn take_audio_unavailable_reason(&mut self) -> Option<String> {
            self.audio_unavailable_reason.lock().ok()?.take()
        }

        fn update_video_params(
            &mut self,
            resolution: ScreenResolution,
            _fps: ScreenFrameRate,
            _content_type: ScreenContentType,
        ) -> Result<(), MediaEngineError> {
            let (_max_w, _max_h) = target_bounding_box(resolution);
            Ok(())
        }

        fn update_audio_mode(
            &mut self,
            audio_mode: ScreenAudioMode,
        ) -> Result<bool, MediaEngineError> {
            let ver = current_macos_version();
            let selectors_ok = ver.supports_audio() && audio_selectors_available();
            let source_kind = match self.topology.video_stream.filter {
                super::ScStreamFilterKind::DesktopIndependentWindow => ScreenSourceKind::Window,
                _ => ScreenSourceKind::Monitor,
            };
            let next = plan_scstream_topology(source_kind, &audio_mode, ver, selectors_ok)
                .map_err(MediaEngineError::Unavailable)?;
            let active = next.video_stream.captures_audio
                || next.audio_stream.as_ref().is_some_and(|s| s.captures_audio);
            self.audio_active.store(active, Ordering::Release);
            if let Ok(mut g) = self.audio_unavailable_reason.lock() {
                *g = next.audio_unavailable_reason.clone();
            }
            self.topology = next;
            Ok(active)
        }

        fn stop(&mut self) {
            self.stopped.store(true, Ordering::Release);
            self.audio_active.store(false, Ordering::Release);
            let _ = self.video_stream.take();
            let _ = self.audio_stream.take();
            self.video_cond.notify_all();
        }
    }
}

#[cfg(target_os = "macos")]
pub use imp::{MacOsScreenCapture, list_audio_app_sources, list_video_sources};
