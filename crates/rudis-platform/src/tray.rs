//! Cross-platform system tray integration with graceful degradation.
//!
//! Uses `tray-icon` (`ksni` on Linux without GTK3; native backends on Windows
//! and macOS). In headless mode or when the desktop environment has no status
//! notifier / tray host, [`TrayHandle`] degrades cleanly to an inactive no-op
//! handle without errors or panics.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, mpsc};

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem};
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent, TrayIconId,
};

const SHOW_ITEM_ID: &str = "rudis.tray.show";
const QUIT_ITEM_ID: &str = "rudis.tray.quit";
const SHOW_ITEM_LABEL: &str = "Открыть Rudis";
const QUIT_ITEM_LABEL: &str = "Выйти";
const TRAY_ICON_SIZE: u32 = 32;
const FALLBACK_ICON_SIZE: u32 = 16;
const EMBEDDED_TRAY_ICON_PNG: &[u8] = include_bytes!("../../../assets/icon.png");

type WakeCallback = Arc<dyn Fn() + Send + Sync>;

struct TrayDispatchSlot {
    tx: mpsc::Sender<TrayCommand>,
    icon_id: TrayIconId,
    show_id: MenuId,
    quit_id: MenuId,
    on_wake: Option<WakeCallback>,
}

static TRAY_DISPATCH_SLOT: Mutex<Option<(u64, TrayDispatchSlot)>> = Mutex::new(None);
static TRAY_DISPATCH_INIT: Once = Once::new();
static TRAY_DISPATCH_NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

/// Commands triggered from the system tray icon or its context menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayCommand {
    ShowWindow,
    Quit,
}

/// Handle to the native system tray icon.
///
/// Must be created after the UI event loop has started. When running headless
/// or when the host environment does not support a system tray, the handle
/// stays inactive (`is_active() == false`) and all methods are safe no-ops.
pub struct TrayHandle {
    icon: Option<TrayIcon>,
    base_tooltip: String,
    rx: Option<mpsc::Receiver<TrayCommand>>,
    dispatch_token: Option<u64>,
}

impl Drop for TrayHandle {
    fn drop(&mut self) {
        if let Some(token) = self.dispatch_token.take() {
            clear_dispatch_slot(token);
        }
    }
}

impl TrayHandle {
    /// Creates a system tray icon with the standard Rudis menu
    /// ("Открыть Rudis" / "Выйти").
    ///
    /// Degrades cleanly to an inactive handle in headless mode or when the
    /// platform tray service is unavailable.
    pub fn new(tooltip: impl Into<String>) -> Self {
        Self::new_with_headless(crate::is_headless(), tooltip)
    }

    /// Creates a system tray icon that delivers [`TrayCommand`]s via an internal
    /// channel and invokes `on_wake` whenever a command arrives.
    ///
    /// Degrades cleanly to an inactive handle in headless mode or when the
    /// platform tray service is unavailable.
    pub fn new_with_wake<F>(tooltip: impl Into<String>, on_wake: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::new_with_headless_and_wake(crate::is_headless(), tooltip, on_wake)
    }

    /// Creates an explicitly headless (inactive) tray handle that never touches
    /// the desktop or D-Bus.
    pub fn headless(tooltip: impl Into<String>) -> Self {
        Self::new_with_headless(true, tooltip)
    }

    /// Creates a tray handle honoring an explicit headless override in addition
    /// to the process-wide headless policy.
    pub fn new_with_headless(headless: bool, tooltip: impl Into<String>) -> Self {
        Self::new_internal(headless, tooltip, None)
    }

