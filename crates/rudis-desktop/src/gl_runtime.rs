use glutin::config::{Config, ConfigTemplateBuilder, GlConfig};
use glutin::context::{
    ContextApi, ContextAttributes, ContextAttributesBuilder, GlContext, GlProfile,
    NotCurrentContext, NotCurrentGlContext, PossiblyCurrentContext, Priority, Version,
};
use glutin::display::{Display, DisplayApiPreference, GetGlDisplay, GlDisplay};
use glutin::surface::{GlSurface, Surface, SwapInterval, WindowSurface};
use rudis_gl::GlExecutor;
use rudis_platform::{
    CURRENT_PLATFORM, PlatformKind, WindowHost, WindowState, apply_window_attributes,
};
use std::cmp::Reverse;
use std::ffi::CString;
use std::num::NonZeroU32;
use std::sync::Arc;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event_loop::ActiveEventLoop;
use winit::raw_window_handle::{HasDisplayHandle, RawWindowHandle};
use winit::window::{Icon, Theme, Window, WindowAttributes};

const MIN_VISIBLE_OVERLAP_W: i64 = 80;
const MIN_VISIBLE_OVERLAP_H: i64 = 40;
const MIN_RESTORED_WINDOW_WIDTH: u32 = 480;
const MIN_RESTORED_WINDOW_HEIGHT: u32 = 360;
const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/icon.png");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GlContextPlan {
    Desktop { major: u8, minor: u8 },
    Gles { major: u8, minor: u8 },
}

impl GlContextPlan {
    pub(crate) fn label(self) -> String {
        match self {
            Self::Desktop { major, minor } => format!("OpenGL {major}.{minor} Core"),
            Self::Gles { major, minor } => format!("OpenGL ES {major}.{minor}"),
        }
    }

    fn attributes(
        self,
        raw_window_handle: RawWindowHandle,
        priority_request: GlContextPriorityRequest,
    ) -> ContextAttributes {
        let version = match self {
            Self::Desktop { major, minor } | Self::Gles { major, minor } => {
                Version::new(major, minor)
            }
        };
        let builder = match self {
            Self::Desktop { .. } => ContextAttributesBuilder::new()
                .with_profile(GlProfile::Core)
                .with_context_api(ContextApi::OpenGl(Some(version))),
            Self::Gles { .. } => {
                ContextAttributesBuilder::new().with_context_api(ContextApi::Gles(Some(version)))
            }
        };
        let builder = match priority_request {
            GlContextPriorityRequest::Default => builder,
            GlContextPriorityRequest::High => builder.with_priority(Priority::High),
        };
        builder.build(Some(raw_window_handle))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GlContextPriorityRequest {
    Default,
    High,
}

impl GlContextPriorityRequest {
    fn label(self) -> &'static str {
        match self {
            Self::Default => "default priority",
            Self::High => "High priority",
        }
    }
}

pub(crate) fn gl_context_plans(platform: PlatformKind) -> &'static [GlContextPlan] {
    const MACOS: &[GlContextPlan] = &[GlContextPlan::Desktop { major: 4, minor: 1 }];
    const WINDOWS: &[GlContextPlan] = &[
        GlContextPlan::Desktop { major: 4, minor: 1 },
        GlContextPlan::Desktop { major: 3, minor: 3 },
    ];
    const LINUX: &[GlContextPlan] = &[
        GlContextPlan::Desktop { major: 4, minor: 1 },
        GlContextPlan::Desktop { major: 3, minor: 3 },
        GlContextPlan::Gles { major: 3, minor: 0 },
    ];
    match platform {
        PlatformKind::Macos => MACOS,
        PlatformKind::Windows => WINDOWS,
        PlatformKind::Linux | PlatformKind::Other => LINUX,
    }
}

fn gl_context_priority_requests(platform: PlatformKind) -> &'static [GlContextPriorityRequest] {
    const LINUX: &[GlContextPriorityRequest] = &[
        GlContextPriorityRequest::High,
        GlContextPriorityRequest::Default,
    ];
    const DEFAULT: &[GlContextPriorityRequest] = &[GlContextPriorityRequest::Default];
    match platform {
        PlatformKind::Linux => LINUX,
        PlatformKind::Windows | PlatformKind::Macos | PlatformKind::Other => DEFAULT,
    }
}

