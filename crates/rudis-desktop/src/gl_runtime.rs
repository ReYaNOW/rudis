use glutin::config::{Config, ConfigTemplateBuilder, GlConfig};
use glutin::context::{
    ContextApi, ContextAttributes, ContextAttributesBuilder, GlContext, GlProfile,
    NotCurrentContext, NotCurrentGlContext, PossiblyCurrentContext, Priority, Version,
};
use glutin::display::{GetGlDisplay, GlDisplay};
use glutin::surface::{GlSurface, Surface, SwapInterval, WindowSurface};
use glutin_winit::DisplayBuilder;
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
use winit::raw_window_handle::RawWindowHandle;
use winit::window::{Icon, Theme, Window, WindowAttributes};

const MIN_VISIBLE_OVERLAP_W: i64 = 80;
const MIN_VISIBLE_OVERLAP_H: i64 = 40;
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

pub(crate) fn is_window_rect_visible_on_monitors(
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    monitors: &[(i32, i32, u32, u32)],
) -> bool {
    let wx1 = i64::from(x);
    let wy1 = i64::from(y);
    let wx2 = wx1.saturating_add(i64::from(width));
    let wy2 = wy1.saturating_add(i64::from(height));
    monitors.iter().any(|&(mx, my, mw, mh)| {
        let mx1 = i64::from(mx);
        let my1 = i64::from(my);
        let mx2 = mx1.saturating_add(i64::from(mw));
        let my2 = my1.saturating_add(i64::from(mh));
        let overlap_w = wx2.min(mx2) - wx1.max(mx1);
        let overlap_h = wy2.min(my2) - wy1.max(my1);
        overlap_w >= MIN_VISIBLE_OVERLAP_W && overlap_h >= MIN_VISIBLE_OVERLAP_H
    })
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
        attributes = attributes.with_inner_size(PhysicalSize::new(state.width, state.height));
        if !defer_reveal {
            attributes = attributes.with_maximized(state.maximized);
        }
        if let (Some(x), Some(y)) = (state.x, state.y) {
            let monitors: Vec<(i32, i32, u32, u32)> = event_loop
                .available_monitors()
                .map(|m| {
                    let pos = m.position();
                    let size = m.size();
                    (pos.x, pos.y, size.width, size.height)
                })
                .collect();
            if is_window_rect_visible_on_monitors(x, y, state.width, state.height, &monitors) {
                attributes = attributes.with_position(PhysicalPosition::new(x, y));
            }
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
    let display_builder = DisplayBuilder::new().with_window_attributes(Some(
        build_window_attributes(event_loop, title, width, height, saved_state),
    ));

    let (window, gl_config) = display_builder
        .build(event_loop, template, |configs| {
            let Some(best) = configs.max_by_key(|config| {
                framebuffer_config_rank(config.hardware_accelerated(), config.num_samples())
            }) else {
                panic!("no OpenGL framebuffer configuration is available");
            };
            best
        })
        .map_err(|error| format!("window/display creation failed: {error}"))?;

    let window = WindowHost::Native(Arc::new(
        window.ok_or_else(|| "window backend did not create a window".to_string())?,
    ));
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
        gpu_priority_label, is_window_rect_visible_on_monitors, should_defer_initial_reveal,
    };
    use glutin::context::Priority;
    use glutin::surface::SwapInterval;
    use rudis_platform::PlatformKind;
    use std::num::NonZeroU32;

    #[test]
    fn framebuffer_config_rank_prefers_hardware_then_minimum_samples() {
        assert!(framebuffer_config_rank(true, 0) > framebuffer_config_rank(true, 8));
        assert!(framebuffer_config_rank(true, 8) > framebuffer_config_rank(false, 0));
        assert!(framebuffer_config_rank(false, 0) > framebuffer_config_rank(false, 8));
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
}