    /// Creates a wake-enabled tray handle honoring an explicit headless override
    /// in addition to the process-wide headless policy.
    pub fn new_with_headless_and_wake<F>(
        headless: bool,
        tooltip: impl Into<String>,
        on_wake: F,
    ) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        Self::new_internal(headless, tooltip, Some(Arc::new(on_wake)))
    }

    fn inactive(base_tooltip: String) -> Self {
        Self {
            icon: None,
            base_tooltip,
            rx: None,
            dispatch_token: None,
        }
    }

    fn new_internal(
        headless: bool,
        tooltip: impl Into<String>,
        on_wake: Option<WakeCallback>,
    ) -> Self {
        let base_tooltip = tooltip.into();
        if headless || crate::is_headless() {
            return Self::inactive(base_tooltip);
        }

        ensure_tray_trampolines_installed();
        Self::new_active_with_builder(base_tooltip, on_wake, try_build_tray_icon)
    }

    fn new_active_with_builder<B>(
        base_tooltip: String,
        on_wake: Option<WakeCallback>,
        build_icon: B,
    ) -> Self
    where
        B: FnOnce(&str, &TrayIconId, &MenuId, &MenuId) -> Option<TrayIcon>,
    {
        let show_id = MenuId::new(SHOW_ITEM_ID);
        let quit_id = MenuId::new(QUIT_ITEM_ID);
        let token = TRAY_DISPATCH_NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        let icon_id = TrayIconId::new(format!("rudis.tray.icon.{token}"));
        let (tx, rx) = mpsc::channel::<TrayCommand>();
        install_dispatch_slot(
            token,
            TrayDispatchSlot {
                tx,
                icon_id: icon_id.clone(),
                show_id: show_id.clone(),
                quit_id: quit_id.clone(),
                on_wake,
            },
        );

        let icon = build_icon(&base_tooltip, &icon_id, &show_id, &quit_id);
        if icon.is_none() {
            clear_dispatch_slot(token);
            return Self::inactive(base_tooltip);
        }

        Self {
            icon,
            base_tooltip,
            rx: Some(rx),
            dispatch_token: Some(token),
        }
    }

    /// Returns `true` when a live OS tray icon is attached.
    pub fn is_active(&self) -> bool {
        self.icon.is_some()
    }

    /// Polls for the next pending tray command, if any.
    pub fn poll_command(&self) -> Option<TrayCommand> {
        self.rx.as_ref()?.try_recv().ok()
    }

    /// Updates the tray tooltip text when active.
    pub fn set_tooltip(&self, tooltip: &str) {
        if let Some(icon) = &self.icon {
            let _ = icon.set_tooltip(Some(tooltip));
        }
    }

    /// Reflects an unread message counter in the tray tooltip when active.
    pub fn set_unread_badge(&self, count: u32) {
        if self.icon.is_none() {
            return;
        }
        if count == 0 {
            self.set_tooltip(&self.base_tooltip);
        } else {
            let label = format!("{} ({count})", self.base_tooltip);
            self.set_tooltip(&label);
        }
    }
}

fn ensure_tray_trampolines_installed() {
    TRAY_DISPATCH_INIT.call_once(|| {
        MenuEvent::set_event_handler(Some(Arc::new(dispatch_menu_event)));
        TrayIconEvent::set_event_handler(Some(dispatch_tray_icon_event));
    });
}

fn install_dispatch_slot(token: u64, slot: TrayDispatchSlot) {
    let mut guard = TRAY_DISPATCH_SLOT
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    *guard = Some((token, slot));
}

fn clear_dispatch_slot(token: u64) {
    let mut guard = TRAY_DISPATCH_SLOT
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if guard.as_ref().is_some_and(|(stored, _)| *stored == token) {
        *guard = None;
    }
}

fn dispatch_menu_event(event: MenuEvent) {
    let on_wake = {
        let guard = TRAY_DISPATCH_SLOT
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        guard.as_ref().and_then(|(_, slot)| {
            let cmd = map_menu_event(&event, &slot.show_id, &slot.quit_id)?;
            if slot.tx.send(cmd).is_ok() {
                slot.on_wake.clone()
            } else {
                None
            }
        })
    };
    if let Some(wake) = on_wake {
        wake();
    }
}