pub(crate) fn gl_context_attempts(
    platform: PlatformKind,
) -> impl Iterator<Item = (GlContextPlan, GlContextPriorityRequest)> {
    let priorities = gl_context_priority_requests(platform);
    gl_context_plans(platform)
        .iter()
        .copied()
        .flat_map(move |plan| {
            priorities
                .iter()
                .copied()
                .map(move |priority| (plan, priority))
        })
}

pub(crate) fn gpu_priority_label(priority: Priority) -> &'static str {
    match priority {
        Priority::Low => "Low",
        Priority::Medium => "Medium",
        Priority::High => "High",
        Priority::Realtime => "Realtime",
    }
}

pub(crate) fn framebuffer_config_rank(
    hardware_accelerated: bool,
    num_samples: u8,
) -> (bool, Reverse<u8>) {
    (hardware_accelerated, Reverse(num_samples))
}

pub(crate) fn pick_best_config<T, F>(configs: impl IntoIterator<Item = T>, mut rank: F) -> Option<T>
where
    F: FnMut(&T) -> (bool, Reverse<u8>),
{
    configs.into_iter().max_by_key(|config| rank(config))
}

pub(crate) fn blocking_swap_interval() -> SwapInterval {
    SwapInterval::Wait(NonZeroU32::MIN)
}

/// Field drop order is critical on Wayland + NVIDIA EGL:
/// `executor` (GL objects) -> `context` (unbind + destroy EGLContext) ->
/// `surface` (eglDestroySurface while wl_surface is alive) -> `_config` -> `window`.
pub(crate) struct BootstrappedWindow {
    pub executor: GlExecutor,
    pub context: PossiblyCurrentContext,
    pub surface: Surface<WindowSurface>,
    pub _config: Config,
    pub window: Arc<WindowHost>,
    pub requested_context: String,
}

