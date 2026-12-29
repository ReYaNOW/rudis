mod gl_runtime;

use gl_runtime::BootstrappedWindow;
use glutin::surface::GlSurface;
use rudis_draw::{DrawList, Executor, GradientDir, Rect, palette};
use rudis_text::{Icon, IconRasterizer, Paragraph, TextStyle, TextSystem, Wrap};
use std::num::NonZeroU32;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::WindowId;

const DEFAULT_WIDTH: f64 = 1120.0;
const DEFAULT_HEIGHT: f64 = 720.0;

#[derive(Clone, Debug, PartialEq)]
struct DesktopConfig {
    smoke_exit_ms: Option<u64>,
    width: f64,
    height: f64,
}

impl Default for DesktopConfig {
    fn default() -> Self {
        Self {
            smoke_exit_ms: None,
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
        }
    }
}

fn parse_cli_args(args: impl IntoIterator<Item = String>) -> Result<DesktopConfig, String> {
    let mut config = DesktopConfig::default();
    let mut iter = args.into_iter();
    let _program = iter.next();

    while let Some(arg) = iter.next() {
        if arg == "--smoke-exit-ms" {
            let value = iter
                .next()
                .ok_or_else(|| "--smoke-exit-ms requires a millisecond value".to_string())?;
            let ms = value
                .parse::<u64>()
                .map_err(|_| format!("invalid --smoke-exit-ms value: {value}"))?;
            config.smoke_exit_ms = Some(ms);
        } else if let Some(value) = arg.strip_prefix("--smoke-exit-ms=") {
            let ms = value
                .parse::<u64>()
                .map_err(|_| format!("invalid --smoke-exit-ms value: {value}"))?;
            config.smoke_exit_ms = Some(ms);
        } else if arg == "--help" || arg == "-h" {
            return Err("Usage: rudis-desktop [--smoke-exit-ms <milliseconds>]".to_string());
        } else {
            return Err(format!("unknown argument: {arg}"));
        }
    }

    Ok(config)
}

/// Records a dark Stage 0 placeholder frame into `list` (in dp, scaled to
/// physical pixels by `DrawList`).
fn render_placeholder_frame(
    list: &mut DrawList,
    text: &mut TextSystem,
    icons: &mut IconRasterizer,
    width: u32,
    height: u32,
    scale: f32,
) {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    icons.set_scale(scale);
    list.begin(width, height, scale, Some(palette::BG));
    text.begin_frame(list);

    let logical_w = width as f32 / scale;
    let logical_h = height as f32 / scale;

    // Subtle top header bar.
    let header_h = 44.0_f32.min(logical_h);
    list.rect(Rect::new(0.0, 0.0, logical_w, header_h), palette::SURFACE);
    list.rect(Rect::new(0.0, header_h, logical_w, 1.0), palette::BORDER);

    // Centered Stage 0 surface card with an accent banner, icon, and title/status.
    let card_w = (logical_w - 48.0).clamp(0.0, 440.0);
    let card_h = (logical_h - header_h - 48.0).clamp(0.0, 220.0);
    if card_w >= 80.0 && card_h >= 60.0 {
        let card_x = ((logical_w - card_w) * 0.5).floor();
        let card_y = (header_h + (logical_h - header_h - card_h) * 0.5).floor();
        let card = Rect::new(card_x, card_y, card_w, card_h);
        let radii = [12.0; 4];

        list.rounded_rect(card, radii, palette::SURFACE);
        list.rounded_rect_border(card, radii, 1.0, palette::BORDER);

        let accent_bar = Rect::new(card_x + 20.0, card_y + 20.0, card_w - 40.0, 6.0);
        list.gradient(
            accent_bar,
            [3.0; 4],
            palette::ACCENT,
            palette::ACCENT_FOCUS,
            GradientDir::Horizontal,
        );

        let inner_panel = Rect::new(
            card_x + 20.0,
            card_y + 42.0,
            card_w - 40.0,
            (card_h - 62.0).max(0.0),
        );
        list.rounded_rect(inner_panel, [8.0; 4], palette::CODE_BG);

        if inner_panel.w >= 120.0 && inner_panel.h >= 64.0 {
            let pad = 16.0;
            let badge = Rect::new(inner_panel.x + pad, inner_panel.y + pad, 36.0, 36.0);
            list.rounded_rect(badge, [10.0; 4], palette::ACCENT);
            text.draw_icon(
                list,
                icons,
                Icon::Send,
                Rect::new(badge.x + 8.0, badge.y + 8.0, 20.0, 20.0),
                palette::TEXT,
            );

            let text_x = (badge.right() + 14.0).round();
            let text_w = (inner_panel.right() - pad - text_x).max(40.0);

            let mut title = Paragraph::new(Wrap::Words);
            title.push("Rudis — Stage 0", TextStyle::sans_bold(18.0, palette::TEXT));
            title.layout(text, text_w, scale);
            text.draw_paragraph(list, &title, text_x, (badge.y - 2.0).round());

            let mut status = Paragraph::new(Wrap::Words);
            status.push(
                "Desktop foundation ready · OpenGL + rudis-text",
                TextStyle::sans(12.5, palette::TEXT_SECONDARY),
            );
            status.layout(text, text_w, scale);
            text.draw_paragraph(list, &status, text_x, (badge.y + 24.0).round());

            if inner_panel.h >= 112.0 {
                let mut note = Paragraph::new(Wrap::Words);
                note.push(
                    "Press Esc or close window to exit.",
                    TextStyle::mono(11.5, palette::SYN_KEYWORD),
                );
                note.layout(text, (inner_panel.w - pad * 2.0).max(40.0), scale);
                let note_y = (inner_panel.bottom() - pad - note.height_dp()).round();
                text.draw_paragraph(list, &note, (inner_panel.x + pad).round(), note_y);
            }
        }
    }
}

