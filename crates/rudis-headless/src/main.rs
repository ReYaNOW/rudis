//! Renders the Stage 0 Rudis welcome card or Stage 1 QHD UI scenes offscreen to PNG files.

use std::path::{Path, PathBuf};

use rudis_ui::UiApp;

const DEFAULT_OUT_FILE: &str = "rudis-stage0-smoke.png";
const DEFAULT_WIDTH: u32 = 960;
const DEFAULT_HEIGHT: u32 = 540;
const DEFAULT_SCALE: f32 = 2.0;

const STAGE1_WIDTH: u32 = 2560;
const STAGE1_HEIGHT: u32 = 1440;
const STAGE1_SCALE: f32 = 1.333;

type SceneFactory = fn() -> UiApp;

const STAGE1_SCENES: [(&str, SceneFactory); 12] = [
    ("01-auth-guest.png", rudis_headless::scene_auth_guest),
    ("02-auth-login.png", rudis_headless::scene_auth_login),
    ("03-auth-error.png", rudis_headless::scene_auth_error),
    ("04-chat-empty.png", rudis_headless::scene_chat_empty),
    ("05-chat-filled.png", rudis_headless::scene_chat_filled),
    ("06-chat-search.png", rudis_headless::scene_chat_search),
    (
        "07-chat-emoji-picker.png",
        rudis_headless::scene_chat_emoji_picker,
    ),
    (
        "08-call-active-grid.png",
        rudis_headless::scene_call_active_grid,
    ),
    (
        "09-call-incoming-dm.png",
        rudis_headless::scene_call_incoming_dm,
    ),
    (
        "10-call-group-banner.png",
        rudis_headless::scene_call_group_banner,
    ),
    (
        "11-settings-audio-video.png",
        rudis_headless::scene_settings_audio_video,
    ),
    (
        "12-settings-admin.png",
        rudis_headless::scene_settings_admin,
    ),
];

#[derive(Clone, Debug, PartialEq)]
struct HeadlessConfig {
    out: PathBuf,
    out_dir: Option<PathBuf>,
    width: u32,
    height: u32,
    scale: f32,
    scene: Option<String>,
    dump_stage1_scenes: Option<PathBuf>,
    dump_update_scenes: Option<PathBuf>,
}

impl Default for HeadlessConfig {
    fn default() -> Self {
        Self {
            out: std::env::temp_dir().join(DEFAULT_OUT_FILE),
            out_dir: None,
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            scale: DEFAULT_SCALE,
            scene: None,
            dump_stage1_scenes: None,
            dump_update_scenes: None,
        }
    }
}

fn parse_positive_u32(flag: &str, value: &str) -> Result<u32, String> {
    let parsed = value
        .parse::<u32>()
        .map_err(|_| format!("invalid {flag} value: {value}"))?;
    if parsed == 0 {
        return Err(format!("{flag} must be greater than zero"));
    }
    Ok(parsed)
}

fn parse_positive_f32(flag: &str, value: &str) -> Result<f32, String> {
    let parsed = value
        .parse::<f32>()
        .map_err(|_| format!("invalid {flag} value: {value}"))?;
    if !parsed.is_finite() || parsed <= 0.0 {
        return Err(format!("{flag} must be a positive finite number"));
    }
    Ok(parsed)
}

fn parse_non_empty_dir(flag: &str, value: &str) -> Result<PathBuf, String> {
    if value.trim().is_empty() {
        return Err(format!("{flag} requires a non-empty directory path"));
    }
    Ok(PathBuf::from(value))
}

fn parse_non_empty_scene(flag: &str, value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{flag} requires a non-empty scene name"));
    }
    if !rudis_headless::NAMED_SCENES.contains(&trimmed) && !rudis_headless::is_mobile_scene(trimmed)
    {
        return Err(format!(
            "unknown {flag} value '{trimmed}'; expected one of: {}, {}, {}",
            rudis_headless::NAMED_SCENES.join(", "),
            rudis_headless::MOBILE_SCENES
                .iter()
                .map(|(s, _)| *s)
                .collect::<Vec<_>>()
                .join(", "),
            rudis_headless::MOBILE_ALL_SCENE,
        ));
    }
    Ok(trimmed.to_string())
}