fn decode_icon_png(bytes: &[u8]) -> Option<Icon> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let buf_size = reader.output_buffer_size()?;
    let mut buf = vec![0u8; buf_size];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let pixel_count = (info.width as usize).checked_mul(info.height as usize)?;
    let rgba = match info.color_type {
        png::ColorType::Rgba => raw.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for chunk in raw.as_chunks::<3>().0 {
                out.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for &v in raw {
                out.extend_from_slice(&[v, v, v, 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(pixel_count.checked_mul(4)?);
            for chunk in raw.as_chunks::<2>().0 {
                out.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };
    Icon::from_rgba(rgba, info.width, info.height).ok()
}

fn load_window_icon() -> Option<Icon> {
    decode_icon_png(APP_ICON_PNG)
}

fn monitor_overlap(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    monitor: (i32, i32, u32, u32),
) -> Option<(i64, i64)> {
    let (mx, my, mw, mh) = monitor;
    let wx1 = i64::from(x);
    let wy1 = i64::from(y);
    let wx2 = wx1.saturating_add(i64::from(width));
    let wy2 = wy1.saturating_add(i64::from(height));
    let mx1 = i64::from(mx);
    let my1 = i64::from(my);
    let mx2 = mx1.saturating_add(i64::from(mw));
    let my2 = my1.saturating_add(i64::from(mh));
    let overlap_w = wx2.min(mx2) - wx1.max(mx1);
    let overlap_h = wy2.min(my2) - wy1.max(my1);
    if overlap_w >= MIN_VISIBLE_OVERLAP_W && overlap_h >= MIN_VISIBLE_OVERLAP_H {
        Some((overlap_w, overlap_h))
    } else {
        None
    }
}

pub(crate) fn is_window_rect_visible_on_monitors(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    monitors: &[(i32, i32, u32, u32)],
) -> bool {
    monitors
        .iter()
        .copied()
        .any(|monitor| monitor_overlap(x, y, width, height, monitor).is_some())
}

fn clamp_size_to_monitor(width: u32, height: u32, monitor: (i32, i32, u32, u32)) -> (u32, u32) {
    let (_, _, mw, mh) = monitor;
    let clamped_w = if mw > 0 {
        width.clamp(MIN_RESTORED_WINDOW_WIDTH.min(mw), mw)
    } else {
        width
    };
    let clamped_h = if mh > 0 {
        height.clamp(MIN_RESTORED_WINDOW_HEIGHT.min(mh), mh)
    } else {
        height
    };
    (clamped_w, clamped_h)
}

pub(crate) fn resolve_restored_window_geometry(
    state: &WindowState,
    monitors: &[(i32, i32, u32, u32)],
) -> (u32, u32, Option<(i32, i32)>) {
    let fallback_monitor = monitors
        .iter()
        .copied()
        .find(|&(mx, my, _, _)| mx == 0 && my == 0)
        .or_else(|| monitors.first().copied());

    let matched_monitor = state.x.zip(state.y).and_then(|(x, y)| {
        monitors
            .iter()
            .copied()
            .filter_map(|monitor| {
                let (ow, oh) = monitor_overlap(x, y, state.width, state.height, monitor)?;
                Some((monitor, ow.saturating_mul(oh)))
            })
            .max_by_key(|&(_, area)| area)
            .map(|(monitor, _)| (monitor, (x, y)))
    });

    match matched_monitor {
        Some((monitor, (x, y))) => {
            let (clamped_w, clamped_h) = clamp_size_to_monitor(state.width, state.height, monitor);
            let pos = is_window_rect_visible_on_monitors(x, y, clamped_w, clamped_h, monitors)
                .then_some((x, y));
            (clamped_w, clamped_h, pos)
        }
        None => {
            let (clamped_w, clamped_h) = match fallback_monitor {
                Some(monitor) => clamp_size_to_monitor(state.width, state.height, monitor),
                None => (state.width, state.height),
            };
            (clamped_w, clamped_h, None)
        }
    }
}

pub(crate) fn should_defer_initial_reveal(platform: PlatformKind) -> bool {
    matches!(platform, PlatformKind::Windows)
}

fn build_window_attributes(
    event_loop: &ActiveEventLoop,
    title: &str,
    width: f64,
    height: f64,
    saved_state: Option<&WindowState>,
) -> WindowAttributes {
    let defer_reveal = should_defer_initial_reveal(CURRENT_PLATFORM);
    let mut attributes = Window::default_attributes()
        .with_title(title)
        .with_transparent(false)
        .with_theme(Some(Theme::Dark))
        .with_window_icon(load_window_icon());
    if defer_reveal {
        attributes = attributes.with_visible(false);
    }
    if let Some(state) = saved_state {
        let monitors: Vec<(i32, i32, u32, u32)> = event_loop
            .available_monitors()
            .map(|m| {
                let pos = m.position();
                let size = m.size();
                (pos.x, pos.y, size.width, size.height)
            })
            .collect();
        let (clamped_w, clamped_h, restored_pos) =
            resolve_restored_window_geometry(state, &monitors);
        attributes = attributes.with_inner_size(PhysicalSize::new(clamped_w, clamped_h));
        if !defer_reveal {
            attributes = attributes.with_maximized(state.maximized);
        }
        if let Some((x, y)) = restored_pos {
            attributes = attributes.with_position(PhysicalPosition::new(x, y));
        }
    } else {
        attributes = attributes.with_inner_size(LogicalSize::new(width, height));
    }
    apply_window_attributes(attributes)
}

fn create_not_current_context(
    gl_config: &Config,
    raw_window_handle: RawWindowHandle,
) -> Result<(NotCurrentContext, String), String> {
    let display = gl_config.display();
    let mut errors = Vec::new();
    for (plan, priority_request) in gl_context_attempts(CURRENT_PLATFORM) {
        let attributes = plan.attributes(raw_window_handle, priority_request);
        match unsafe { display.create_context(gl_config, &attributes) } {
            Ok(context) => return Ok((context, plan.label())),
            Err(error) => errors.push(format!(
                "{} / {}: {error}",
                plan.label(),
                priority_request.label()
            )),
        }
    }
    Err(format!(
        "Rudis failed to create a supported graphics context:\n{}",
        errors.join("\n")
    ))
}

fn create_surface_and_context(
    gl_config: &Config,
    window: &Window,
    raw_window_handle: RawWindowHandle,
    not_current_context: NotCurrentContext,
) -> Result<(Surface<WindowSurface>, PossiblyCurrentContext), String> {
    let size = window.inner_size();
    let attributes = glutin::surface::SurfaceAttributesBuilder::<WindowSurface>::new().build(
        raw_window_handle,
        NonZeroU32::new(size.width.max(1)).unwrap_or(NonZeroU32::MIN),
        NonZeroU32::new(size.height.max(1)).unwrap_or(NonZeroU32::MIN),
    );
    let display = gl_config.display();
    let surface = unsafe { display.create_window_surface(gl_config, &attributes) }
        .map_err(|error| format!("window surface creation failed: {error}"))?;
    let context = not_current_context
        .make_current(&surface)
        .map_err(|error| format!("making OpenGL context current failed: {error}"))?;
    let _ = surface.set_swap_interval(&context, blocking_swap_interval());
    Ok((surface, context))
}

fn create_gl_executor(gl_config: &Config) -> Result<GlExecutor, String> {
    let display = gl_config.display();
    GlExecutor::from_loader(|symbol| {
        CString::new(symbol)
            .map(|symbol| display.get_proc_address(symbol.as_c_str()))
            .unwrap_or(std::ptr::null())
    })
}

pub(crate) fn bootstrap(
    event_loop: &ActiveEventLoop,
    title: &str,
    width: f64,
    height: f64,
    saved_state: Option<&WindowState>,
) -> Result<BootstrappedWindow, String> {
    let template = ConfigTemplateBuilder::new()
        .with_transparency(false)
        .with_depth_size(0)
        .with_stencil_size(0);
    let window_attributes = build_window_attributes(event_loop, title, width, height, saved_state);

    #[cfg(target_os = "windows")]
    let (window, gl_config) = {
        let window = event_loop
            .create_window(window_attributes)
            .map_err(|error| format!("window creation failed: {error}"))?;
        let raw_window_handle = winit::raw_window_handle::HasWindowHandle::window_handle(&window)
            .ok()
            .map(|handle| handle.as_raw());
        let raw_display_handle = event_loop
            .display_handle()
            .map_err(|error| format!("display handle is unavailable: {error}"))?
            .as_raw();
        let gl_display = unsafe {
            Display::new(
                raw_display_handle,
                DisplayApiPreference::WglThenEgl(raw_window_handle),
            )
        }
        .map_err(|error| format!("display creation failed: {error}"))?;
        let template = if let Some(raw_window_handle) = raw_window_handle {
            template.compatible_with_native_window(raw_window_handle)
        } else {
            template
        };
        let configs = unsafe { gl_display.find_configs(template.build()) }
            .map_err(|error| format!("OpenGL framebuffer config lookup failed: {error}"))?;
        let gl_config = pick_best_config(configs, |config| {
            framebuffer_config_rank(config.hardware_accelerated(), config.num_samples())
        })
        .ok_or_else(|| "no OpenGL framebuffer configuration is available".to_string())?;
        (window, gl_config)
    };

    #[cfg(not(target_os = "windows"))]
    let (window, gl_config) = {
        let raw_display_handle = event_loop
            .display_handle()
            .map_err(|error| format!("display handle is unavailable: {error}"))?
            .as_raw();
        #[cfg(target_os = "linux")]
        let preference = DisplayApiPreference::GlxThenEgl(Box::new(
            winit::platform::x11::register_xlib_error_hook,
        ));
        #[cfg(target_os = "macos")]
        let preference = DisplayApiPreference::Cgl;
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let preference = DisplayApiPreference::Egl;

        let gl_display = unsafe { Display::new(raw_display_handle, preference) }
            .map_err(|error| format!("display creation failed: {error}"))?;
        let configs = unsafe { gl_display.find_configs(template.build()) }
            .map_err(|error| format!("OpenGL framebuffer config lookup failed: {error}"))?;
        let gl_config = pick_best_config(configs, |config| {
            framebuffer_config_rank(config.hardware_accelerated(), config.num_samples())
        })
        .ok_or_else(|| "no OpenGL framebuffer configuration is available".to_string())?;
        let window = glutin_winit::finalize_window(event_loop, window_attributes, &gl_config)
            .map_err(|error| format!("window creation failed: {error}"))?;
        (window, gl_config)
    };

    let window = WindowHost::Native(Arc::new(window));
    window.set_ime_allowed(true);

    let raw_window_handle = window
        .window_handle()
        .map_err(|error| format!("window handle is unavailable: {error}"))?
        .as_raw();
    let (not_current_context, requested_plan) =
        create_not_current_context(&gl_config, raw_window_handle)?;
    let native_window = window
        .native()
        .ok_or_else(|| "native window is unavailable".to_string())?;
    let (surface, context) = create_surface_and_context(
        &gl_config,
        native_window,
        raw_window_handle,
        not_current_context,
    )?;
    let requested_context = format!(
        "{requested_plan} / GPU priority {}",
        gpu_priority_label(context.priority())
    );

    let executor = create_gl_executor(&gl_config)
        .map_err(|error| format!("Rudis GL executor initialization failed: {error}"))?;

    Ok(BootstrappedWindow {
        window: Arc::new(window),
        _config: gl_config,
        context,
        surface,
        executor,
        requested_context,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        APP_ICON_PNG, GlContextPlan, GlContextPriorityRequest, blocking_swap_interval,
        decode_icon_png, framebuffer_config_rank, gl_context_attempts, gl_context_plans,
        gpu_priority_label, is_window_rect_visible_on_monitors, pick_best_config,
        resolve_restored_window_geometry, should_defer_initial_reveal,
    };
    use glutin::context::Priority;
    use glutin::surface::SwapInterval;
    use rudis_platform::{PlatformKind, WindowState};
    use std::num::NonZeroU32;

    #[test]
    fn framebuffer_config_rank_prefers_hardware_then_minimum_samples() {
        assert!(framebuffer_config_rank(true, 0) > framebuffer_config_rank(true, 8));
        assert!(framebuffer_config_rank(true, 8) > framebuffer_config_rank(false, 0));
        assert!(framebuffer_config_rank(false, 0) > framebuffer_config_rank(false, 8));
    }

    #[test]
    fn pick_best_config_handles_empty_and_ranked_iterators() {
        assert_eq!(
            pick_best_config(std::iter::empty::<(bool, u8)>(), |(hw, samples)| {
                framebuffer_config_rank(*hw, *samples)
            }),
            None
        );

        let configs = [(false, 0), (true, 8), (true, 2), (false, 4)];
        assert_eq!(
            pick_best_config(configs, |(hw, samples)| {
                framebuffer_config_rank(*hw, *samples)
            }),
            Some((true, 2))
        );
    }

    #[test]
    fn graphics_context_plan_is_platform_specific() {
        assert_eq!(
            gl_context_plans(PlatformKind::Macos),
            &[GlContextPlan::Desktop { major: 4, minor: 1 }]
        );
        assert_eq!(
            gl_context_plans(PlatformKind::Windows),
            &[
                GlContextPlan::Desktop { major: 4, minor: 1 },
                GlContextPlan::Desktop { major: 3, minor: 3 },
            ]
        );
        assert_eq!(
            gl_context_plans(PlatformKind::Linux),
            &[
                GlContextPlan::Desktop { major: 4, minor: 1 },
                GlContextPlan::Desktop { major: 3, minor: 3 },
                GlContextPlan::Gles { major: 3, minor: 0 },
            ]
        );
    }

    #[test]
    fn linux_priority_fallback_stays_within_each_graphics_plan() {
        let attempts = gl_context_attempts(PlatformKind::Linux)
            .take(4)
            .collect::<Vec<_>>();
        assert_eq!(
            attempts,
            [
                (
                    GlContextPlan::Desktop { major: 4, minor: 1 },
                    GlContextPriorityRequest::High,
                ),
                (
                    GlContextPlan::Desktop { major: 4, minor: 1 },
                    GlContextPriorityRequest::Default,
                ),
                (
                    GlContextPlan::Desktop { major: 3, minor: 3 },
                    GlContextPriorityRequest::High,
                ),
                (
                    GlContextPlan::Desktop { major: 3, minor: 3 },
                    GlContextPriorityRequest::Default,
                ),
            ]
        );
    }

    #[test]
    fn non_linux_context_attempts_do_not_request_explicit_high_priority() {
        for platform in [
            PlatformKind::Windows,
            PlatformKind::Macos,
            PlatformKind::Other,
        ] {
            assert!(
                gl_context_attempts(platform)
                    .all(|(_, priority)| priority == GlContextPriorityRequest::Default)
            );
        }
    }

    #[test]
    fn graphics_priority_diagnostics_distinguish_assigned_priority() {
        assert_eq!(gpu_priority_label(Priority::High), "High");
        assert_eq!(gpu_priority_label(Priority::Medium), "Medium");
    }

    #[test]
    fn swap_policy_is_blocking_for_all_window_backends() {
        assert_eq!(
            blocking_swap_interval(),
            SwapInterval::Wait(NonZeroU32::MIN)
        );
    }

    #[test]
    fn macos_never_falls_back_to_gles_or_legacy_opengl() {
        let plans = gl_context_plans(PlatformKind::Macos);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].label(), "OpenGL 4.1 Core");
    }

    #[test]
    fn windows_fallback_stays_within_supported_desktop_gl() {
        let labels = gl_context_plans(PlatformKind::Windows)
            .iter()
            .copied()
            .map(GlContextPlan::label)
            .collect::<Vec<_>>();
        assert_eq!(labels, ["OpenGL 4.1 Core", "OpenGL 3.3 Core"]);
    }

    #[test]
    fn embedded_app_icon_decodes_to_winit_icon() {
        assert!(
            decode_icon_png(APP_ICON_PNG).is_some(),
            "assets/icon.png must decode into a valid winit::window::Icon"
        );
    }

    #[test]
    fn window_rect_monitor_visibility_checks_overlap_threshold() {
        let monitors = [(0, 0, 1920, 1080), (1920, 0, 2560, 1440)];
        assert!(is_window_rect_visible_on_monitors(
            100, 100, 1280, 720, &monitors
        ));
        assert!(is_window_rect_visible_on_monitors(
            4400, 100, 1000, 700, &monitors
        ));
        assert!(!is_window_rect_visible_on_monitors(
            4450, 100, 1000, 700, &monitors
        ));
        assert!(!is_window_rect_visible_on_monitors(
            -2000, 100, 1000, 700, &monitors
        ));
        assert!(!is_window_rect_visible_on_monitors(
            100,
            100,
            1280,
            720,
            &[]
        ));
    }

    #[test]
    fn initial_reveal_is_deferred_only_on_windows() {
        assert!(should_defer_initial_reveal(PlatformKind::Windows));
        assert!(!should_defer_initial_reveal(PlatformKind::Linux));
        assert!(!should_defer_initial_reveal(PlatformKind::Macos));
    }

    #[test]
    fn restored_window_geometry_supports_negative_left_monitor_coords() {
        let monitors = [(-1920, 0, 1920, 1080), (0, 0, 2560, 1440)];
        let normal = WindowState {
            x: Some(-1800),
            y: Some(80),
            width: 1280,
            height: 720,
            maximized: false,
        };
        assert_eq!(
            resolve_restored_window_geometry(&normal, &monitors),
            (1280, 720, Some((-1800, 80)))
        );

        let oversized_on_left = WindowState {
            x: Some(-1920),
            y: Some(0),
            width: 2560,
            height: 1440,
            maximized: false,
        };
        assert_eq!(
            resolve_restored_window_geometry(&oversized_on_left, &monitors),
            (1920, 1080, Some((-1920, 0)))
        );
    }

    #[test]
    fn restored_window_geometry_supports_vertical_monitor_stack() {
        let monitors = [(0, -1080, 1920, 1080), (0, 0, 2560, 1440)];
        let top_window = WindowState {
            x: Some(100),
            y: Some(-960),
            width: 1280,
            height: 720,
            maximized: false,
        };
        assert_eq!(
            resolve_restored_window_geometry(&top_window, &monitors),
            (1280, 720, Some((100, -960)))
        );

        let bottom_window = WindowState {
            x: Some(200),
            y: Some(120),
            width: 1600,
            height: 900,
            maximized: false,
        };
        assert_eq!(
            resolve_restored_window_geometry(&bottom_window, &monitors),
            (1600, 900, Some((200, 120)))
        );
    }

    #[test]
    fn restored_window_geometry_falls_back_to_primary_when_second_monitor_disconnected() {
        let primary_only = [(0, 0, 1920, 1080)];
        let on_disconnected_4k = WindowState {
            x: Some(2400),
            y: Some(100),
            width: 2560,
            height: 1440,
            maximized: false,
        };
        assert_eq!(
            resolve_restored_window_geometry(&on_disconnected_4k, &primary_only),
            (1920, 1080, None)
        );
    }

    #[test]
    fn restored_window_geometry_clamps_oversized_dimensions_to_target_monitor() {
        let small_monitor = [(0, 0, 1280, 720)];

        let max_sanitized = WindowState {
            x: Some(50),
            y: Some(50),
            width: 16384,
            height: 16384,
            maximized: false,
        };
        assert_eq!(
            resolve_restored_window_geometry(&max_sanitized, &small_monitor),
            (1280, 720, Some((50, 50)))
        );

        let from_4k = WindowState {
            x: Some(0),
            y: Some(0),
            width: 3840,
            height: 2160,
            maximized: false,
        };
        assert_eq!(
            resolve_restored_window_geometry(&from_4k, &small_monitor),
            (1280, 720, Some((0, 0)))
        );

        let offscreen_after_clamp = WindowState {
            x: Some(-3000),
            y: Some(0),
            width: 3840,
            height: 2160,
            maximized: false,
        };
        assert_eq!(
            resolve_restored_window_geometry(&offscreen_after_clamp, &small_monitor),
            (1280, 720, None)
        );
    }
}