struct RudisDesktopApp {
    config: DesktopConfig,
    runtime: Option<BootstrappedWindow>,
    draw_list: DrawList,
    text_system: TextSystem,
    icons: IconRasterizer,
    smoke_deadline: Option<Instant>,
    rendered_frames: u64,
    exit_error: Option<String>,
}

impl RudisDesktopApp {
    fn new(config: DesktopConfig) -> Self {
        Self {
            config,
            runtime: None,
            draw_list: DrawList::new(),
            text_system: TextSystem::without_fallback(),
            icons: IconRasterizer::new(1.0),
            smoke_deadline: None,
            rendered_frames: 0,
            exit_error: None,
        }
    }

    fn render_frame(&mut self) {
        let Some(runtime) = self.runtime.as_mut() else {
            return;
        };
        let size = runtime.window.inner_size();
        if size.width == 0 || size.height == 0 {
            return;
        }
        let scale = runtime.window.scale_factor() as f32;
        render_placeholder_frame(
            &mut self.draw_list,
            &mut self.text_system,
            &mut self.icons,
            size.width,
            size.height,
            scale,
        );
        runtime.executor.execute(&self.draw_list);
        if let Err(error) = runtime.surface.swap_buffers(&runtime.context) {
            eprintln!("Rudis swap_buffers failed: {error}");
        }
        rudis_platform::finish_present();
        self.rendered_frames = self.rendered_frames.saturating_add(1);
    }
}

