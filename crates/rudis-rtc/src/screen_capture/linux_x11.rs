//! Linux X11 screen capture backend (`x11rb` RandR + `_NET_CLIENT_LIST` + MIT-SHM `GetImage`
//! with `GetImage` fallback + `Composite::name_window_pixmap`).

/// Prefix for X11 monitor source identifiers (`x11:monitor:<index>:<name>`).
pub const X11_MONITOR_PREFIX: &str = "x11:monitor:";
/// Prefix for X11 window source identifiers (`x11:window:<xid>`).
pub const X11_WINDOW_PREFIX: &str = "x11:window:";

/// Parsed X11 capture target identifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum X11TargetId {
    Monitor { index: usize, name: String },
    Window { xid: u32 },
}

/// Parse an X11 source ID (`x11:monitor:<idx>:<name>` or `x11:window:<xid>`).
#[must_use]
pub fn parse_x11_target_id(source_id: &str) -> Option<X11TargetId> {
    if let Some(rest) = source_id.strip_prefix(X11_WINDOW_PREFIX) {
        let xid = rest.trim().parse::<u32>().ok()?;
        return Some(X11TargetId::Window { xid });
    }
    if let Some(rest) = source_id.strip_prefix(X11_MONITOR_PREFIX) {
        let (idx_str, name) = rest.split_once(':').unwrap_or((rest, ""));
        let index = idx_str.trim().parse::<usize>().ok()?;
        return Some(X11TargetId::Monitor {
            index,
            name: name.to_string(),
        });
    }
    None
}

/// Decide whether MIT-SHM should be permanently disabled for the remainder of the session.
///
/// MIT-SHM is disabled only when buffer creation/attachment fails, or when `shm::get_image`
/// fails while standard `conn.get_image` succeeds on the same drawable/rect. When both fail
/// (for example, a transient `BadMatch`/`BadDrawable` during window resize or unmap), SHM
/// stays enabled for subsequent ticks.
#[cfg(any(target_os = "linux", test))]
#[must_use]
fn should_disable_shm(
    shm_create_failed: bool,
    shm_get_image_failed: bool,
    fallback_succeeded: bool,
) -> bool {
    shm_create_failed || (shm_get_image_failed && fallback_succeeded)
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
struct MonitorRect {
    index: usize,
    name: String,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    is_primary: bool,
}

/// Clamp a RandR monitor rectangle `(x, y, width, height)` to the live X11 root window
/// bounds `[0, root_w] x [0, root_h]`.
///
/// X11 `GetImage` and MIT-SHM `GetImage` return `BadMatch` if the requested rectangle extends
/// outside the root drawable (for example, Xvfb reports a default `1280x1024` RandR output even
/// when started with `-screen 0 1280x720x24`, or during RandR mode transitions).
/// Returns `None` if the clamped intersection is empty.
#[cfg(any(target_os = "linux", test))]
#[must_use]
fn clamp_monitor_rect(
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    root_w: u16,
    root_h: u16,
) -> Option<(i16, i16, u16, u16)> {
    let left = i32::from(x).max(0);
    let top = i32::from(y).max(0);
    let right = (i32::from(x) + i32::from(width)).min(i32::from(root_w));
    let bottom = (i32::from(y) + i32::from(height)).min(i32::from(root_h));
    if right <= left || bottom <= top {
        return None;
    }
    let clamped_x = i16::try_from(left).ok()?;
    let clamped_y = i16::try_from(top).ok()?;
    let clamped_w = u16::try_from(right - left).ok()?;
    let clamped_h = u16::try_from(bottom - top).ok()?;
    Some((clamped_x, clamped_y, clamped_w, clamped_h))
}

/// Resolve an X11 monitor target against the current RandR monitor list.
///
/// Privacy invariant: when `name` is non-empty, match strictly by exact `name` and never fall
/// back to `index` (after monitor hotplug/renumbering, matching by `index` could silently
/// capture a different monitor). Match by `index` only when `name` is empty.
#[cfg(any(target_os = "linux", test))]
#[must_use]
fn resolve_monitor<'a>(
    monitors: &'a [MonitorRect],
    index: usize,
    name: &str,
) -> Option<&'a MonitorRect> {
    if !name.is_empty() {
        monitors.iter().find(|m| m.name == name)
    } else {
        monitors.iter().find(|m| m.index == index)
    }
}

/// Observed X11 window state or protocol error when probing/capturing a window.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum X11WindowProbe {
    /// Window is mapped and viewable (`MapState::VIEWABLE`).
    Viewable,
    /// Window exists but is minimized, hidden, or on another desktop (`MapState::UNMAPPED`/`UNVIEWABLE`).
    Unmapped,
    /// Window or drawable was destroyed (`BadWindow`/`BadDrawable`) or X11 connection failed.
    Destroyed,
    /// Transient X11 protocol error (e.g. `BadMatch` during resize/unmap race).
    TransientError,
}