fn dispatch_tray_icon_event(event: TrayIconEvent) {
    let on_wake = {
        let guard = TRAY_DISPATCH_SLOT
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        guard.as_ref().and_then(|(_, slot)| {
            let cmd = map_tray_icon_event(&event, &slot.icon_id)?;
            if slot.tx.send(cmd).is_ok() {
                slot.on_wake.clone()
            } else {
                None
            }
        })
    };
    if let Some(wake) = on_wake {
        wake();
    }
}

fn map_menu_event(event: &MenuEvent, show_id: &MenuId, quit_id: &MenuId) -> Option<TrayCommand> {
    if event.id == *show_id {
        Some(TrayCommand::ShowWindow)
    } else if event.id == *quit_id {
        Some(TrayCommand::Quit)
    } else {
        None
    }
}

fn map_tray_icon_event(event: &TrayIconEvent, icon_id: &TrayIconId) -> Option<TrayCommand> {
    if event.id() == icon_id && is_activate_event(event) {
        Some(TrayCommand::ShowWindow)
    } else {
        None
    }
}

fn is_activate_event(event: &TrayIconEvent) -> bool {
    matches!(
        event,
        TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } | TrayIconEvent::DoubleClick {
            button: MouseButton::Left,
            ..
        }
    )
}

fn try_build_tray_icon(
    tooltip: &str,
    icon_id: &TrayIconId,
    show_id: &MenuId,
    quit_id: &MenuId,
) -> Option<TrayIcon> {
    let icon = build_default_icon()?;
    let menu = Menu::new();
    let show_item = MenuItem::with_id(show_id.clone(), SHOW_ITEM_LABEL, true, None);
    let quit_item = MenuItem::with_id(quit_id.clone(), QUIT_ITEM_LABEL, true, None);
    menu.append(&show_item).ok()?;
    menu.append(&quit_item).ok()?;

    TrayIconBuilder::new()
        .with_id(icon_id.clone())
        .with_tooltip(tooltip)
        .with_icon(icon)
        .with_menu(Box::new(menu))
        .build()
        .ok()
}

