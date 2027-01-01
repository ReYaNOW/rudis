//! Linux Wayland screen capture backend (`ashpd` ScreenCast portal + `pipewire`).
//!
//! Pure capability selection helpers are compiled on all platforms so unit tests run
//! everywhere; the live D-Bus/PipeWire backend is gated behind `#[cfg(target_os = "linux")]`.

use rudis_core::traits::{ScreenFrameRate, ScreenSourceKind};

/// Cursor modes advertised by `org.freedesktop.portal.ScreenCast.AvailableCursorModes`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaylandCursorCapabilities {
    pub hidden: bool,
    pub embedded: bool,
    pub metadata: bool,
}

/// Selected cursor mode for `SelectSources`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaylandCursorMode {
    Hidden,
    Embedded,
    Metadata,
}

/// Source types advertised by `org.freedesktop.portal.ScreenCast.AvailableSourceTypes`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WaylandSourceCapabilities {
    pub monitor: bool,
    pub window: bool,
    pub virtual_display: bool,
}

/// Choose the best supported cursor mode for `SelectSources` without passing an unsupported
/// flag that would cause the portal to close the session.
///
/// Preference order: `Embedded` -> `Metadata` -> `Hidden` -> `None` (omit option).
#[must_use]
pub const fn select_wayland_cursor_mode(
    available: WaylandCursorCapabilities,
) -> Option<WaylandCursorMode> {
    if available.embedded {
        Some(WaylandCursorMode::Embedded)
    } else if available.metadata {
        Some(WaylandCursorMode::Metadata)
    } else if available.hidden {
        Some(WaylandCursorMode::Hidden)
    } else {
        None
    }
}

/// PipeWire `SPA_FORMAT_VIDEO_framerate` fraction `(num, denom)` for the requested frame rate.
#[must_use]
pub const fn wayland_framerate_for(fps: ScreenFrameRate) -> (u32, u32) {
    match fps {
        ScreenFrameRate::Fps30 => (30, 1),
        ScreenFrameRate::Fps60 => (60, 1),
    }
}

/// Filter requested source types against `AvailableSourceTypes` so `SelectSources` never
/// requests an unsupported bit.
#[must_use]
pub const fn select_wayland_source_types(
    available: WaylandSourceCapabilities,
    requested: ScreenSourceKind,
) -> WaylandSourceCapabilities {
    match requested {
        ScreenSourceKind::Monitor if available.monitor => WaylandSourceCapabilities {
            monitor: true,
            window: false,
            virtual_display: false,
        },
        ScreenSourceKind::Window if available.window => WaylandSourceCapabilities {
            monitor: false,
            window: true,
            virtual_display: false,
        },
        _ => WaylandSourceCapabilities {
            monitor: available.monitor,
            window: available.window,
            virtual_display: false,
        },
    }
}

/// Validated byte range inside a PipeWire `MemFd` file for safe `mmap` slicing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemFdSliceRange {
    /// Total bytes to map from offset 0 of the memfd (`map_offset + chunk_offset + chunk_size`).
    pub map_len: usize,
    /// Start offset of the chunk inside the mapping (`map_offset + chunk_offset`).
    pub start: usize,
    /// Exclusive end offset of the chunk inside the mapping (`== map_len`).
    pub end: usize,
}

/// Compute and validate the `mmap` length and slice range for a PipeWire `MemFd` plane.
///
/// Returns `None` if `chunk_size == 0`, any offset/size addition overflows, or the
/// backing file is shorter than the required end offset (`file_len < map_end`).
#[must_use]
pub fn validate_memfd_slice_range(
    map_offset: usize,
    chunk_offset: usize,
    chunk_size: usize,
    file_len: u64,
) -> Option<MemFdSliceRange> {
    if chunk_size == 0 {
        return None;
    }
    let start = map_offset.checked_add(chunk_offset)?;
    let end = start.checked_add(chunk_size)?;
    let end_u64 = u64::try_from(end).ok()?;
    if file_len < end_u64 {
        return None;
    }
    Some(MemFdSliceRange {
        map_len: end,
        start,
        end,
    })
}