fn parse_cli_args(args: impl IntoIterator<Item = String>) -> Result<HeadlessConfig, String> {
    let mut config = HeadlessConfig::default();
    let mut iter = args.into_iter();
    let _program = iter.next();
    let mut positional_seen = false;

    while let Some(arg) = iter.next() {
        if arg == "--width" {
            let value = iter
                .next()
                .ok_or_else(|| "--width requires a pixel value".to_string())?;
            config.width = parse_positive_u32("--width", &value)?;
        } else if let Some(value) = arg.strip_prefix("--width=") {
            config.width = parse_positive_u32("--width", value)?;
        } else if arg == "--height" {
            let value = iter
                .next()
                .ok_or_else(|| "--height requires a pixel value".to_string())?;
            config.height = parse_positive_u32("--height", &value)?;
        } else if let Some(value) = arg.strip_prefix("--height=") {
            config.height = parse_positive_u32("--height", value)?;
        } else if arg == "--scale" {
            let value = iter
                .next()
                .ok_or_else(|| "--scale requires a scale factor".to_string())?;
            config.scale = parse_positive_f32("--scale", &value)?;
        } else if let Some(value) = arg.strip_prefix("--scale=") {
            config.scale = parse_positive_f32("--scale", value)?;
        } else if arg == "--smoke" {
            config.scene = None;
            config.out_dir = None;
            config.dump_stage1_scenes = None;
            config.dump_update_scenes = None;
        } else if arg == "--scene" {
            let value = iter
                .next()
                .ok_or_else(|| "--scene requires a scene name".to_string())?;
            config.scene = Some(parse_non_empty_scene("--scene", &value)?);
        } else if let Some(value) = arg.strip_prefix("--scene=") {
            config.scene = Some(parse_non_empty_scene("--scene", value)?);
        } else if arg == "--out-dir" {
            let value = iter
                .next()
                .ok_or_else(|| "--out-dir requires a directory path".to_string())?;
            config.out_dir = Some(parse_non_empty_dir("--out-dir", &value)?);
        } else if let Some(value) = arg.strip_prefix("--out-dir=") {
            config.out_dir = Some(parse_non_empty_dir("--out-dir", value)?);
        } else if arg == "--dump-stage1-scenes" {
            let value = iter
                .next()
                .ok_or_else(|| "--dump-stage1-scenes requires a directory path".to_string())?;
            config.dump_stage1_scenes = Some(parse_non_empty_dir("--dump-stage1-scenes", &value)?);
        } else if let Some(value) = arg.strip_prefix("--dump-stage1-scenes=") {
            config.dump_stage1_scenes = Some(parse_non_empty_dir("--dump-stage1-scenes", value)?);
        } else if arg == "--dump-update-scenes" {
            let value = iter
                .next()
                .ok_or_else(|| "--dump-update-scenes requires a directory path".to_string())?;
            config.dump_update_scenes = Some(parse_non_empty_dir("--dump-update-scenes", &value)?);
        } else if let Some(value) = arg.strip_prefix("--dump-update-scenes=") {
            config.dump_update_scenes = Some(parse_non_empty_dir("--dump-update-scenes", value)?);
        } else if arg == "--help" || arg == "-h" {
            let mobile_scenes = rudis_headless::MOBILE_SCENES
                .iter()
                .map(|(s, _)| *s)
                .collect::<Vec<_>>()
                .join(", ");
            return Err(format!(
                "Usage: rudis-headless [--smoke] [--scene <name>] [--out-dir <dir>] [--width <px>] [--height <px>] [--scale <factor>] [output.png]\n       rudis-headless --scene {} --out-dir <dir>\n       rudis-headless --dump-stage1-scenes <dir>\n       rudis-headless --dump-update-scenes <dir>\nScenes: {}\nMobile scenes: {}, {}",
                rudis_headless::MOBILE_ALL_SCENE,
                rudis_headless::NAMED_SCENES.join(", "),
                mobile_scenes,
                rudis_headless::MOBILE_ALL_SCENE,
            ));
        } else if arg.starts_with('-') {
            return Err(format!("unknown argument: {arg}"));
        } else if !positional_seen {
            config.out = PathBuf::from(arg);
            positional_seen = true;
        } else {
            return Err(format!("unexpected extra positional argument: {arg}"));
        }
    }

    let mode_count = usize::from(config.scene.is_some())
        + usize::from(config.dump_stage1_scenes.is_some())
        + usize::from(config.dump_update_scenes.is_some());
    if mode_count > 1 {
        return Err(
            "--scene, --dump-stage1-scenes, and --dump-update-scenes cannot be combined"
                .to_string(),
        );
    }

    if config.scene.as_deref() == Some(rudis_headless::MOBILE_ALL_SCENE) && config.out_dir.is_none()
    {
        return Err("--scene mobile-all requires --out-dir <dir>".to_string());
    }

    Ok(config)
}

