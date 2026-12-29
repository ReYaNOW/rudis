//! Renders the Stage 0 Rudis welcome card offscreen to a PNG file.

use std::path::PathBuf;

const DEFAULT_OUT_FILE: &str = "rudis-stage0-smoke.png";
const DEFAULT_WIDTH: u32 = 960;
const DEFAULT_HEIGHT: u32 = 540;
const DEFAULT_SCALE: f32 = 2.0;

#[derive(Clone, Debug, PartialEq)]
struct HeadlessConfig {
    out: PathBuf,
    width: u32,
    height: u32,
    scale: f32,
}

impl Default for HeadlessConfig {
    fn default() -> Self {
        Self {
            out: std::env::temp_dir().join(DEFAULT_OUT_FILE),
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            scale: DEFAULT_SCALE,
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
        } else if arg == "--help" || arg == "-h" {
            return Err(
                "Usage: rudis-headless [--width <px>] [--height <px>] [--scale <factor>] [output.png]"
                    .to_string(),
            );
        } else if arg.starts_with('-') {
            return Err(format!("unknown argument: {arg}"));
        } else if !positional_seen {
            config.out = PathBuf::from(arg);
            positional_seen = true;
        } else {
            return Err(format!("unexpected extra positional argument: {arg}"));
        }
    }

    Ok(config)
}

fn main() {
    let config = match parse_cli_args(std::env::args()) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("{err}");
            std::process::exit(1);
        }
    };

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

        assert!(parse_cli_args(["rudis-headless".to_string(), "--width=0".to_string()]).is_err());
        assert!(parse_cli_args(["rudis-headless".to_string(), "--scale=nan".to_string()]).is_err());
        assert!(parse_cli_args(["rudis-headless".to_string(), "--unknown".to_string()]).is_err());
    }
}