#[cfg(target_os = "linux")]
mod imp {
    use std::fs::File;
    use std::os::fd::{BorrowedFd, OwnedFd};
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use ashpd::desktop::screencast::{
        CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
        StartCastOptions,
    };
    use ashpd::desktop::{CreateSessionOptions, PersistMode, ResponseError};
    use futures_util::StreamExt;
    use memmap2::MmapOptions;
    use pipewire as pw;
    use pw::properties::properties;
    use pw::spa;
    use pw::spa::buffer::DataType;
    use pw::spa::param::ParamType;
    use pw::spa::param::format::{MediaSubtype, MediaType};
    use pw::spa::param::format_utils;
    use pw::spa::param::video::{VideoFormat, VideoInfoRaw};
    use pw::spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
    use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle};
    use rudis_core::traits::{
        MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution,
        ScreenShareConfig, ScreenSourceInfo, ScreenSourceKind,
    };
    use tokio::sync::oneshot;

    use super::{
        WaylandCursorCapabilities, WaylandCursorMode, WaylandSourceCapabilities,
        select_wayland_cursor_mode, select_wayland_source_types, validate_memfd_slice_range,
        wayland_framerate_for,
    };
    use crate::screen_capture::{
        CapturedVideoFrame, LinuxScreenAudio, PORTAL_CANCELLED_ERR, ScreenAudioPacket,
        ScreenCaptureError, ScreenCaptureSession, scale_rgba_fit, target_bounding_box,
    };

    /// Stable synthetic-like source ID representing the interactive Wayland portal picker.
    pub const WAYLAND_PORTAL_SOURCE_ID: &str = "wayland:portal";

    /// Upper bound for non-interactive D-Bus setup calls before the user-facing `Start` picker.
    const PORTAL_DBUS_TIMEOUT: Duration = Duration::from_secs(10);

    /// Build a fresh per-session D-Bus connection and ScreenCast proxy.
    ///
    /// Avoids `Screencast::new()`, which caches a process-global `zbus::Connection` bound to the
    /// first ephemeral `current_thread` Tokio runtime and hangs on subsequent screen-share starts.
    pub(super) async fn connect_screencast_proxy() -> Result<Screencast, ashpd::Error> {
        let connection = ashpd::zbus::Connection::session().await?;
        Screencast::with_connection(connection).await
    }

    /// Enumerate Wayland screen-share sources (portal picker entry).
    pub fn list_video_sources() -> Result<Vec<ScreenSourceInfo>, MediaEngineError> {
        Ok(vec![ScreenSourceInfo {
            id: WAYLAND_PORTAL_SOURCE_ID.to_string(),
            kind: ScreenSourceKind::Portal,
            title: "Выбрать экран или окно (Wayland)".to_string(),
            app_name: None,
            pid: None,
            width: 0,
            height: 0,
            is_primary: true,
        }])
    }

    enum PwCommand {
        Quit,
    }

    struct VideoSlot {
        latest: Option<CapturedVideoFrame>,
        closed_reason: Option<String>,
    }

    pub(super) struct SharedVideoState {
        slot: Mutex<VideoSlot>,
        cond: Condvar,
        max_w: AtomicU32,
        max_h: AtomicU32,
        target_fps: AtomicU32,
        stopped: AtomicBool,
    }

    impl SharedVideoState {
        pub(super) fn new(max_w: u32, max_h: u32, fps: ScreenFrameRate) -> Self {
            let (fps_num, _) = wayland_framerate_for(fps);
            Self {
                slot: Mutex::new(VideoSlot {
                    latest: None,
                    closed_reason: None,
                }),
                cond: Condvar::new(),
                max_w: AtomicU32::new(max_w),
                max_h: AtomicU32::new(max_h),
                target_fps: AtomicU32::new(fps_num),
                stopped: AtomicBool::new(false),
            }
        }

        pub(super) fn set_video_params(&self, max_w: u32, max_h: u32, fps: ScreenFrameRate) {
            let (fps_num, _) = wayland_framerate_for(fps);
            self.max_w.store(max_w, Ordering::Release);
            self.max_h.store(max_h, Ordering::Release);
            self.target_fps.store(fps_num, Ordering::Release);
        }

        pub(super) fn target_fps(&self) -> u32 {
            self.target_fps.load(Ordering::Acquire)
        }

        fn push_frame(&self, frame: CapturedVideoFrame) {
            if let Ok(mut guard) = self.slot.lock() {
                guard.latest = Some(frame);
                self.cond.notify_one();
            }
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

    struct PortalSetupResult {
        pw_fd: OwnedFd,
        node_id: u32,
        pipewire_serial: Option<u64>,
        close_tx: oneshot::Sender<()>,
        portal_thread: JoinHandle<()>,
    }

    fn map_cursor_caps(flags: CursorMode) -> WaylandCursorCapabilities {
        WaylandCursorCapabilities {
            hidden: flags.contains(CursorMode::HIDDEN),
            embedded: flags.contains(CursorMode::EMBEDDED),
            metadata: flags.contains(CursorMode::METADATA),
        }
    }

    fn map_cursor_mode(mode: WaylandCursorMode) -> CursorMode {
        match mode {
            WaylandCursorMode::Hidden => CursorMode::HIDDEN,
            WaylandCursorMode::Embedded => CursorMode::EMBEDDED,
            WaylandCursorMode::Metadata => CursorMode::METADATA,
        }
    }

    fn map_source_caps(flags: SourceType) -> WaylandSourceCapabilities {
        WaylandSourceCapabilities {
            monitor: flags.contains(SourceType::MONITOR),
            window: flags.contains(SourceType::WINDOW),
            virtual_display: flags.contains(SourceType::VIRTUAL),
        }
    }

    fn caps_to_source_type(caps: WaylandSourceCapabilities) -> Option<SourceType> {
        let mut out = SourceType::empty();
        if caps.monitor {
            out |= SourceType::MONITOR;
        }
        if caps.window {
            out |= SourceType::WINDOW;
        }
        if caps.virtual_display {
            out |= SourceType::VIRTUAL;
        }
        if out.is_empty() { None } else { Some(out) }
    }

    fn start_portal_session(
        requested_kind: ScreenSourceKind,
        video_state: Arc<SharedVideoState>,
        pw_quit_tx: Arc<Mutex<Option<pw::channel::Sender<PwCommand>>>>,
    ) -> Result<PortalSetupResult, MediaEngineError> {
        let (init_tx, init_rx) = std::sync::mpsc::sync_channel::<
            Result<(OwnedFd, u32, Option<u64>, oneshot::Sender<()>), MediaEngineError>,
        >(1);

        let portal_thread = thread::Builder::new()
            .name("rudis-wayland-portal".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = init_tx.send(Err(MediaEngineError::OperationFailed(format!(
                            "failed to create Wayland portal runtime: {err}"
                        ))));
                        return;
                    }
                };

                rt.block_on(async move {
                    let proxy = match tokio::time::timeout(
                        PORTAL_DBUS_TIMEOUT,
                        connect_screencast_proxy(),
                    )
                    .await
                    {
                        Ok(Ok(p)) => p,
                        Ok(Err(err)) => {
                            tracing::warn!(error = %err, "Wayland ScreenCast portal unavailable");
                            let _ = init_tx.send(Err(MediaEngineError::Unavailable(format!(
                                "Wayland ScreenCast portal unavailable: {err}"
                            ))));
                            return;
                        }
                        Err(_) => {
                            tracing::warn!(
                                timeout_secs = PORTAL_DBUS_TIMEOUT.as_secs(),
                                "Wayland ScreenCast portal connection timed out"
                            );
                            let _ = init_tx.send(Err(MediaEngineError::Unavailable(
                                "Wayland ScreenCast portal connection timed out".to_string(),
                            )));
                            return;
                        }
                    };

                    // Query supported source types and cursor modes BEFORE select_sources so we
                    // never pass unsupported flags that cause the portal to close the session.
                    let avail_sources = match tokio::time::timeout(
                        PORTAL_DBUS_TIMEOUT,
                        proxy.available_source_types(),
                    )
                    .await
                    {
                        Ok(Ok(flags)) => map_source_caps(flags),
                        Ok(Err(_)) => WaylandSourceCapabilities {
                            monitor: true,
                            window: true,
                            virtual_display: false,
                        },
                        Err(_) => {
                            tracing::warn!(
                                timeout_secs = PORTAL_DBUS_TIMEOUT.as_secs(),
                                "Wayland ScreenCast AvailableSourceTypes timed out"
                            );
                            WaylandSourceCapabilities {
                                monitor: true,
                                window: true,
                                virtual_display: false,
                            }
                        }
                    };
                    let avail_cursors = match tokio::time::timeout(
                        PORTAL_DBUS_TIMEOUT,
                        proxy.available_cursor_modes(),
                    )
                    .await
                    {
                        Ok(Ok(flags)) => map_cursor_caps(flags),
                        Ok(Err(_)) => WaylandCursorCapabilities::default(),
                        Err(_) => {
                            tracing::warn!(
                                timeout_secs = PORTAL_DBUS_TIMEOUT.as_secs(),
                                "Wayland ScreenCast AvailableCursorModes timed out"
                            );
                            WaylandCursorCapabilities::default()
                        }
                    };

                    let session = match tokio::time::timeout(
                        PORTAL_DBUS_TIMEOUT,
                        proxy.create_session(CreateSessionOptions::default()),
                    )
                    .await
                    {
                        Ok(Ok(s)) => s,
                        Ok(Err(err)) => {
                            tracing::warn!(error = %err, "Wayland ScreenCast CreateSession failed");
                            let _ = init_tx.send(Err(MediaEngineError::OperationFailed(format!(
                                "ScreenCast CreateSession failed: {err}"
                            ))));
                            return;
                        }
                        Err(_) => {
                            tracing::warn!(
                                timeout_secs = PORTAL_DBUS_TIMEOUT.as_secs(),
                                "Wayland ScreenCast CreateSession timed out"
                            );
                            let _ = init_tx.send(Err(MediaEngineError::OperationFailed(
                                "ScreenCast CreateSession timed out".to_string(),
                            )));
                            return;
                        }
                    };
                    tracing::info!(
                        ?avail_sources,
                        ?avail_cursors,
                        "Wayland ScreenCast portal session created"
                    );

                    let closed_stream =
                        tokio::time::timeout(PORTAL_DBUS_TIMEOUT, session.receive_closed())
                            .await
                            .ok()
                            .and_then(Result::ok);

                    let mut select_opts = SelectSourcesOptions::default()
                        .set_multiple(false)
                        .set_persist_mode(PersistMode::DoNot);

                    let chosen_sources = select_wayland_source_types(avail_sources, requested_kind);
                    if let Some(src_flags) = caps_to_source_type(chosen_sources) {
                        select_opts = select_opts.set_sources(src_flags);
                    }
                    if let Some(cursor_mode) = select_wayland_cursor_mode(avail_cursors) {
                        select_opts = select_opts.set_cursor_mode(map_cursor_mode(cursor_mode));
                    }

                    let select_res = match tokio::time::timeout(
                        PORTAL_DBUS_TIMEOUT,
                        proxy.select_sources(&session, select_opts),
                    )
                    .await
                    {
                        Ok(Ok(req)) => req.response(),
                        Ok(Err(err)) => Err(err),
                        Err(_) => {
                            let _ =
                                tokio::time::timeout(Duration::from_secs(2), session.close()).await;
                            tracing::warn!(
                                timeout_secs = PORTAL_DBUS_TIMEOUT.as_secs(),
                                "Wayland ScreenCast SelectSources timed out"
                            );
                            let _ = init_tx.send(Err(MediaEngineError::OperationFailed(
                                "ScreenCast SelectSources timed out".to_string(),
                            )));
                            return;
                        }
                    };
                    if let Err(err) = select_res {
                        let _ = session.close().await;
                        let mapped = match err {
                            ashpd::Error::Response(ResponseError::Cancelled) => {
                                tracing::info!(
                                    "Wayland ScreenCast SelectSources cancelled by user"
                                );
                                MediaEngineError::OperationFailed(PORTAL_CANCELLED_ERR.to_string())
                            }
                            other => {
                                tracing::warn!(
                                    error = %other,
                                    "Wayland ScreenCast SelectSources failed"
                                );
                                MediaEngineError::OperationFailed(format!(
                                    "ScreenCast SelectSources failed: {other}"
                                ))
                            }
                        };
                        let _ = init_tx.send(Err(mapped));
                        return;
                    }

                    let start_res = match proxy
                        .start(&session, None, StartCastOptions::default())
                        .await
                    {
                        Ok(req) => req.response(),
                        Err(err) => Err(err),
                    };
                    let streams = match start_res {
                        Ok(s) => s,
                        Err(ashpd::Error::Response(ResponseError::Cancelled)) => {
                            tracing::info!("Wayland ScreenCast Start cancelled by user");
                            let _ = session.close().await;
                            let _ = init_tx.send(Err(MediaEngineError::OperationFailed(
                                PORTAL_CANCELLED_ERR.to_string(),
                            )));
                            return;
                        }
                        Err(err) => {
                            tracing::warn!(error = %err, "Wayland ScreenCast Start failed");
                            let _ = session.close().await;
                            let _ = init_tx.send(Err(MediaEngineError::OperationFailed(format!(
                                "ScreenCast Start failed: {err}"
                            ))));
                            return;
                        }
                    };

                    let Some(first_stream) = streams.streams().first() else {
                        tracing::warn!("Wayland ScreenCast portal returned no PipeWire streams");
                        let _ = session.close().await;
                        let _ = init_tx.send(Err(MediaEngineError::OperationFailed(
                            "ScreenCast portal returned no PipeWire streams".to_string(),
                        )));
                        return;
                    };
                    let node_id = first_stream.pipe_wire_node_id();
                    let pipewire_serial = first_stream.pipewire_serial();

                    let pw_fd = match proxy
                        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
                        .await
                    {
                        Ok(fd) => fd,
                        Err(err) => {
                            tracing::warn!(error = %err, "Wayland OpenPipeWireRemote failed");
                            let _ = session.close().await;
                            let _ = init_tx.send(Err(MediaEngineError::OperationFailed(format!(
                                "OpenPipeWireRemote failed: {err}"
                            ))));
                            return;
                        }
                    };
                    tracing::info!(
                        node_id,
                        pipewire_serial = ?pipewire_serial,
                        "Wayland ScreenCast portal opened PipeWire remote"
                    );

                    let (close_tx, close_rx) = oneshot::channel::<()>();
                    if init_tx
                        .send(Ok((pw_fd, node_id, pipewire_serial, close_tx)))
                        .is_err()
                    {
                        let _ = session.close().await;
                        return;
                    }

                    // Keep the portal `Session` alive until either the user stops sharing or
                    // the compositor emits the `Closed` signal.
                    if let Some(mut closed_stream) = closed_stream {
                        tokio::select! {
                            _ = close_rx => {}
                            _ = closed_stream.next() => {
                                tracing::info!("Wayland ScreenCast portal session closed by compositor");
                                video_state.mark_closed("Демонстрация экрана остановлена порталом".to_string());
                                if let Ok(guard) = pw_quit_tx.lock()
                                    && let Some(tx) = guard.as_ref()
                                {
                                    let _ = tx.send(PwCommand::Quit);
                                }
                            }
                        }
                    } else {
                        let _ = close_rx.await;
                    }

                    let _ = session.close().await;
                });
            })
            .map_err(|err| {
                MediaEngineError::OperationFailed(format!(
                    "failed to spawn Wayland portal thread: {err}"
                ))
            })?;

        let (pw_fd, node_id, pipewire_serial, close_tx) = init_rx.recv().map_err(|_| {
            MediaEngineError::OperationFailed(
                "Wayland portal thread terminated before setup completed".to_string(),
            )
        })??;

        Ok(PortalSetupResult {
            pw_fd,
            node_id,
            pipewire_serial,
            close_tx,
            portal_thread,
        })
    }

    fn build_enum_format_pod(fps: ScreenFrameRate) -> Option<Vec<u8>> {
        let (fps_num, fps_denom) = wayland_framerate_for(fps);
        let obj = Object {
            type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
            id: ParamType::EnumFormat.as_raw(),
            properties: vec![
                Property {
                    key: spa::sys::SPA_FORMAT_mediaType,
                    flags: PropertyFlags::empty(),
                    value: Value::Id(Id(MediaType::Video.as_raw())),
                },
                Property {
                    key: spa::sys::SPA_FORMAT_mediaSubtype,
                    flags: PropertyFlags::empty(),
                    value: Value::Id(Id(MediaSubtype::Raw.as_raw())),
                },
                Property {
                    key: spa::sys::SPA_FORMAT_VIDEO_format,
                    flags: PropertyFlags::empty(),
                    value: Value::Choice(ChoiceValue::Id(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Enum {
                            default: Id(VideoFormat::BGRx.as_raw()),
                            alternatives: vec![
                                Id(VideoFormat::BGRx.as_raw()),
                                Id(VideoFormat::BGRA.as_raw()),
                                Id(VideoFormat::RGBx.as_raw()),
                                Id(VideoFormat::RGBA.as_raw()),
                            ],
                        },
                    ))),
                },
                Property {
                    key: spa::sys::SPA_FORMAT_VIDEO_size,
                    flags: PropertyFlags::empty(),
                    value: Value::Choice(ChoiceValue::Rectangle(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Range {
                            default: Rectangle {
                                width: 1280,
                                height: 720,
                            },
                            min: Rectangle {
                                width: 1,
                                height: 1,
                            },
                            max: Rectangle {
                                width: 16_384,
                                height: 16_384,
                            },
                        },
                    ))),
                },
                Property {
                    key: spa::sys::SPA_FORMAT_VIDEO_framerate,
                    flags: PropertyFlags::empty(),
                    value: Value::Choice(ChoiceValue::Fraction(Choice(
                        ChoiceFlags::empty(),
                        ChoiceEnum::Range {
                            default: Fraction {
                                num: fps_num,
                                denom: fps_denom,
                            },
                            min: Fraction { num: 0, denom: 1 },
                            max: Fraction {
                                num: fps_num.max(60),
                                denom: fps_denom,
                            },
                        },
                    ))),
                },
            ],
        };

        spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &Value::Object(obj),
        )
        .ok()
        .map(|(cursor, _)| cursor.into_inner())
    }

    fn build_buffers_param_pod() -> Option<Vec<u8>> {
        let data_types_mask =
            (1_i32 << DataType::MemFd.as_raw()) | (1_i32 << DataType::MemPtr.as_raw());
        let obj = Object {
            type_: spa::utils::SpaTypes::ObjectParamBuffers.as_raw(),
            id: ParamType::Buffers.as_raw(),
            properties: vec![Property {
                key: spa::sys::SPA_PARAM_BUFFERS_dataType,
                flags: PropertyFlags::empty(),
                value: Value::Int(data_types_mask),
            }],
        };

        spa::pod::serialize::PodSerializer::serialize(
            std::io::Cursor::new(Vec::new()),
            &Value::Object(obj),
        )
        .ok()
        .map(|(cursor, _)| cursor.into_inner())
    }

    fn convert_video_bytes_to_rgba(
        src: &[u8],
        width: u32,
        height: u32,
        stride: usize,
        format: VideoFormat,
        out: &mut Vec<u8>,
    ) -> bool {
        let w = width as usize;
        let h = height as usize;
        let row_bytes = match w.checked_mul(4) {
            Some(v) if v > 0 => v,
            _ => return false,
        };
        let effective_stride = if stride >= row_bytes {
            stride
        } else {
            row_bytes
        };
        let needed = match effective_stride.checked_mul(h) {
            Some(v) => v,
            None => return false,
        };
        if src.len() < needed {
            return false;
        }

        let Some(out_len) = row_bytes.checked_mul(h) else {
            return false;
        };
        out.resize(out_len, 255);

        let is_bgr = matches!(format, VideoFormat::BGRA | VideoFormat::BGRx);
        let force_opaque = matches!(format, VideoFormat::BGRx | VideoFormat::RGBx);

        for row in 0..h {
            let src_row = &src[row * effective_stride..row * effective_stride + row_bytes];
            let dst_row = &mut out[row * row_bytes..(row + 1) * row_bytes];
            if !is_bgr && !force_opaque {
                dst_row.copy_from_slice(src_row);
            } else {
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0)
                {
                    if is_bgr {
                        d[0] = s[2];
                        d[1] = s[1];
                        d[2] = s[0];
                    } else {
                        d[0] = s[0];
                        d[1] = s[1];
                        d[2] = s[2];
                    }
                    d[3] = if force_opaque { 255 } else { s[3] };
                }
            }
        }
        true
    }

    struct StreamProcessState {
        format: VideoInfoRaw,
        has_format: bool,
        rgba_scratch: Vec<u8>,
        scaled_scratch: Vec<u8>,
        started_at: Instant,
    }

    fn spawn_pipewire_thread(
        pw_fd: OwnedFd,
        node_id: u32,
        pipewire_serial: Option<u64>,
        initial_fps: ScreenFrameRate,
        video_state: Arc<SharedVideoState>,
        pw_quit_tx_slot: Arc<Mutex<Option<pw::channel::Sender<PwCommand>>>>,
    ) -> Result<JoinHandle<()>, MediaEngineError> {
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), MediaEngineError>>(1);

        let handle = thread::Builder::new()
            .name("rudis-wayland-pipewire".to_string())
            .spawn(move || {
                tracing::info!(
                    node_id,
                    pipewire_serial = ?pipewire_serial,
                    "initializing PipeWire capture thread"
                );
                pw::init();

                let mainloop = match pw::main_loop::MainLoopBox::new(None) {
                    Ok(ml) => ml,
                    Err(err) => {
                        tracing::warn!(error = %err, "PipeWire MainLoopBox::new failed");
                        let _ = ready_tx.send(Err(MediaEngineError::OperationFailed(format!(
                            "PipeWire MainLoopBox::new failed: {err}"
                        ))));
                        return;
                    }
                };
                let context = match pw::context::ContextBox::new(mainloop.loop_(), None) {
                    Ok(ctx) => ctx,
                    Err(err) => {
                        tracing::warn!(error = %err, "PipeWire ContextBox::new failed");
                        let _ = ready_tx.send(Err(MediaEngineError::OperationFailed(format!(
                            "PipeWire ContextBox::new failed: {err}"
                        ))));
                        return;
                    }
                };
                let core = match context.connect_fd(pw_fd, None) {
                    Ok(core) => core,
                    Err(err) => {
                        tracing::warn!(error = %err, "PipeWire Context::connect_fd failed");
                        let _ = ready_tx.send(Err(MediaEngineError::OperationFailed(format!(
                            "PipeWire Context::connect_fd failed: {err}"
                        ))));
                        return;
                    }
                };

                let mut props = properties! {
                    *pw::keys::MEDIA_TYPE => "Video",
                    *pw::keys::MEDIA_CATEGORY => "Capture",
                    *pw::keys::MEDIA_ROLE => "Screen",
                };
                // Portal v6 provides a stable 64-bit `pipewire-serial`; bind via `target.object`.
                if let Some(serial) = pipewire_serial {
                    props.insert("target.object", serial.to_string());
                }

                let stream = match pw::stream::StreamBox::new(&core, "rudis-screen-capture", props)
                {
                    Ok(s) => s,
                    Err(err) => {
                        tracing::warn!(error = %err, "PipeWire StreamBox::new failed");
                        let _ = ready_tx.send(Err(MediaEngineError::OperationFailed(format!(
                            "PipeWire StreamBox::new failed: {err}"
                        ))));
                        return;
                    }
                };

                let (cmd_tx, cmd_rx) = pw::channel::channel::<PwCommand>();

                let _cmd_attached = cmd_rx.attach(mainloop.loop_(), {
                    let ml_ptr = mainloop.as_raw_ptr();
                    move |cmd| match cmd {
                        PwCommand::Quit => {
                            // SAFETY: `ml_ptr` is owned by this thread's `mainloop` which is
                            // currently executing `mainloop.run()`.
                            unsafe {
                                pw::sys::pw_main_loop_quit(ml_ptr);
                            }
                        }
                    }
                });

                if let Ok(mut guard) = pw_quit_tx_slot.lock() {
                    *guard = Some(cmd_tx);
                }

                let process_state = StreamProcessState {
                    format: VideoInfoRaw::default(),
                    has_format: false,
                    rgba_scratch: Vec::new(),
                    scaled_scratch: Vec::new(),
                    started_at: Instant::now(),
                };

                let vs_state = Arc::clone(&video_state);
                let vs_process = Arc::clone(&video_state);
                let ml_ptr_state = mainloop.as_raw_ptr();

                let _listener = stream
                    .add_local_listener_with_user_data(process_state)
                    .state_changed(move |_stream, _data, old, new| {
                        match new {
                            pw::stream::StreamState::Streaming => {
                                tracing::info!("PipeWire screen capture stream is streaming");
                            }
                            pw::stream::StreamState::Error(msg) => {
                                tracing::warn!(error = %msg, "PipeWire stream entered error state");
                                vs_state.mark_closed(format!("PipeWire stream error: {msg}"));
                                // SAFETY: `ml_ptr_state` is alive on this thread.
                                unsafe {
                                    pw::sys::pw_main_loop_quit(ml_ptr_state);
                                }
                            }
                            pw::stream::StreamState::Unconnected
                                if matches!(
                                    old,
                                    pw::stream::StreamState::Streaming
                                        | pw::stream::StreamState::Paused
                                ) =>
                            {
                                tracing::info!(?old, "PipeWire screen capture stream disconnected");
                                vs_state
                                    .mark_closed("Поток демонстрации экрана закрыт".to_string());
                                // SAFETY: `ml_ptr_state` is alive on this thread.
                                unsafe {
                                    pw::sys::pw_main_loop_quit(ml_ptr_state);
                                }
                            }
                            _ => {}
                        }
                    })
                    .param_changed(|stream, data, id, param| {
                        let Some(param) = param else {
                            return;
                        };
                        if id != ParamType::Format.as_raw() {
                            return;
                        }
                        let Ok((media_type, media_subtype)) = format_utils::parse_format(param)
                        else {
                            return;
                        };
                        if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                            return;
                        }
                        if data.format.parse(param).is_ok() {
                            data.has_format = true;
                            if let Some(buf_bytes) = build_buffers_param_pod()
                                && let Some(pod) = Pod::from_bytes(&buf_bytes)
                            {
                                let mut params = [pod];
                                let _ = stream.update_params(&mut params);
                            }
                        }
                    })
                    .process(move |stream, data| {
                        if !data.has_format || vs_process.stopped.load(Ordering::Acquire) {
                            return;
                        }
                        let Some(mut buffer) = stream.dequeue_buffer() else {
                            return;
                        };
                        let datas = buffer.datas_mut();
                        if datas.is_empty() {
                            return;
                        }
                        let plane = &mut datas[0];
                        let data_type = plane.type_();
                        let map_offset = plane.as_raw().mapoffset as usize;
                        let chunk_offset = plane.chunk().offset() as usize;
                        let chunk_size = plane.chunk().size() as usize;
                        let stride = usize::try_from(plane.chunk().stride()).unwrap_or(0);
                        if chunk_size == 0 {
                            return;
                        }

                        let size = data.format.size();
                        let width = size.width;
                        let height = size.height;
                        let fmt = data.format.format();
                        if width == 0 || height == 0 {
                            return;
                        }

                        let converted = if let Some(mapped) = plane.data() {
                            if let Some(slice) = chunk_offset
                                .checked_add(chunk_size)
                                .and_then(|end| mapped.get(chunk_offset..end))
                            {
                                convert_video_bytes_to_rgba(
                                    slice,
                                    width,
                                    height,
                                    stride,
                                    fmt,
                                    &mut data.rgba_scratch,
                                )
                            } else {
                                false
                            }
                        } else if data_type == DataType::MemFd {
                            let raw_fd = plane.fd();
                            if raw_fd >= 0 {
                                // SAFETY: `raw_fd` is owned by the PipeWire buffer for the
                                // duration of this `process` callback; we borrow it via
                                // `try_clone_to_owned` so closing the `File` does not close PW's fd.
                                let dup_file = unsafe { BorrowedFd::borrow_raw(raw_fd) }
                                    .try_clone_to_owned()
                                    .ok()
                                    .map(File::from);
                                if let Some(file) = dup_file
                                    && let Ok(meta) = file.metadata()
                                    && let Some(range) = validate_memfd_slice_range(
                                        map_offset,
                                        chunk_offset,
                                        chunk_size,
                                        meta.len(),
                                    )
                                {
                                    // SAFETY: Read-only mapping of PipeWire MemFd buffer within
                                    // callback; `range.map_len` was validated against `meta.len()`.
                                    let mmap =
                                        unsafe { MmapOptions::new().len(range.map_len).map(&file) };
                                    if let Ok(mmap) = mmap
                                        && mmap.len() >= range.end
                                        && let Some(slice) = mmap.get(range.start..range.end)
                                    {
                                        convert_video_bytes_to_rgba(
                                            slice,
                                            width,
                                            height,
                                            stride,
                                            fmt,
                                            &mut data.rgba_scratch,
                                        )
                                    } else {
                                        false
                                    }
                                } else {
                                    false
                                }
                            } else {
                                false
                            }
                        } else {
                            false
                        };

                        if !converted {
                            return;
                        }

                        let max_w = vs_process.max_w.load(Ordering::Acquire);
                        let max_h = vs_process.max_h.load(Ordering::Acquire);
                        let Some((out_w, out_h)) = scale_rgba_fit(
                            &data.rgba_scratch,
                            width,
                            height,
                            max_w,
                            max_h,
                            &mut data.scaled_scratch,
                        ) else {
                            return;
                        };
                        let timestamp_us = i64::try_from(data.started_at.elapsed().as_micros())
                            .unwrap_or(i64::MAX);
                        vs_process.push_frame(CapturedVideoFrame {
                            width: out_w,
                            height: out_h,
                            rgba: data.scaled_scratch.clone(),
                            timestamp_us,
                        });
                    })
                    .register();

                let Some(fmt_bytes) = build_enum_format_pod(initial_fps) else {
                    let _ = ready_tx.send(Err(MediaEngineError::OperationFailed(
                        "failed to serialize PipeWire EnumFormat pod".to_string(),
                    )));
                    return;
                };
                let Some(fmt_pod) = Pod::from_bytes(&fmt_bytes) else {
                    let _ = ready_tx.send(Err(MediaEngineError::OperationFailed(
                        "invalid PipeWire EnumFormat pod bytes".to_string(),
                    )));
                    return;
                };

                let mut params = [fmt_pod];
                let connect_target = if pipewire_serial.is_some() {
                    None
                } else {
                    Some(node_id)
                };
                if let Err(err) = stream.connect(
                    Direction::Input,
                    connect_target,
                    pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
                    &mut params,
                ) {
                    tracing::warn!(error = %err, "PipeWire stream.connect failed");
                    let _ = ready_tx.send(Err(MediaEngineError::OperationFailed(format!(
                        "PipeWire stream.connect failed: {err}"
                    ))));
                    return;
                }

                tracing::info!(
                    node_id,
                    pipewire_serial = ?pipewire_serial,
                    target_fps = video_state.target_fps(),
                    "PipeWire screen capture stream connected"
                );
                let _ = ready_tx.send(Ok(()));
                if !video_state.stopped.load(Ordering::Acquire) {
                    mainloop.run();
                }
            })
            .map_err(|err| {
                MediaEngineError::OperationFailed(format!("failed to spawn PipeWire thread: {err}"))
            })?;

        ready_rx.recv().map_err(|_| {
            MediaEngineError::OperationFailed(
                "PipeWire thread terminated before stream initialization".to_string(),
            )
        })??;

        Ok(handle)
    }

    /// Live Wayland screen-capture session holding Portal `Session` + PipeWire `Core`/`Stream`
    /// + optional PulseAudio screen-audio monitor.
    pub struct WaylandScreenCapture {
        source_id: String,
        video_state: Arc<SharedVideoState>,
        pw_quit_tx: Arc<Mutex<Option<pw::channel::Sender<PwCommand>>>>,
        portal_close_tx: Option<oneshot::Sender<()>>,
        pw_thread: Option<JoinHandle<()>>,
        portal_thread: Option<JoinHandle<()>>,
        audio: LinuxScreenAudio,
    }

    impl WaylandScreenCapture {
        /// Open a Wayland portal screencast session and connect PipeWire.
        pub fn open(config: &ScreenShareConfig) -> Result<Self, MediaEngineError> {
            if config.source_id != WAYLAND_PORTAL_SOURCE_ID {
                return Err(MediaEngineError::InvalidArgument(format!(
                    "invalid Wayland screen source id: '{}'",
                    config.source_id
                )));
            }
            tracing::info!(
                source_kind = ?config.source_kind,
                resolution = ?config.resolution,
                "opening Wayland screen capture session"
            );
            let (max_w, max_h) = target_bounding_box(config.resolution);
            let video_state = Arc::new(SharedVideoState::new(max_w, max_h, config.fps));
            let pw_quit_tx = Arc::new(Mutex::new(None));

            let portal = start_portal_session(
                config.source_kind,
                Arc::clone(&video_state),
                Arc::clone(&pw_quit_tx),
            )?;

            let pw_thread = match spawn_pipewire_thread(
                portal.pw_fd,
                portal.node_id,
                portal.pipewire_serial,
                config.fps,
                Arc::clone(&video_state),
                Arc::clone(&pw_quit_tx),
            ) {
                Ok(h) => h,
                Err(err) => {
                    tracing::warn!(error = %err, "Wayland PipeWire thread failed to start");
                    let _ = portal.close_tx.send(());
                    let _ = portal.portal_thread.join();
                    return Err(err);
                }
            };

            let mut audio = LinuxScreenAudio::new();
            audio.apply_mode(config.audio_mode.clone());

            Ok(Self {
                source_id: config.source_id.clone(),
                video_state,
                pw_quit_tx,
                portal_close_tx: Some(portal.close_tx),
                pw_thread: Some(pw_thread),
                portal_thread: Some(portal.portal_thread),
                audio,
            })
        }
    }

    impl Drop for WaylandScreenCapture {
        fn drop(&mut self) {
            self.stop();
        }
    }

    impl ScreenCaptureSession for WaylandScreenCapture {
        fn source_id(&self) -> &str {
            &self.source_id
        }

        fn next_video_frame(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<CapturedVideoFrame>, ScreenCaptureError> {
            let Ok(mut guard) = self.video_state.slot.lock() else {
                return Err(ScreenCaptureError::Failed(
                    "Wayland video slot mutex poisoned".to_string(),
                ));
            };
            if let Some(frame) = guard.latest.take() {
                return Ok(Some(frame));
            }
            if let Some(reason) = &guard.closed_reason {
                return Err(ScreenCaptureError::SourceClosed(reason.clone()));
            }
            let Ok((mut guard, _)) = self.video_state.cond.wait_timeout(guard, timeout) else {
                return Err(ScreenCaptureError::Failed(
                    "Wayland video condvar wait failed".to_string(),
                ));
            };
            if let Some(frame) = guard.latest.take() {
                return Ok(Some(frame));
            }
            if let Some(reason) = &guard.closed_reason {
                return Err(ScreenCaptureError::SourceClosed(reason.clone()));
            }
            Ok(None)
        }

        fn next_audio_packet(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<ScreenAudioPacket>, ScreenCaptureError> {
            self.audio.next_audio_packet(timeout)
        }

        fn is_audio_active(&self) -> bool {
            self.audio.is_audio_active()
        }

        fn take_audio_unavailable_reason(&mut self) -> Option<String> {
            self.audio.take_audio_unavailable_reason()
        }

        fn update_video_params(
            &mut self,
            resolution: ScreenResolution,
            fps: ScreenFrameRate,
            _content_type: ScreenContentType,
        ) -> Result<(), MediaEngineError> {
            let (max_w, max_h) = target_bounding_box(resolution);
            self.video_state.set_video_params(max_w, max_h, fps);
            Ok(())
        }

        fn update_audio_mode(
            &mut self,
            audio_mode: ScreenAudioMode,
        ) -> Result<bool, MediaEngineError> {
            Ok(self.audio.apply_mode(audio_mode))
        }

        fn stop(&mut self) {
            self.video_state
                .mark_closed("Wayland screen capture stopped".to_string());
            self.audio.stop();
            if let Ok(mut guard) = self.pw_quit_tx.lock()
                && let Some(tx) = guard.take()
            {
                let _ = tx.send(PwCommand::Quit);
            }
            if let Some(tx) = self.portal_close_tx.take() {
                let _ = tx.send(());
            }
            if let Some(handle) = self.pw_thread.take() {
                let _ = handle.join();
            }
            if let Some(handle) = self.portal_thread.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use imp::{WAYLAND_PORTAL_SOURCE_ID, WaylandScreenCapture, list_video_sources};

#[cfg(test)]
mod tests {
    use super::{MemFdSliceRange, validate_memfd_slice_range};

    #[test]
    fn validate_memfd_slice_range_accepts_valid_and_boundary_ranges() {
        assert_eq!(
            validate_memfd_slice_range(0, 64, 1024, 2048),
            Some(MemFdSliceRange {
                map_len: 1088,
                start: 64,
                end: 1088,
            })
        );
        assert_eq!(
            validate_memfd_slice_range(4096, 128, 512, 4736),
            Some(MemFdSliceRange {
                map_len: 4736,
                start: 4224,
                end: 4736,
            })
        );
    }

    #[test]
    fn validate_memfd_slice_range_rejects_overflow_oob_and_empty() {
        // Empty chunk.
        assert_eq!(validate_memfd_slice_range(0, 0, 0, 4096), None);
        // `map_offset + chunk_offset` overflow.
        assert_eq!(
            validate_memfd_slice_range(usize::MAX, 1, 16, u64::MAX),
            None
        );
        // `start + chunk_size` overflow.
        assert_eq!(
            validate_memfd_slice_range(0, usize::MAX - 8, 16, u64::MAX),
            None
        );
        // `mapoffset` itself exceeds file length.
        assert_eq!(validate_memfd_slice_range(8192, 0, 64, 4096), None);
        // `file_len < map_end` by 1 byte.
        assert_eq!(validate_memfd_slice_range(4096, 128, 512, 4735), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn shared_video_state_updates_target_fps() {
        use rudis_core::traits::ScreenFrameRate;

        use super::imp::SharedVideoState;

        let state = SharedVideoState::new(1280, 720, ScreenFrameRate::Fps30);
        assert_eq!(state.target_fps(), 30);

        state.set_video_params(1920, 1080, ScreenFrameRate::Fps60);
        assert_eq!(state.target_fps(), 60);

        state.set_video_params(1280, 720, ScreenFrameRate::Fps30);
        assert_eq!(state.target_fps(), 30);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_list_video_sources_returns_portal_without_dbus() {
        use rudis_core::traits::ScreenSourceKind;

        use super::{WAYLAND_PORTAL_SOURCE_ID, list_video_sources};

        let sources = list_video_sources().expect("Wayland list_video_sources failed");
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].id, WAYLAND_PORTAL_SOURCE_ID);
        assert_eq!(sources[0].kind, ScreenSourceKind::Portal);
        assert!(!sources[0].title.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_open_rejects_wrong_source_id() {
        use rudis_core::traits::{
            MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
            ScreenResolution, ScreenShareConfig, ScreenSourceKind,
        };

        use super::{WAYLAND_PORTAL_SOURCE_ID, WaylandScreenCapture};

        for bad_id in ["", "invalid", "x11:monitor:0:DP-1", "wayland:unknown"] {
            let cfg = ScreenShareConfig {
                source_id: bad_id.to_string(),
                source_kind: ScreenSourceKind::Portal,
                resolution: ScreenResolution::P720,
                fps: ScreenFrameRate::Fps30,
                content_type: ScreenContentType::Smoothness,
                audio_mode: ScreenAudioMode::None,
            };
            match WaylandScreenCapture::open(&cfg) {
                Err(MediaEngineError::InvalidArgument(_)) => {}
                Ok(_) => panic!("expected InvalidArgument for source_id '{bad_id}', got Ok"),
                Err(other) => {
                    panic!("expected InvalidArgument for source_id '{bad_id}', got Err({other:?})")
                }
            }
        }

        // Only probe portal unavailability when no D-Bus session bus is present so a live
        // Wayland desktop never opens an interactive portal dialog during tests.
        let has_dbus_env =
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty());
        let has_runtime_bus = std::env::var_os("XDG_RUNTIME_DIR")
            .is_some_and(|dir| std::path::PathBuf::from(dir).join("bus").exists());
        if !has_dbus_env && !has_runtime_bus {
            let portal_cfg = ScreenShareConfig {
                source_id: WAYLAND_PORTAL_SOURCE_ID.to_string(),
                source_kind: ScreenSourceKind::Portal,
                resolution: ScreenResolution::P720,
                fps: ScreenFrameRate::Fps30,
                content_type: ScreenContentType::Smoothness,
                audio_mode: ScreenAudioMode::None,
            };
            match WaylandScreenCapture::open(&portal_cfg) {
                Err(MediaEngineError::Unavailable(_)) => {}
                Ok(_) => panic!("expected Unavailable without D-Bus session bus, got Ok"),
                Err(other) => {
                    panic!("expected Unavailable without D-Bus session bus, got Err({other:?})")
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_connect_screencast_proxy_survives_consecutive_runtimes() {
        use std::time::{Duration, Instant};

        let has_dbus_env =
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some_and(|v| !v.is_empty());
        let has_runtime_bus = std::env::var_os("XDG_RUNTIME_DIR")
            .is_some_and(|dir| std::path::PathBuf::from(dir).join("bus").exists());
        let has_session_bus = has_dbus_env || has_runtime_bus;

        let run_once = |run_idx: u8| -> (bool, Duration) {
            let started = Instant::now();
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("failed to build current_thread runtime");

            let connected = rt.block_on(async move {
                let proxy_res = tokio::time::timeout(
                    Duration::from_secs(5),
                    super::imp::connect_screencast_proxy(),
                )
                .await
                .unwrap_or_else(|_| panic!("connect_screencast_proxy timed out on run {run_idx}"));

                match proxy_res {
                    Ok(proxy) => {
                        let _avail = tokio::time::timeout(
                            Duration::from_secs(5),
                            proxy.available_source_types(),
                        )
                        .await
                        .unwrap_or_else(|_| {
                            panic!("available_source_types timed out on run {run_idx}")
                        });
                        true
                    }
                    Err(_) => false,
                }
            });

            drop(rt);
            (connected, started.elapsed())
        };

        let (ok1, elapsed1) = run_once(1);
        let (ok2, elapsed2) = run_once(2);

        if has_session_bus {
            // Both runs must finish cleanly without hanging; they should also agree on whether
            // the ScreenCast portal is available on this host.
            assert_eq!(
                ok1, ok2,
                "consecutive ScreenCast portal runs disagreed: run1={ok1} ({elapsed1:?}), run2={ok2} ({elapsed2:?})"
            );
        } else {
            assert!(!ok1 && !ok2, "expected Err without D-Bus session bus");
            assert!(
                elapsed1 < Duration::from_secs(2) && elapsed2 < Duration::from_secs(2),
                "expected fast Err without D-Bus session bus, got run1={elapsed1:?}, run2={elapsed2:?}"
            );
        }
    }
}