fn dump_stage1_scenes(out_dir: &Path) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(out_dir)
        .map_err(|err| format!("failed to create {}: {err}", out_dir.display()))?;

    let mut written = Vec::with_capacity(STAGE1_SCENES.len());
    for (filename, build_scene) in STAGE1_SCENES {
        let path = out_dir.join(filename);
        let mut app = build_scene();
        rudis_headless::render_ui_scene_png(
            &path,
            STAGE1_WIDTH,
            STAGE1_HEIGHT,
            STAGE1_SCALE,
            &mut app,
        )
        .map_err(|err| format!("failed to render {filename}: {err}"))?;
        written.push(path);
    }

    Ok(written)
}

fn dump_update_scenes(out_dir: &Path) -> Result<Vec<PathBuf>, String> {
    std::fs::create_dir_all(out_dir)
        .map_err(|err| format!("failed to create {}: {err}", out_dir.display()))?;

    let mut written = Vec::with_capacity(rudis_headless::UPDATE_SCENES.len() + 1);
    let auth_path = out_dir.join("02-auth-login.png");
    let mut auth_app = rudis_headless::scene_auth_login();
    rudis_headless::render_ui_scene_png(
        &auth_path,
        STAGE1_WIDTH,
        STAGE1_HEIGHT,
        STAGE1_SCALE,
        &mut auth_app,
    )
    .map_err(|err| format!("failed to render 02-auth-login.png: {err}"))?;
    written.push(auth_path);

    for &(name, build_scene) in rudis_headless::UPDATE_SCENES {
        let filename = format!("{name}.png");
        let path = out_dir.join(&filename);
        let mut app = build_scene();
        rudis_headless::render_ui_scene_png(
            &path,
            STAGE1_WIDTH,
            STAGE1_HEIGHT,
            STAGE1_SCALE,
            &mut app,
        )
        .map_err(|err| format!("failed to render {filename}: {err}"))?;
        written.push(path);
    }

    Ok(written)
}