fn decode_embedded_tray_icon_rgba() -> Option<(Vec<u8>, u32, u32)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(EMBEDDED_TRAY_ICON_PNG));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let buf_size = reader.output_buffer_size()?;
    let mut raw = vec![0u8; buf_size];
    let info = reader.next_frame(&mut raw).ok()?;
    let width = info.width;
    let height = info.height;
    if width == 0 || height == 0 {
        return None;
    }

    let pixel_count = (width as usize).checked_mul(height as usize)?;
    let rgba = match info.color_type {
        png::ColorType::Rgba => {
            let expected = pixel_count.checked_mul(4)?;
            raw.get(..expected)?.to_vec()
        }
        png::ColorType::Rgb => {
            let expected = pixel_count.checked_mul(3)?;
            let src = raw.get(..expected)?;
            let mut out = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for chunk in src.as_chunks::<3>().0 {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 0xFF]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let expected = pixel_count.checked_mul(2)?;
            let src = raw.get(..expected)?;
            let mut out = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for chunk in src.as_chunks::<2>().0 {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let src = raw.get(..pixel_count)?;
            let mut out = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for &g in src {
                out.extend_from_slice(&[g, g, g, 0xFF]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };

    let scaled = downscale_rgba_box(&rgba, width, height, TRAY_ICON_SIZE, TRAY_ICON_SIZE)?;
    Some((scaled, TRAY_ICON_SIZE, TRAY_ICON_SIZE))
}

fn downscale_rgba_box(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Option<Vec<u8>> {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return None;
    }
    let src_w_usize = src_w as usize;
    let src_h_usize = src_h as usize;
    let expected_src = src_w_usize.checked_mul(src_h_usize)?.checked_mul(4)?;
    if src.len() < expected_src {
        return None;
    }

    let out_len = (dst_w as usize)
        .checked_mul(dst_h as usize)?
        .checked_mul(4)?;
    let mut out = Vec::with_capacity(out_len);

    for dy in 0..dst_h {
        let y0 = (u64::from(dy) * u64::from(src_h) / u64::from(dst_h)) as usize;
        let y1 = ((u64::from(dy) + 1) * u64::from(src_h)).div_ceil(u64::from(dst_h)) as usize;
        let y1 = y1.max(y0.saturating_add(1)).min(src_h_usize);

        for dx in 0..dst_w {
            let x0 = (u64::from(dx) * u64::from(src_w) / u64::from(dst_w)) as usize;
            let x1 = ((u64::from(dx) + 1) * u64::from(src_w)).div_ceil(u64::from(dst_w)) as usize;
            let x1 = x1.max(x0.saturating_add(1)).min(src_w_usize);

            let mut sum_r: u64 = 0;
            let mut sum_g: u64 = 0;
            let mut sum_b: u64 = 0;
            let mut sum_a: u64 = 0;
            let mut count: u64 = 0;

            for sy in y0..y1 {
                let row_offset = sy * src_w_usize;
                for sx in x0..x1 {
                    let idx = (row_offset + sx) * 4;
                    if let Some(px) = src.get(idx..idx + 4) {
                        let a = u64::from(px[3]);
                        sum_r += u64::from(px[0]) * a;
                        sum_g += u64::from(px[1]) * a;
                        sum_b += u64::from(px[2]) * a;
                        sum_a += a;
                        count += 1;
                    }
                }
            }

            if count == 0 || sum_a == 0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let a = ((sum_a + count / 2) / count).min(255) as u8;
                let r = ((sum_r + sum_a / 2) / sum_a).min(255) as u8;
                let g = ((sum_g + sum_a / 2) / sum_a).min(255) as u8;
                let b = ((sum_b + sum_a / 2) / sum_a).min(255) as u8;
                out.extend_from_slice(&[r, g, b, a]);
            }
        }
    }

    Some(out)
}

fn build_fallback_icon() -> Option<Icon> {
    let size = FALLBACK_ICON_SIZE as usize;
    let mut rgba = Vec::with_capacity(size * size * 4);
    for y in 0..size {
        for x in 0..size {
            let border = x == 0 || y == 0 || x + 1 == size || y + 1 == size;
            if border {
                rgba.extend_from_slice(&[0x1E, 0x22, 0x2A, 0xFF]);
            } else {
                rgba.extend_from_slice(&[0x58, 0x65, 0xF2, 0xFF]);
            }
        }
    }
    Icon::from_rgba(rgba, FALLBACK_ICON_SIZE, FALLBACK_ICON_SIZE).ok()
}

fn build_default_icon() -> Option<Icon> {
    if let Some((rgba, width, height)) = decode_embedded_tray_icon_rgba()
        && let Ok(icon) = Icon::from_rgba(rgba, width, height)
    {
        return Some(icon);
    }
    build_fallback_icon()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Weak;
    use std::sync::atomic::AtomicUsize;

    static TEST_SLOT_LOCK: Mutex<()> = Mutex::new(());

    fn left_click_event_with_id(id: &str) -> TrayIconEvent {
        TrayIconEvent::Click {
            id: TrayIconId::new(id),
            position: tray_icon::dpi::PhysicalPosition::new(0.0, 0.0),
            rect: tray_icon::Rect::default(),
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            activation_token: None,
        }
    }

    fn left_click_event() -> TrayIconEvent {
        left_click_event_with_id("rudis")
    }

    fn right_click_event() -> TrayIconEvent {
        TrayIconEvent::Click {
            id: TrayIconId::new("rudis"),
            position: tray_icon::dpi::PhysicalPosition::new(0.0, 0.0),
            rect: tray_icon::Rect::default(),
            button: MouseButton::Right,
            button_state: MouseButtonState::Up,
            activation_token: None,
        }
    }

    fn make_test_tray_with_slot(on_wake: Option<WakeCallback>) -> (TrayHandle, u64) {
        let show_id = MenuId::new(SHOW_ITEM_ID);
        let quit_id = MenuId::new(QUIT_ITEM_ID);
        let token = TRAY_DISPATCH_NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel::<TrayCommand>();
        install_dispatch_slot(
            token,
            TrayDispatchSlot {
                tx,
                icon_id: TrayIconId::new("rudis"),
                show_id,
                quit_id,
                on_wake,
            },
        );
        let tray = TrayHandle {
            icon: None,
            base_tooltip: "Rudis".to_string(),
            rx: Some(rx),
            dispatch_token: Some(token),
        };
        (tray, token)
    }

    #[test]
    fn default_icon_builds_valid_rgba() {
        assert!(build_default_icon().is_some());
    }

    #[test]
    fn embedded_tray_icon_decodes_to_non_placeholder_32x32_rgba() {
        let (rgba, width, height) =
            decode_embedded_tray_icon_rgba().expect("embedded assets/icon.png should decode");
        assert_eq!(width, TRAY_ICON_SIZE);
        assert_eq!(height, TRAY_ICON_SIZE);
        assert_eq!(
            rgba.len(),
            (TRAY_ICON_SIZE as usize) * (TRAY_ICON_SIZE as usize) * 4
        );

        let has_opaque = rgba.as_chunks::<4>().0.iter().any(|px| px[3] > 0);
        assert!(has_opaque, "decoded tray icon should have visible pixels");

        let placeholder_fill = [0x58, 0x65, 0xF2, 0xFF];
        let placeholder_border = [0x1E, 0x22, 0x2A, 0xFF];
        let is_placeholder_only = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| *px == placeholder_fill || *px == placeholder_border);
        assert!(
            !is_placeholder_only,
            "decoded tray icon must not be the blue square placeholder"
        );
    }

    #[test]
    fn headless_tray_is_inactive_and_noop() {
        let tray = TrayHandle::headless("Rudis");
        assert!(!tray.is_active());
        assert_eq!(tray.poll_command(), None);
        tray.set_tooltip("Rudis");
        tray.set_unread_badge(3);
        tray.set_unread_badge(0);
    }

    #[test]
    fn headless_tray_with_wake_is_inactive_and_never_wakes() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let tray = TrayHandle::new_with_headless_and_wake(true, "Rudis", move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        });
        assert!(!tray.is_active());
        assert_eq!(tray.poll_command(), None);
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn dispatch_trampolines_deliver_commands_and_invoke_wake() {
        let _guard = TEST_SLOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let (tray, _token) = make_test_tray_with_slot(Some(Arc::new(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        })));

        dispatch_menu_event(MenuEvent {
            id: MenuId::new(SHOW_ITEM_ID),
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert_eq!(tray.poll_command(), Some(TrayCommand::ShowWindow));

        dispatch_menu_event(MenuEvent {
            id: MenuId::new(QUIT_ITEM_ID),
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        assert_eq!(tray.poll_command(), Some(TrayCommand::Quit));

        dispatch_menu_event(MenuEvent {
            id: MenuId::new("rudis.tray.unknown"),
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        assert_eq!(tray.poll_command(), None);

        dispatch_tray_icon_event(left_click_event());
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
        assert_eq!(tray.poll_command(), Some(TrayCommand::ShowWindow));

        dispatch_tray_icon_event(right_click_event());
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
        assert_eq!(tray.poll_command(), None);

        dispatch_tray_icon_event(left_click_event_with_id("rudis.stale"));
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
        assert_eq!(tray.poll_command(), None);
    }

    #[test]
    fn recreating_tray_replaces_slot_drops_old_wake_and_preserves_new_slot_on_old_clear() {
        let _guard = TEST_SLOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let wakes1 = Arc::new(AtomicUsize::new(0));
        let wakes1_cb = Arc::clone(&wakes1);
        let sentinel1 = Arc::new(());
        let weak_sentinel1: Weak<()> = Arc::downgrade(&sentinel1);
        let (tray1, token1) = make_test_tray_with_slot(Some(Arc::new(move || {
            let _keep = &sentinel1;
            wakes1_cb.fetch_add(1, Ordering::SeqCst);
        })));

        dispatch_tray_icon_event(left_click_event());
        assert_eq!(wakes1.load(Ordering::SeqCst), 1);
        assert_eq!(tray1.poll_command(), Some(TrayCommand::ShowWindow));
        assert!(weak_sentinel1.upgrade().is_some());

        // Replace slot 1 with slot 2 before dropping tray1.
        let wakes2 = Arc::new(AtomicUsize::new(0));
        let wakes2_cb = Arc::clone(&wakes2);
        let sentinel2 = Arc::new(());
        let weak_sentinel2: Weak<()> = Arc::downgrade(&sentinel2);
        let (tray2, _token2) = make_test_tray_with_slot(Some(Arc::new(move || {
            let _keep = &sentinel2;
            wakes2_cb.fetch_add(1, Ordering::SeqCst);
        })));

        // Slot 1 and its wake closure must be released immediately on replacement.
        assert!(weak_sentinel1.upgrade().is_none());
        assert!(weak_sentinel2.upgrade().is_some());

        // Dropping tray1 and clearing token1 must NOT clobber slot 2.
        drop(tray1);
        clear_dispatch_slot(token1);

        dispatch_menu_event(MenuEvent {
            id: MenuId::new(QUIT_ITEM_ID),
        });
        dispatch_tray_icon_event(left_click_event());
        assert_eq!(wakes1.load(Ordering::SeqCst), 1);
        assert_eq!(wakes2.load(Ordering::SeqCst), 2);
        assert_eq!(tray2.poll_command(), Some(TrayCommand::Quit));
        assert_eq!(tray2.poll_command(), Some(TrayCommand::ShowWindow));

        // Dropping tray2 clears slot 2 and releases its wake closure.
        drop(tray2);
        assert!(weak_sentinel2.upgrade().is_none());
        assert!(
            TRAY_DISPATCH_SLOT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
        );
    }

    #[test]
    fn failed_icon_build_clears_dispatch_slot_and_drops_wake() {
        let _guard = TEST_SLOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        let sentinel = Arc::new(());
        let weak_sentinel: Weak<()> = Arc::downgrade(&sentinel);

        let tray = TrayHandle::new_active_with_builder(
            "Rudis".to_string(),
            Some(Arc::new(move || {
                let _keep = &sentinel;
                wakes_cb.fetch_add(1, Ordering::SeqCst);
            })),
            |_, _, _, _| None,
        );

        assert!(!tray.is_active());
        assert_eq!(tray.poll_command(), None);
        assert!(weak_sentinel.upgrade().is_none());
        assert!(
            TRAY_DISPATCH_SLOT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
        );

        dispatch_menu_event(MenuEvent {
            id: MenuId::new(SHOW_ITEM_ID),
        });
        assert_eq!(wakes.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn wake_callback_can_clear_slot_without_deadlock() {
        let _guard = TEST_SLOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let token_holder = Arc::new(AtomicU64::new(0));
        let token_holder_cb = Arc::clone(&token_holder);
        let (tray, token) = make_test_tray_with_slot(Some(Arc::new(move || {
            let t = token_holder_cb.load(Ordering::SeqCst);
            clear_dispatch_slot(t);
        })));
        token_holder.store(token, Ordering::SeqCst);

        dispatch_menu_event(MenuEvent {
            id: MenuId::new(SHOW_ITEM_ID),
        });
        assert_eq!(tray.poll_command(), Some(TrayCommand::ShowWindow));
        assert!(
            TRAY_DISPATCH_SLOT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_none()
        );
    }
}