/// Action to take for a single X11 window capture tick.
#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum X11WindowCaptureAction {
    /// Proceed to capture window pixels.
    Capture,
    /// Skip this frame transiently without terminating the screen share.
    SkipFrame,
    /// Terminate the screen share because the window was destroyed or connection failed.
    CloseSession,
}

/// Classify an X11 window probe result into capture, transient frame skip, or session close.
///
/// Minimizing a window or switching virtual desktops leaves the window alive with
/// `MapState::UNMAPPED`/`UNVIEWABLE`, which must skip frames transiently rather than ending
/// the share. Only `BadWindow`/`BadDrawable` (window destroyed) or a lost X11 connection
/// closes the capture session.
#[cfg(any(target_os = "linux", test))]
#[must_use]
fn classify_x11_window_probe(probe: X11WindowProbe) -> X11WindowCaptureAction {
    match probe {
        X11WindowProbe::Viewable => X11WindowCaptureAction::Capture,
        X11WindowProbe::Unmapped | X11WindowProbe::TransientError => {
            X11WindowCaptureAction::SkipFrame
        }
        X11WindowProbe::Destroyed => X11WindowCaptureAction::CloseSession,
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::fs::{File, OpenOptions};
    use std::os::fd::OwnedFd;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use memmap2::MmapMut;
    use rudis_core::traits::{
        MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate, ScreenResolution,
        ScreenShareConfig, ScreenSourceInfo, ScreenSourceKind,
    };
    use x11rb::connection::Connection;
    use x11rb::protocol::composite::{self, Redirect};
    use x11rb::protocol::randr;
    use x11rb::protocol::shm;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, ImageFormat, MapState, Window};
    use x11rb::rust_connection::RustConnection;

    use super::{
        MonitorRect, X11_MONITOR_PREFIX, X11_WINDOW_PREFIX, X11TargetId, X11WindowCaptureAction,
        X11WindowProbe, clamp_monitor_rect, classify_x11_window_probe, parse_x11_target_id,
        resolve_monitor, should_disable_shm,
    };
    use crate::screen_capture::{
        CapturedVideoFrame, LinuxScreenAudio, ScreenAudioPacket, ScreenCaptureError,
        ScreenCaptureSession, scale_rgba_fit, target_bounding_box,
    };

    static SHM_TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

    fn intern_atom(conn: &RustConnection, name: &[u8]) -> Option<u32> {
        conn.intern_atom(false, name)
            .ok()?
            .reply()
            .ok()
            .map(|r| r.atom)
    }

    fn get_atom_name(conn: &RustConnection, atom: u32) -> String {
        conn.get_atom_name(atom)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| String::from_utf8_lossy(&r.name).into_owned())
            .unwrap_or_default()
    }

    fn read_window_utf8_title(
        conn: &RustConnection,
        win: Window,
        net_wm_name: u32,
        utf8_string: u32,
    ) -> Option<String> {
        if net_wm_name != 0
            && utf8_string != 0
            && let Ok(cookie) = conn.get_property(false, win, net_wm_name, utf8_string, 0, 1024)
            && let Ok(reply) = cookie.reply()
            && !reply.value.is_empty()
        {
            let title = String::from_utf8_lossy(&reply.value).trim().to_string();
            if !title.is_empty() {
                return Some(title);
            }
        }
        if let Ok(cookie) =
            conn.get_property(false, win, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 1024)
            && let Ok(reply) = cookie.reply()
            && !reply.value.is_empty()
        {
            let title = String::from_utf8_lossy(&reply.value).trim().to_string();
            if !title.is_empty() {
                return Some(title);
            }
        }
        None
    }

    fn read_window_pid(conn: &RustConnection, win: Window, net_wm_pid: u32) -> Option<u32> {
        if net_wm_pid == 0 {
            return None;
        }
        let reply = conn
            .get_property(false, win, net_wm_pid, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        reply.value32()?.next()
    }

    fn read_window_app_name(conn: &RustConnection, win: Window) -> Option<String> {
        let reply = conn
            .get_property(false, win, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 256)
            .ok()?
            .reply()
            .ok()?;
        if reply.value.is_empty() {
            return None;
        }
        let parts: Vec<&str> = reply
            .value
            .split(|&b| b == 0)
            .filter_map(|slice| std::str::from_utf8(slice).ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        parts.last().or(parts.first()).map(|s| (*s).to_string())
    }

    fn query_monitors(
        conn: &RustConnection,
        root: Window,
        screen_w: u16,
        screen_h: u16,
    ) -> Vec<MonitorRect> {
        let (root_w, root_h) = conn
            .get_geometry(root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map_or((screen_w, screen_h), |g| (g.width, g.height));

        if let Ok(cookie) = randr::get_monitors(conn, root, true)
            && let Ok(reply) = cookie.reply()
            && !reply.monitors.is_empty()
        {
            let monitors: Vec<MonitorRect> = reply
                .monitors
                .iter()
                .enumerate()
                .filter_map(|(idx, m)| {
                    let (x, y, width, height) =
                        clamp_monitor_rect(m.x, m.y, m.width, m.height, root_w, root_h)?;
                    let name = get_atom_name(conn, m.name);
                    let display_name = if name.trim().is_empty() {
                        format!("Display {}", idx + 1)
                    } else {
                        name
                    };
                    Some(MonitorRect {
                        index: idx,
                        name: display_name,
                        x,
                        y,
                        width,
                        height,
                        is_primary: m.primary,
                    })
                })
                .collect();
            if !monitors.is_empty() {
                return monitors;
            }
        }
        vec![MonitorRect {
            index: 0,
            name: "Primary Display".to_string(),
            x: 0,
            y: 0,
            width: root_w,
            height: root_h,
            is_primary: true,
        }]
    }

    /// Enumerate X11 monitors (RandR) and top-level viewable windows (`_NET_CLIENT_LIST`).
    pub fn list_video_sources() -> Result<Vec<ScreenSourceInfo>, MediaEngineError> {
        let (conn, screen_num) = RustConnection::connect(None).map_err(|err| {
            MediaEngineError::Unavailable(format!("X11 connection failed: {err}"))
        })?;
        let Some(screen) = conn.setup().roots.get(screen_num) else {
            return Err(MediaEngineError::Unavailable(
                "X11 default screen unavailable".to_string(),
            ));
        };
        let root = screen.root;
        let mut sources = Vec::new();

        for mon in query_monitors(&conn, root, screen.width_in_pixels, screen.height_in_pixels) {
            sources.push(ScreenSourceInfo {
                id: format!("{X11_MONITOR_PREFIX}{}:{}", mon.index, mon.name),
                kind: ScreenSourceKind::Monitor,
                title: mon.name,
                app_name: None,
                pid: None,
                width: u32::from(mon.width),
                height: u32::from(mon.height),
                is_primary: mon.is_primary,
            });
        }

        let net_client_list = intern_atom(&conn, b"_NET_CLIENT_LIST").unwrap_or(0);
        let net_wm_name = intern_atom(&conn, b"_NET_WM_NAME").unwrap_or(0);
        let net_wm_pid = intern_atom(&conn, b"_NET_WM_PID").unwrap_or(0);
        let utf8_string = intern_atom(&conn, b"UTF8_STRING").unwrap_or(0);
        let self_pid = std::process::id();

        if net_client_list != 0
            && let Ok(cookie) =
                conn.get_property(false, root, net_client_list, AtomEnum::WINDOW, 0, 4096)
            && let Ok(reply) = cookie.reply()
            && let Some(windows) = reply.value32()
        {
            for win in windows {
                let Ok(attr_cookie) = conn.get_window_attributes(win) else {
                    continue;
                };
                let Ok(attr) = attr_cookie.reply() else {
                    continue;
                };
                if attr.map_state != MapState::VIEWABLE || attr.override_redirect {
                    continue;
                }
                let Ok(geom_cookie) = conn.get_geometry(win) else {
                    continue;
                };
                let Ok(geom) = geom_cookie.reply() else {
                    continue;
                };
                if geom.width < 16 || geom.height < 16 {
                    continue;
                }
                let pid = read_window_pid(&conn, win, net_wm_pid);
                if pid == Some(self_pid) {
                    continue;
                }
                let Some(title) = read_window_utf8_title(&conn, win, net_wm_name, utf8_string)
                else {
                    continue;
                };
                let app_name = read_window_app_name(&conn, win);
                sources.push(ScreenSourceInfo {
                    id: format!("{X11_WINDOW_PREFIX}{win}"),
                    kind: ScreenSourceKind::Window,
                    title,
                    app_name,
                    pid,
                    width: u32::from(geom.width),
                    height: u32::from(geom.height),
                    is_primary: false,
                });
            }
        }

        Ok(sources)
    }

    struct ShmCaptureBuffer {
        seg: shm::Seg,
        mmap: MmapMut,
        capacity: usize,
    }

    impl ShmCaptureBuffer {
        fn create(conn: &RustConnection, min_bytes: usize) -> Option<Self> {
            let ver = shm::query_version(conn).ok()?.reply().ok()?;
            // `attach_fd` requires MIT-SHM 1.2+.
            if ver.major_version < 1 || (ver.major_version == 1 && ver.minor_version < 2) {
                return None;
            }
            let size = min_bytes.max(4096);
            let seq = SHM_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let base_dir = if PathBuf::from("/dev/shm").is_dir() {
                PathBuf::from("/dev/shm")
            } else {
                std::env::temp_dir()
            };
            let path = base_dir.join(format!("rudis-x11-shm-{}-{seq}", std::process::id()));
            let file: File = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&path)
                .ok()?;
            let _ = std::fs::remove_file(&path);
            file.set_len(size as u64).ok()?;
            // SAFETY: Mapping a freshly created private unlinked shm file sized to `size`.
            let mmap = unsafe { MmapMut::map_mut(&file).ok()? };
            let fd: OwnedFd = file.try_clone().ok()?.into();
            let seg = conn.generate_id().ok()?;
            shm::attach_fd(conn, seg, fd, false).ok()?.check().ok()?;
            Some(Self {
                seg,
                mmap,
                capacity: size,
            })
        }

        fn detach(self, conn: &RustConnection) {
            let _ = shm::detach(conn, self.seg);
        }
    }

    fn bgrx_to_rgba(src: &[u8], width: u32, height: u32, out: &mut Vec<u8>) -> bool {
        let Some(expected) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
        else {
            return false;
        };
        if src.len() < expected {
            return false;
        }
        out.resize(expected, 255);
        for (s, d) in src[..expected]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(out.as_chunks_mut::<4>().0)
        {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = 255;
        }
        true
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

    fn fps_to_u32(fps: ScreenFrameRate) -> u32 {
        match fps {
            ScreenFrameRate::Fps30 => 30,
            ScreenFrameRate::Fps60 => 60,
        }
    }

    #[derive(Clone, Copy)]
    struct CaptureRect {
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    }

    fn capture_drawable_pixels(
        conn: &RustConnection,
        drawable: u32,
        rect: CaptureRect,
        shm_buf: &mut Option<ShmCaptureBuffer>,
        shm_disabled: &mut bool,
        rgba_scratch: &mut Vec<u8>,
    ) -> Result<bool, String> {
        let bytes_needed = usize::from(rect.width)
            .saturating_mul(usize::from(rect.height))
            .saturating_mul(4);
        if bytes_needed == 0 {
            return Ok(false);
        }

        let mut shm_create_failed = false;
        let mut shm_get_image_failed = false;

        // Fast path: MIT-SHM GetImage.
        if !*shm_disabled {
            let needs_realloc = shm_buf.as_ref().is_none_or(|b| b.capacity < bytes_needed);
            if needs_realloc {
                if let Some(old) = shm_buf.take() {
                    old.detach(conn);
                }
                *shm_buf = ShmCaptureBuffer::create(conn, bytes_needed);
                if shm_buf.is_none() {
                    shm_create_failed = true;
                }
            }
            if let Some(buf) = shm_buf.as_ref() {
                match shm::get_image(
                    conn,
                    drawable,
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    !0_u32,
                    u8::from(ImageFormat::Z_PIXMAP),
                    buf.seg,
                    0,
                )
                .and_then(|c| {
                    c.reply()
                        .map_err(|_| x11rb::errors::ConnectionError::UnknownError)
                }) {
                    Ok(reply) if reply.depth >= 24 => {
                        return Ok(bgrx_to_rgba(
                            &buf.mmap[..bytes_needed],
                            u32::from(rect.width),
                            u32::from(rect.height),
                            rgba_scratch,
                        ));
                    }
                    Ok(_) => {
                        return Ok(false);
                    }
                    Err(_) => {
                        // Do not disable MIT-SHM yet: a window resize/unmap can cause a
                        // transient BadMatch/BadDrawable where both SHM and regular GetImage
                        // fail. Only disable SHM if regular GetImage succeeds on this rect.
                        shm_get_image_failed = true;
                    }
                }
            }
        }

        // Fallback path: standard X11 GetImage.
        let fallback_res = conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                rect.x,
                rect.y,
                rect.width,
                rect.height,
                !0_u32,
            )
            .map_err(|err| format!("X11 get_image failed: {err}"))
            .and_then(|cookie| {
                cookie
                    .reply()
                    .map_err(|err| format!("X11 get_image reply failed: {err}"))
            });

        if should_disable_shm(
            shm_create_failed,
            shm_get_image_failed,
            fallback_res.is_ok(),
        ) {
            if let Some(old) = shm_buf.take() {
                old.detach(conn);
            }
            *shm_disabled = true;
        }

        let reply = fallback_res?;
        if reply.depth < 24 {
            return Ok(false);
        }
        Ok(bgrx_to_rgba(
            &reply.data,
            u32::from(rect.width),
            u32::from(rect.height),
            rgba_scratch,
        ))
    }

    fn probe_from_reply_error(err: &x11rb::errors::ReplyError) -> X11WindowProbe {
        match err {
            x11rb::errors::ReplyError::X11Error(x11_err) => match x11_err.error_kind {
                x11rb::protocol::ErrorKind::Window | x11rb::protocol::ErrorKind::Drawable => {
                    X11WindowProbe::Destroyed
                }
                _ => X11WindowProbe::TransientError,
            },
            x11rb::errors::ReplyError::ConnectionError(_) => X11WindowProbe::Destroyed,
        }
    }

    fn probe_window_state(conn: &RustConnection, xid: Window) -> X11WindowProbe {
        let Ok(cookie) = conn.get_window_attributes(xid) else {
            return X11WindowProbe::Destroyed;
        };
        match cookie.reply() {
            Ok(attr) if attr.map_state == MapState::VIEWABLE => X11WindowProbe::Viewable,
            Ok(_) => X11WindowProbe::Unmapped,
            Err(err) => probe_from_reply_error(&err),
        }
    }

    struct WindowCaptureBuffers<'a> {
        composite_pixmap: &'a mut Option<(u32, u16, u16)>,
        shm_buf: &'a mut Option<ShmCaptureBuffer>,
        shm_disabled: &'a mut bool,
        rgba_scratch: &'a mut Vec<u8>,
    }

    fn capture_window_frame(
        conn: &RustConnection,
        xid: Window,
        redirected_window: Option<Window>,
        buffers: &mut WindowCaptureBuffers<'_>,
    ) -> Result<(bool, u32, u32), String> {
        match classify_x11_window_probe(probe_window_state(conn, xid)) {
            X11WindowCaptureAction::Capture => {}
            X11WindowCaptureAction::SkipFrame => {
                if let Some((old_pm, _, _)) = buffers.composite_pixmap.take() {
                    let _ = conn.free_pixmap(old_pm);
                }
                return Ok((false, 0, 0));
            }
            X11WindowCaptureAction::CloseSession => {
                return Err("Окно закрыто".to_string());
            }
        }

        let geom_cookie = conn
            .get_geometry(xid)
            .map_err(|_| "Окно закрыто".to_string())?;
        let geom = match geom_cookie.reply() {
            Ok(g) => g,
            Err(err) => match classify_x11_window_probe(probe_from_reply_error(&err)) {
                X11WindowCaptureAction::CloseSession => return Err("Окно закрыто".to_string()),
                X11WindowCaptureAction::SkipFrame | X11WindowCaptureAction::Capture => {
                    return Ok((false, 0, 0));
                }
            },
        };
        if geom.width == 0 || geom.height == 0 {
            return Ok((false, 0, 0));
        }

        // Recreate named Composite pixmap whenever window is resized or first captured.
        let need_new_pixmap = buffers
            .composite_pixmap
            .is_none_or(|(_, pw, ph)| pw != geom.width || ph != geom.height);
        if need_new_pixmap {
            if let Some((old_pm, _, _)) = buffers.composite_pixmap.take() {
                let _ = conn.free_pixmap(old_pm);
            }
            if redirected_window.is_some()
                && let Ok(pm_id) = conn.generate_id()
                && composite::name_window_pixmap(conn, xid, pm_id)
                    .and_then(|c| {
                        c.check()
                            .map_err(|_| x11rb::errors::ConnectionError::UnknownError)
                    })
                    .is_ok()
            {
                *buffers.composite_pixmap = Some((pm_id, geom.width, geom.height));
            }
        }

        let drawable = buffers.composite_pixmap.map_or(xid, |(pm, _, _)| pm);
        let res = capture_drawable_pixels(
            conn,
            drawable,
            CaptureRect {
                x: 0,
                y: 0,
                width: geom.width,
                height: geom.height,
            },
            buffers.shm_buf,
            buffers.shm_disabled,
            buffers.rgba_scratch,
        );
        if res.is_err() {
            if let Some((old_pm, _, _)) = buffers.composite_pixmap.take() {
                let _ = conn.free_pixmap(old_pm);
                return Ok((false, u32::from(geom.width), u32::from(geom.height)));
            }
            return match classify_x11_window_probe(probe_window_state(conn, xid)) {
                X11WindowCaptureAction::CloseSession => Err("Окно закрыто".to_string()),
                X11WindowCaptureAction::SkipFrame | X11WindowCaptureAction::Capture => {
                    Ok((false, u32::from(geom.width), u32::from(geom.height)))
                }
            };
        }
        res.map(|ok| (ok, u32::from(geom.width), u32::from(geom.height)))
    }

    fn run_x11_capture_loop(
        target: X11TargetId,
        video_state: Arc<SharedVideoState>,
        ready_tx: std::sync::mpsc::SyncSender<Result<(), MediaEngineError>>,
    ) {
        let (conn, screen_num) = match RustConnection::connect(None) {
            Ok(v) => v,
            Err(err) => {
                let _ = ready_tx.send(Err(MediaEngineError::Unavailable(format!(
                    "X11 connection failed: {err}"
                ))));
                return;
            }
        };
        let Some(screen) = conn.setup().roots.get(screen_num) else {
            let _ = ready_tx.send(Err(MediaEngineError::Unavailable(
                "X11 default screen unavailable".to_string(),
            )));
            return;
        };
        let root = screen.root;
        let screen_w = screen.width_in_pixels;
        let screen_h = screen.height_in_pixels;

        // Validate target before signaling ready.
        let mut monitor_rect = None;
        let mut composite_pixmap: Option<(u32, u16, u16)> = None;
        let mut redirected_window: Option<Window> = None;

        match &target {
            X11TargetId::Monitor { index, name } => {
                let monitors = query_monitors(&conn, root, screen_w, screen_h);
                let Some(mon) = resolve_monitor(&monitors, *index, name).cloned() else {
                    let _ = ready_tx.send(Err(MediaEngineError::DeviceNotFound(format!(
                        "X11 monitor not found: {index}:{name}"
                    ))));
                    return;
                };
                monitor_rect = Some(mon);
            }
            X11TargetId::Window { xid } => {
                let attr = match conn.get_window_attributes(*xid).and_then(|c| {
                    c.reply()
                        .map_err(|_| x11rb::errors::ConnectionError::UnknownError)
                }) {
                    Ok(a) if a.map_state == MapState::VIEWABLE => a,
                    _ => {
                        let _ = ready_tx.send(Err(MediaEngineError::DeviceNotFound(format!(
                            "X11 window {xid} is not viewable"
                        ))));
                        return;
                    }
                };
                let _ = attr;
                if composite::redirect_window(&conn, *xid, Redirect::AUTOMATIC)
                    .and_then(|c| {
                        c.check()
                            .map_err(|_| x11rb::errors::ConnectionError::UnknownError)
                    })
                    .is_ok()
                {
                    redirected_window = Some(*xid);
                }
            }
        }

        let _ = ready_tx.send(Ok(()));

        let started_at = Instant::now();
        let mut last_monitor_check = Instant::now();
        let mut shm_buf: Option<ShmCaptureBuffer> = None;
        let mut shm_disabled = false;
        let mut rgba_scratch = Vec::new();
        let mut scaled_scratch = Vec::new();

        while !video_state.stopped.load(Ordering::Acquire) {
            let tick_start = Instant::now();

            let capture_res = match &target {
                X11TargetId::Monitor { index, name } => {
                    if last_monitor_check.elapsed() >= Duration::from_secs(1) {
                        last_monitor_check = Instant::now();
                        let monitors = query_monitors(&conn, root, screen_w, screen_h);
                        monitor_rect = resolve_monitor(&monitors, *index, name).cloned();
                    }
                    if let Some(mon) = &monitor_rect {
                        capture_drawable_pixels(
                            &conn,
                            root,
                            CaptureRect {
                                x: mon.x,
                                y: mon.y,
                                width: mon.width,
                                height: mon.height,
                            },
                            &mut shm_buf,
                            &mut shm_disabled,
                            &mut rgba_scratch,
                        )
                        .map(|ok| (ok, u32::from(mon.width), u32::from(mon.height)))
                    } else {
                        Err(format!("Монитор отключён: {index}:{name}"))
                    }
                }
                X11TargetId::Window { xid } => {
                    let mut buffers = WindowCaptureBuffers {
                        composite_pixmap: &mut composite_pixmap,
                        shm_buf: &mut shm_buf,
                        shm_disabled: &mut shm_disabled,
                        rgba_scratch: &mut rgba_scratch,
                    };
                    capture_window_frame(&conn, *xid, redirected_window, &mut buffers)
                }
            };

            match capture_res {
                Ok((true, src_w, src_h)) => {
                    let max_w = video_state.max_w.load(Ordering::Acquire);
                    let max_h = video_state.max_h.load(Ordering::Acquire);
                    if let Some((out_w, out_h)) = scale_rgba_fit(
                        &rgba_scratch,
                        src_w,
                        src_h,
                        max_w,
                        max_h,
                        &mut scaled_scratch,
                    ) {
                        let timestamp_us =
                            i64::try_from(started_at.elapsed().as_micros()).unwrap_or(i64::MAX);
                        video_state.push_frame(CapturedVideoFrame {
                            width: out_w,
                            height: out_h,
                            rgba: scaled_scratch.clone(),
                            timestamp_us,
                        });
                    }
                }
                Ok((false, _, _)) => {}
                Err(reason) => {
                    video_state.mark_closed(reason);
                    break;
                }
            }

            let fps = video_state.target_fps.load(Ordering::Acquire).max(1);
            let frame_period = Duration::from_micros(1_000_000 / u64::from(fps));
            if let Some(remaining) = frame_period.checked_sub(tick_start.elapsed()) {
                thread::sleep(remaining);
            }
        }

        if let Some(buf) = shm_buf.take() {
            buf.detach(&conn);
        }
        if let Some((pm, _, _)) = composite_pixmap.take() {
            let _ = conn.free_pixmap(pm);
        }
        if let Some(win) = redirected_window {
            let _ = composite::unredirect_window(&conn, win, Redirect::AUTOMATIC);
        }
        let _ = conn.flush();
    }

    /// Live X11 screen-capture session (RandR monitor or Composite window) + PulseAudio audio.
    pub struct X11ScreenCapture {
        source_id: String,
        video_state: Arc<SharedVideoState>,
        capture_thread: Option<JoinHandle<()>>,
        audio: LinuxScreenAudio,
    }

    impl X11ScreenCapture {
        /// Open an X11 screen capture session for `config`.
        pub fn open(config: &ScreenShareConfig) -> Result<Self, MediaEngineError> {
            let target = parse_x11_target_id(&config.source_id).ok_or_else(|| {
                MediaEngineError::InvalidArgument(format!(
                    "invalid X11 screen source id: '{}'",
                    config.source_id
                ))
            })?;
            let (max_w, max_h) = target_bounding_box(config.resolution);
            let video_state = Arc::new(SharedVideoState::new(max_w, max_h, fps_to_u32(config.fps)));
            let (ready_tx, ready_rx) =
                std::sync::mpsc::sync_channel::<Result<(), MediaEngineError>>(1);

            let vs_thread = Arc::clone(&video_state);
            let capture_thread = thread::Builder::new()
                .name("rudis-x11-capture".to_string())
                .spawn(move || run_x11_capture_loop(target, vs_thread, ready_tx))
                .map_err(|err| {
                    MediaEngineError::OperationFailed(format!(
                        "failed to spawn X11 capture thread: {err}"
                    ))
                })?;

            ready_rx.recv().map_err(|_| {
                MediaEngineError::OperationFailed(
                    "X11 capture thread terminated before initialization".to_string(),
                )
            })??;

            let mut audio = LinuxScreenAudio::new();
            audio.apply_mode(config.audio_mode.clone());

            Ok(Self {
                source_id: config.source_id.clone(),
                video_state,
                capture_thread: Some(capture_thread),
                audio,
            })
        }
    }

    impl Drop for X11ScreenCapture {
        fn drop(&mut self) {
            self.stop();
        }
    }

    impl ScreenCaptureSession for X11ScreenCapture {
        fn source_id(&self) -> &str {
            &self.source_id
        }

        fn next_video_frame(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<CapturedVideoFrame>, ScreenCaptureError> {
            let Ok(mut guard) = self.video_state.slot.lock() else {
                return Err(ScreenCaptureError::Failed(
                    "X11 video slot mutex poisoned".to_string(),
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
                    "X11 video condvar wait failed".to_string(),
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
            self.video_state.max_w.store(max_w, Ordering::Release);
            self.video_state.max_h.store(max_h, Ordering::Release);
            self.video_state
                .target_fps
                .store(fps_to_u32(fps), Ordering::Release);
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
                .mark_closed("X11 screen capture stopped".to_string());
            self.audio.stop();
            if let Some(handle) = self.capture_thread.take() {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub use imp::{X11ScreenCapture, list_video_sources};

#[cfg(test)]
mod tests {
    use super::{
        MonitorRect, X11WindowCaptureAction, X11WindowProbe, clamp_monitor_rect,
        classify_x11_window_probe, resolve_monitor, should_disable_shm,
    };

    fn sample_monitor(index: usize, name: &str, x: i16) -> MonitorRect {
        MonitorRect {
            index,
            name: name.to_string(),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            is_primary: index == 0,
        }
    }

    #[test]
    fn clamp_monitor_rect_clips_oversized_randr_output_to_root() {
        assert_eq!(
            clamp_monitor_rect(0, 0, 1280, 1024, 1280, 720),
            Some((0, 0, 1280, 720))
        );
        assert_eq!(
            clamp_monitor_rect(1920, 0, 2560, 1440, 4480, 1440),
            Some((1920, 0, 2560, 1440))
        );
    }

    #[test]
    fn clamp_monitor_rect_clips_negative_origin_and_rejects_outside() {
        assert_eq!(
            clamp_monitor_rect(-100, -50, 1280, 720, 1280, 720),
            Some((0, 0, 1180, 670))
        );
        assert_eq!(clamp_monitor_rect(1280, 0, 1280, 720, 1280, 720), None);
        assert_eq!(clamp_monitor_rect(0, 0, 0, 720, 1280, 720), None);
    }

    #[test]
    fn resolve_monitor_tracks_renumbered_index_by_exact_name() {
        // After hotplug, HDMI-1 took index 0 and the shared DP-1 moved to index 1.
        let monitors = vec![
            sample_monitor(0, "HDMI-1", 0),
            sample_monitor(1, "DP-1", 1920),
        ];
        assert_eq!(resolve_monitor(&monitors, 0, "DP-1"), Some(&monitors[1]));
    }

    #[test]
    fn resolve_monitor_returns_none_when_named_monitor_disconnected() {
        // DP-1 was unplugged and HDMI-1 now occupies its old index 0; must never capture HDMI-1.
        let monitors = vec![sample_monitor(0, "HDMI-1", 0)];
        assert_eq!(resolve_monitor(&monitors, 0, "DP-1"), None);
    }

    #[test]
    fn resolve_monitor_uses_index_only_when_name_is_empty() {
        let monitors = vec![
            sample_monitor(0, "HDMI-1", 0),
            sample_monitor(1, "DP-1", 1920),
        ];
        assert_eq!(resolve_monitor(&monitors, 1, ""), Some(&monitors[1]));
        assert_eq!(resolve_monitor(&monitors, 2, ""), None);
    }

    #[test]
    fn shm_stays_enabled_when_both_shm_and_fallback_fail() {
        assert!(!should_disable_shm(false, true, false));
    }

    #[test]
    fn shm_disabled_when_shm_fails_and_fallback_succeeds() {
        assert!(should_disable_shm(false, true, true));
    }

    #[test]
    fn shm_disabled_when_create_fails() {
        assert!(should_disable_shm(true, false, false));
        assert!(should_disable_shm(true, false, true));
    }

    #[test]
    fn shm_stays_enabled_without_shm_failure() {
        assert!(!should_disable_shm(false, false, true));
        assert!(!should_disable_shm(false, false, false));
    }

    #[test]
    fn classify_x11_window_probe_skips_unmapped_and_closes_destroyed() {
        assert_eq!(
            classify_x11_window_probe(X11WindowProbe::Viewable),
            X11WindowCaptureAction::Capture
        );
        assert_eq!(
            classify_x11_window_probe(X11WindowProbe::Unmapped),
            X11WindowCaptureAction::SkipFrame
        );
        assert_eq!(
            classify_x11_window_probe(X11WindowProbe::TransientError),
            X11WindowCaptureAction::SkipFrame
        );
        assert_eq!(
            classify_x11_window_probe(X11WindowProbe::Destroyed),
            X11WindowCaptureAction::CloseSession
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_x11_live_display_lists_and_captures_frame() {
        use std::time::Duration;

        use rudis_core::traits::{
            MediaEngineError, ScreenAudioMode, ScreenContentType, ScreenFrameRate,
            ScreenResolution, ScreenShareConfig, ScreenSourceKind,
        };

        use super::{X11ScreenCapture, list_video_sources};
        use crate::screen_capture::ScreenCaptureSession;

        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        if !has_display {
            assert!(
                std::env::var_os("RUDIS_CI_XVFB").is_none(),
                "RUDIS_CI_XVFB is set but DISPLAY is missing"
            );
            let res = list_video_sources();
            assert!(
                matches!(res, Err(MediaEngineError::Unavailable(_))),
                "expected Unavailable without DISPLAY, got {res:?}"
            );
            return;
        }

        let sources = list_video_sources().expect("X11 list_video_sources failed with DISPLAY set");
        assert!(!sources.is_empty(), "expected at least one X11 source");
        let first_monitor = sources
            .iter()
            .find(|s| s.kind == ScreenSourceKind::Monitor && s.width > 0 && s.height > 0)
            .expect("expected at least one valid X11 monitor");

        let cfg = ScreenShareConfig {
            source_id: first_monitor.id.clone(),
            source_kind: ScreenSourceKind::Monitor,
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::None,
        };
        let mut cap = X11ScreenCapture::open(&cfg).expect("X11ScreenCapture::open failed");
        let frame = cap
            .next_video_frame(Duration::from_secs(2))
            .expect("next_video_frame returned error")
            .expect("expected captured X11 frame within 2s");
        assert!(frame.width > 0 && frame.height > 0);
        assert_eq!(
            frame.rgba.len(),
            (frame.width as usize) * (frame.height as usize) * 4
        );
        cap.stop();

        let bad_cfg = ScreenShareConfig {
            source_id: "invalid:source".to_string(),
            source_kind: ScreenSourceKind::Monitor,
            resolution: ScreenResolution::P720,
            fps: ScreenFrameRate::Fps30,
            content_type: ScreenContentType::Smoothness,
            audio_mode: ScreenAudioMode::None,
        };
        match X11ScreenCapture::open(&bad_cfg) {
            Err(MediaEngineError::InvalidArgument(_)) => {}
            Ok(_) => panic!("expected InvalidArgument for garbage source_id, got Ok"),
            Err(other) => {
                panic!("expected InvalidArgument for garbage source_id, got Err({other:?})")
            }
        }
    }
}