fn main() {
    let config = match parse_cli_args(std::env::args()) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    };

    if let Some(dir) = config.dump_stage1_scenes.as_deref() {
        match dump_stage1_scenes(dir) {
            Ok(paths) => {
                for path in paths {
                    println!("{}", path.display());
                }
            }
            Err(err) => {
                eprintln!("rudis-headless failed: {err}");
                std::process::exit(1);
            }
        }
        return;
    }

    if let Some(dir) = config.dump_update_scenes.as_deref() {
        match dump_update_scenes(dir) {
            Ok(paths) => {
                for path in paths {
                    println!("{}", path.display());
                }
            }
            Err(err) => {
                eprintln!("rudis-headless failed: {err}");
                std::process::exit(1);
            }
        }
        return;
    }

    if let Some(scene_name) = config.scene.as_deref() {
        if scene_name == rudis_headless::MOBILE_ALL_SCENE {
            let Some(dir) = config.out_dir.as_deref() else {
                eprintln!("rudis-headless failed: --scene mobile-all requires --out-dir <dir>");
                std::process::exit(1);
            };
            match rudis_headless::export_mobile_scenes(dir) {
                Ok(paths) => {
                    for path in paths {
                        println!("{}", path.display());
                    }
                }
                Err(err) => {
                    eprintln!("rudis-headless failed: {err}");
                    std::process::exit(1);
                }
            }
            return;
        }
        if let Some(default_filename) = rudis_headless::mobile_scene_filename(scene_name) {
            let out_path = config
                .out_dir
                .as_deref()
                .map(|dir| dir.join(default_filename))
                .unwrap_or_else(|| config.out.clone());
            match rudis_headless::render_mobile_scene_to_png(scene_name, &out_path) {
                Ok(_) => println!("{}", out_path.display()),
                Err(err) => {
                    eprintln!("rudis-headless failed: {err}");
                    std::process::exit(1);
                }
            }
            return;
        }
        match rudis_headless::build_named_scene(scene_name).and_then(|mut app| {
            rudis_headless::render_ui_scene_png(
                &config.out,
                config.width,
                config.height,
                config.scale,
                &mut app,
            )
        }) {
            Ok(_) => println!("{}", config.out.display()),
            Err(err) => {
                eprintln!("rudis-headless failed: {err}");
                std::process::exit(1);
            }
        }
        return;
    }

    match rudis_headless::write_welcome_card_png(
        &config.out,
        config.width,
        config.height,
        config.scale,
    ) {
        Ok(_) => println!("{}", config.out.display()),
        Err(err) => {
            eprintln!("rudis-headless failed: {err}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_args_parse_defaults_and_flags() {
        let default = parse_cli_args(["rudis-headless".to_string()]).unwrap();
        assert_eq!(default, HeadlessConfig::default());

        let custom = parse_cli_args([
            "rudis-headless".to_string(),
            "--width".to_string(),
            "2560".to_string(),
            "--height=1440".to_string(),
            "--scale".to_string(),
            "1.333".to_string(),
            "/tmp/out.png".to_string(),
        ])
        .unwrap();
        assert_eq!(custom.out, PathBuf::from("/tmp/out.png"));
        assert_eq!(custom.width, 2560);
        assert_eq!(custom.height, 1440);
        assert!((custom.scale - 1.333).abs() < 1e-6);
        assert_eq!(custom.dump_stage1_scenes, None);

        let dump = parse_cli_args([
            "rudis-headless".to_string(),
            "--dump-stage1-scenes".to_string(),
            "/tmp/rudis-stage1-ui".to_string(),
        ])
        .unwrap();
        assert_eq!(
            dump.dump_stage1_scenes,
            Some(PathBuf::from("/tmp/rudis-stage1-ui"))
        );

        let dump_eq = parse_cli_args([
            "rudis-headless".to_string(),
            "--dump-stage1-scenes=/tmp/rudis-stage1-ui-eq".to_string(),
        ])
        .unwrap();
        assert_eq!(
            dump_eq.dump_stage1_scenes,
            Some(PathBuf::from("/tmp/rudis-stage1-ui-eq"))
        );

        assert!(
            parse_cli_args([
                "rudis-headless".to_string(),
                "--dump-stage1-scenes".to_string()
            ])
            .is_err()
        );
        assert!(
            parse_cli_args([
                "rudis-headless".to_string(),
                "--dump-stage1-scenes=".to_string()
            ])
            .is_err()
        );
        let scene = parse_cli_args([
            "rudis-headless".to_string(),
            "--scene".to_string(),
            "lightbox".to_string(),
            "--width".to_string(),
            "2560".to_string(),
            "--height".to_string(),
            "1440".to_string(),
            "--scale".to_string(),
            "1.333".to_string(),
            "/tmp/lightbox.png".to_string(),
        ])
        .unwrap();
        assert_eq!(scene.scene.as_deref(), Some("lightbox"));
        assert_eq!(scene.width, 2560);
        assert_eq!(scene.height, 1440);
        assert!((scene.scale - 1.333).abs() < 1e-6);
        assert_eq!(scene.out, PathBuf::from("/tmp/lightbox.png"));

        let scene_eq = parse_cli_args([
            "rudis-headless".to_string(),
            "--scene=settings-admin".to_string(),
        ])
        .unwrap();
        assert_eq!(scene_eq.scene.as_deref(), Some("settings-admin"));

        assert!(parse_cli_args(["rudis-headless".to_string(), "--scene".to_string()]).is_err());
        assert!(
            parse_cli_args(["rudis-headless".to_string(), "--scene=nope".to_string()]).is_err()
        );
        assert!(
            parse_cli_args([
                "rudis-headless".to_string(),
                "--scene=chat".to_string(),
                "--dump-stage1-scenes=/tmp/out".to_string(),
            ])
            .is_err()
        );
        assert!(parse_cli_args(["rudis-headless".to_string(), "--width=0".to_string()]).is_err());
        assert!(parse_cli_args(["rudis-headless".to_string(), "--scale=nan".to_string()]).is_err());
        assert!(parse_cli_args(["rudis-headless".to_string(), "--unknown".to_string()]).is_err());

        let dump_upd = parse_cli_args([
            "rudis-headless".to_string(),
            "--dump-update-scenes".to_string(),
            "/tmp/rudis-update-ui".to_string(),
        ])
        .unwrap();
        assert_eq!(
            dump_upd.dump_update_scenes,
            Some(PathBuf::from("/tmp/rudis-update-ui"))
        );

        let dump_upd_eq = parse_cli_args([
            "rudis-headless".to_string(),
            "--dump-update-scenes=/tmp/rudis-update-ui-eq".to_string(),
        ])
        .unwrap();
        assert_eq!(
            dump_upd_eq.dump_update_scenes,
            Some(PathBuf::from("/tmp/rudis-update-ui-eq"))
        );

        let smoke_reset = parse_cli_args([
            "rudis-headless".to_string(),
            "--dump-update-scenes=/tmp/rudis-update-ui".to_string(),
            "--smoke".to_string(),
        ])
        .unwrap();
        assert_eq!(smoke_reset.dump_update_scenes, None);

        assert!(
            parse_cli_args([
                "rudis-headless".to_string(),
                "--dump-update-scenes".to_string()
            ])
            .is_err()
        );
        assert!(
            parse_cli_args([
                "rudis-headless".to_string(),
                "--dump-update-scenes=".to_string()
            ])
            .is_err()
        );
        assert!(
            parse_cli_args([
                "rudis-headless".to_string(),
                "--scene=update-optional".to_string(),
                "--dump-update-scenes=/tmp/out".to_string(),
            ])
            .is_err()
        );
        assert!(
            parse_cli_args([
                "rudis-headless".to_string(),
                "--dump-stage1-scenes=/tmp/s1".to_string(),
                "--dump-update-scenes=/tmp/upd".to_string(),
            ])
            .is_err()
        );

        assert_eq!(STAGE1_SCENES.len(), 12);
        assert_eq!(rudis_headless::UPDATE_SCENES.len(), 5);

        for stage4_scene in [
            "stage4-survival-chat",
            "stage4-survival-call",
            "stage4-survival-video-paused",
            "stage4-settings-network",
        ] {
            let parsed = parse_cli_args([
                "rudis-headless".to_string(),
                "--scene".to_string(),
                stage4_scene.to_string(),
            ])
            .unwrap();
            assert_eq!(parsed.scene.as_deref(), Some(stage4_scene));
        }

        let mobile_all = parse_cli_args([
            "rudis-headless".to_string(),
            "--scene".to_string(),
            "mobile-all".to_string(),
            "--out-dir".to_string(),
            "/tmp/rudis-stage3-ui".to_string(),
        ])
        .unwrap();
        assert_eq!(mobile_all.scene.as_deref(), Some("mobile-all"));
        assert_eq!(
            mobile_all.out_dir,
            Some(PathBuf::from("/tmp/rudis-stage3-ui"))
        );
        assert!(
            parse_cli_args([
                "rudis-headless".to_string(),
                "--scene=mobile-all".to_string(),
            ])
            .is_err()
        );
        assert!(
            parse_cli_args([
                "rudis-headless".to_string(),
                "--scene=mobile-all".to_string(),
                "--out-dir=".to_string(),
            ])
            .is_err()
        );
    }
}