impl ApplicationHandler for RudisDesktopApp {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.runtime.is_some() {
            return;
        }
        let runtime =
            match gl_runtime::bootstrap(event_loop, "Rudis", self.config.width, self.config.height)
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    self.exit_error = Some(error);
                    event_loop.exit();
                    return;
                }
            };

        eprintln!(
            "Rudis graphics: {} ({})",
            runtime.requested_context,
            runtime.executor.gl_version()
        );
        runtime.window.request_redraw();
        self.runtime = Some(runtime);
        rudis_platform::trim_allocator();

        if let Some(ms) = self.config.smoke_exit_ms {
            self.smoke_deadline = Some(Instant::now() + Duration::from_millis(ms));
        }
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::Resized(new_size) => {
                if let Some(runtime) = self.runtime.as_ref()
                    && let (Some(width), Some(height)) = (
                        NonZeroU32::new(new_size.width),
                        NonZeroU32::new(new_size.height),
                    )
                {
                    runtime.surface.resize(&runtime.context, width, height);
                    runtime.window.request_redraw();
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(runtime) = self.runtime.as_ref() {
                    runtime.window.request_redraw();
                }
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed
                    && matches!(event.logical_key, Key::Named(NamedKey::Escape)) =>
            {
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => {
                self.render_frame();
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(deadline) = self.smoke_deadline {
            let now = Instant::now();
            if now >= deadline {
                let rss = rudis_platform::current_process_memory_kb()
                    .map(|kb| format!("{kb} KiB"))
                    .unwrap_or_else(|| "unavailable".to_string());
                eprintln!(
                    "Rudis smoke exit: frames={}, rss={rss}",
                    self.rendered_frames
                );
                event_loop.exit();
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
            }
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}

fn main() -> std::process::ExitCode {
    rudis_platform::configure_allocator();
    rudis_platform::initialize_gui_application();

    let config = match parse_cli_args(std::env::args()) {
        Ok(config) => config,
        Err(message) => {
            eprintln!("{message}");
            return std::process::ExitCode::FAILURE;
        }
    };

    let event_loop = match EventLoop::new() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            eprintln!("Rudis failed to create event loop: {error}");
            return std::process::ExitCode::FAILURE;
        }
    };

    let mut app = RudisDesktopApp::new(config);
    if let Err(error) = event_loop.run_app(&mut app) {
        eprintln!("Rudis event loop error: {error}");
        return std::process::ExitCode::FAILURE;
    }

    if let Some(error) = app.exit_error {
        eprintln!("{error}");
        return std::process::ExitCode::FAILURE;
    }

    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_args_parse_defaults_and_smoke_exit_forms() {
        let default = parse_cli_args(["rudis-desktop".to_string()]).unwrap();
        assert_eq!(default.smoke_exit_ms, None);

        let separate = parse_cli_args([
            "rudis-desktop".to_string(),
            "--smoke-exit-ms".to_string(),
            "250".to_string(),
        ])
        .unwrap();
        assert_eq!(separate.smoke_exit_ms, Some(250));

        let inline =
            parse_cli_args(["rudis-desktop".to_string(), "--smoke-exit-ms=0".to_string()]).unwrap();
        assert_eq!(inline.smoke_exit_ms, Some(0));

        assert!(
            parse_cli_args(["rudis-desktop".to_string(), "--smoke-exit-ms".to_string()]).is_err()
        );
        assert!(
            parse_cli_args([
                "rudis-desktop".to_string(),
                "--smoke-exit-ms=abc".to_string()
            ])
            .is_err()
        );
        assert!(parse_cli_args(["rudis-desktop".to_string(), "--unknown".to_string()]).is_err());
    }

    #[test]
    fn placeholder_frame_records_background_and_quads() {
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(1.5);
        render_placeholder_frame(&mut list, &mut text, &mut icons, 1280, 720, 1.5);
        assert_eq!(list.viewport(), (1280, 720));
        assert_eq!(list.scale(), 1.5);
        assert_eq!(list.clear_color(), Some(palette::BG));
        assert!(!list.quads().is_empty());
    }

    #[test]
    fn placeholder_frame_handles_tiny_viewports_and_bad_scale() {
        let mut list = DrawList::new();
        let mut text = TextSystem::without_fallback();
        let mut icons = IconRasterizer::new(1.0);
        render_placeholder_frame(&mut list, &mut text, &mut icons, 32, 32, f32::NAN);
        assert_eq!(list.scale(), 1.0);
        assert_eq!(list.clear_color(), Some(palette::BG));
    }
}
