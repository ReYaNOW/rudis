#[cfg(target_os = "linux")]
use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
use std::time::Duration;

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
const CLIPBOARD_RETRY_COUNT: usize = 5;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
const CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(8);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardImage {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardError {
    ContentNotAvailable,
    NotSupported,
    Backend(String),
}

impl fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ContentNotAvailable => write!(f, "clipboard content is not available"),
            Self::NotSupported => write!(f, "clipboard is not supported on this platform"),
            Self::Backend(message) => write!(f, "clipboard error: {message}"),
        }
    }
}

impl std::error::Error for ClipboardError {}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
impl From<arboard::Error> for ClipboardError {
    fn from(error: arboard::Error) -> Self {
        match error {
            arboard::Error::ContentNotAvailable => Self::ContentNotAvailable,
            arboard::Error::ClipboardNotSupported => Self::NotSupported,
            other => Self::Backend(other.to_string()),
        }
    }
}

pub struct Clipboard {
    backend: ClipboardBackend,
}

enum ClipboardBackend {
    /// System clipboard not connected yet: connecting talks to the display
    /// server, so defer it until first use instead of blocking startup.
    Deferred,
    Unavailable,
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    System(arboard::Clipboard),
    InMemory(Option<String>),
}

impl Clipboard {
    pub fn deferred_system() -> Self {
        Self {
            backend: ClipboardBackend::Deferred,
        }
    }

    pub fn in_memory() -> Self {
        Self {
            backend: ClipboardBackend::InMemory(None),
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    fn system_mut(&mut self) -> Result<&mut arboard::Clipboard, ClipboardError> {
        if matches!(self.backend, ClipboardBackend::Deferred) {
            self.backend = match arboard::Clipboard::new() {
                Ok(inner) => ClipboardBackend::System(inner),
                Err(_) => ClipboardBackend::Unavailable,
            };
        }
        match &mut self.backend {
            ClipboardBackend::System(inner) => Ok(inner),
            _ => Err(ClipboardError::NotSupported),
        }
    }

    pub fn is_in_memory(&self) -> bool {
        matches!(&self.backend, ClipboardBackend::InMemory(_))
    }

    pub fn in_memory_text(&self) -> Option<&str> {
        match &self.backend {
            ClipboardBackend::InMemory(text) => text.as_deref(),
            _ => None,
        }
    }

    pub fn set_text(&mut self, text: String) -> Result<(), ClipboardError> {
        if let ClipboardBackend::InMemory(contents) = &mut self.backend {
            *contents = Some(text);
            return Ok(());
        }
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        {
            let inner = self.system_mut()?;
            clipboard_retry(|| inner.set_text(text.clone()).map_err(ClipboardError::from))
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            self.backend = ClipboardBackend::Unavailable;
            let _ = text;
            Err(ClipboardError::NotSupported)
        }
    }

    pub fn get_text(&mut self) -> Result<String, ClipboardError> {
        match &self.backend {
            ClipboardBackend::InMemory(Some(text)) => return Ok(text.clone()),
            ClipboardBackend::InMemory(None) => return Err(ClipboardError::ContentNotAvailable),
            _ => {}
        }
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        {
            let inner = self.system_mut()?;
            clipboard_retry(|| inner.get_text().map_err(ClipboardError::from))
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            self.backend = ClipboardBackend::Unavailable;
            Err(ClipboardError::NotSupported)
        }
    }

    pub fn get_file_list(&mut self) -> Result<Vec<PathBuf>, ClipboardError> {
        if matches!(self.backend, ClipboardBackend::InMemory(_)) {
            return Ok(Vec::new());
        }
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        {
            let inner = self.system_mut()?;
            let paths = clipboard_retry(|| inner.get().file_list().map_err(ClipboardError::from))?;
            #[cfg(target_os = "linux")]
            let paths = {
                let mut paths = paths;
                normalize_linux_arboard_file_list(&mut paths);
                paths
            };
            Ok(paths)
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            self.backend = ClipboardBackend::Unavailable;
            Err(ClipboardError::NotSupported)
        }
    }

    pub fn get_image(&mut self) -> Result<ClipboardImage, ClipboardError> {
        if matches!(self.backend, ClipboardBackend::InMemory(_)) {
            return Err(ClipboardError::ContentNotAvailable);
        }
        #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
        {
            let inner = self.system_mut()?;
            let image = clipboard_retry(|| inner.get_image().map_err(ClipboardError::from))?;
            Ok(ClipboardImage {
                width: image.width,
                height: image.height,
                rgba: image.bytes.into_owned(),
            })
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            self.backend = ClipboardBackend::Unavailable;
            Err(ClipboardError::NotSupported)
        }
    }
}

pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    if width == 0 || height == 0 {
        return Err("image dimensions must be non-zero".to_string());
    }
    let expected_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "image dimensions overflow buffer size".to_string())?;
    if rgba.len() != expected_len {
        return Err(format!(
            "RGBA buffer length mismatch: expected {expected_len}, got {}",
            rgba.len()
        ));
    }
    let mut output = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut output, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|err| err.to_string())?;
        writer
            .write_image_data(rgba)
            .map_err(|err| err.to_string())?;
        writer.finish().map_err(|err| err.to_string())?;
    }
    Ok(output)
}

#[cfg(target_os = "linux")]
pub(crate) fn normalize_linux_arboard_file_list(paths: &mut [PathBuf]) {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};

    // text/uri-list uses CRLF; strip a trailing transport CR before paths enter app code.
    for path in paths {
        if path.as_os_str().as_bytes().last() != Some(&b'\r') {
            continue;
        }
        let mut bytes = std::mem::take(path).into_os_string().into_vec();
        bytes.pop();
        *path = PathBuf::from(OsString::from_vec(bytes));
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn clipboard_retry<T>(
    action: impl FnMut() -> Result<T, ClipboardError>,
) -> Result<T, ClipboardError> {
    let attempts = if cfg!(windows) {
        CLIPBOARD_RETRY_COUNT
    } else {
        1
    };
    clipboard_retry_with_attempts(attempts, CLIPBOARD_RETRY_DELAY, action)
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn clipboard_retry_with_attempts<T>(
    attempts: usize,
    delay: Duration,
    mut action: impl FnMut() -> Result<T, ClipboardError>,
) -> Result<T, ClipboardError> {
    let attempts = attempts.max(1);
    let mut last_error = None;
    for attempt in 0..attempts {
        match action() {
            Ok(value) => return Ok(value),
            Err(error @ (ClipboardError::ContentNotAvailable | ClipboardError::NotSupported)) => {
                return Err(error);
            }
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < attempts {
            std::thread::sleep(delay);
        }
    }
    Err(last_error.unwrap_or(ClipboardError::NotSupported))
}

#[cfg(test)]
mod png_encode_tests {
    use super::encode_rgba_to_png;
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    use super::{ClipboardError, clipboard_retry_with_attempts};
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    use std::time::{Duration, Instant};

    #[test]
    fn encodes_valid_rgba_to_decodable_png() {
        let rgba: Vec<u8> = vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 128,
        ];
        let encoded = encode_rgba_to_png(2, 2, &rgba).expect("valid 2x2 RGBA should encode");
        assert!(encoded.starts_with(b"\x89PNG\r\n\x1a\n"));

        let decoder = png::Decoder::new(std::io::Cursor::new(&encoded));
        let mut reader = decoder
            .read_info()
            .expect("encoded PNG header should parse");
        let buf_size = reader
            .output_buffer_size()
            .expect("decoded buffer size should be available");
        let mut decoded = vec![0u8; buf_size];
        let info = reader
            .next_frame(&mut decoded)
            .expect("encoded PNG frame should decode");
        assert_eq!(info.width, 2);
        assert_eq!(info.height, 2);
        assert_eq!(info.color_type, png::ColorType::Rgba);
        assert_eq!(info.bit_depth, png::BitDepth::Eight);
        assert_eq!(&decoded[..info.buffer_size()], rgba.as_slice());
    }

    #[test]
    fn rejects_zero_dimensions_and_mismatched_buffer() {
        assert!(encode_rgba_to_png(0, 2, &[]).is_err());
        assert!(encode_rgba_to_png(2, 0, &[]).is_err());
        assert!(encode_rgba_to_png(2, 2, &[0u8; 12]).is_err());
        assert!(encode_rgba_to_png(2, 2, &[0u8; 20]).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
    #[test]
    fn clipboard_retry_skips_retry_for_content_not_available_and_not_supported() {
        for err_kind in [
            ClipboardError::ContentNotAvailable,
            ClipboardError::NotSupported,
        ] {
            let mut calls = 0usize;
            let start = Instant::now();
            let result: Result<(), ClipboardError> =
                clipboard_retry_with_attempts(5, Duration::from_millis(50), || {
                    calls += 1;
                    Err(err_kind.clone())
                });
            assert_eq!(result, Err(err_kind));
            assert_eq!(calls, 1, "non-transient error must not retry");
            assert!(
                start.elapsed() < Duration::from_millis(40),
                "non-transient error must not sleep between attempts"
            );
        }

        let mut backend_calls = 0usize;
        let result = clipboard_retry_with_attempts(3, Duration::from_millis(1), || {
            backend_calls += 1;
            if backend_calls < 3 {
                Err(ClipboardError::Backend("busy".to_string()))
            } else {
                Ok("ok")
            }
        });
        assert_eq!(result, Ok("ok"));
        assert_eq!(backend_calls, 3);
    }
}

#[cfg(all(
    test,
    any(target_os = "linux", target_os = "windows", target_os = "macos")
))]
mod system_clipboard_tests {
    use super::{Clipboard, ClipboardBackend};

    /// Verifies lazy `Clipboard::deferred_system()` initialization and UTF-8
    /// (ASCII + Cyrillic) roundtrip against the native OS clipboard.
    ///
    /// Note: assumes an interactive desktop/pasteboard session (standard on
    /// desktop machines and GitHub Actions `windows-latest` / `macos-latest`
    /// runners; non-interactive Windows Session 0 services or non-Aqua macOS
    /// daemons have no accessible clipboard/pasteboard).
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    #[test]
    fn system_clipboard_deferred_roundtrip_text() {
        let mut clipboard = Clipboard::deferred_system();
        assert!(!clipboard.is_in_memory());
        assert!(clipboard.in_memory_text().is_none());
        assert!(matches!(clipboard.backend, ClipboardBackend::Deferred));

        let expected = format!("rudis-clip-test-привет-{}", std::process::id());
        clipboard
            .set_text(expected.clone())
            .expect("system clipboard set_text should succeed on Windows/macOS");
        assert!(matches!(clipboard.backend, ClipboardBackend::System(_)));

        let actual = clipboard
            .get_text()
            .expect("system clipboard get_text should succeed on Windows/macOS");
        assert_eq!(actual, expected);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_deferred_clipboard_roundtrip_or_headless_error() {
        use std::time::{Duration, Instant};

        use super::ClipboardError;

        let mut clipboard = Clipboard::deferred_system();
        assert!(!clipboard.is_in_memory());
        assert!(clipboard.in_memory_text().is_none());
        assert!(matches!(clipboard.backend, ClipboardBackend::Deferred));

        let payload = format!("rudis-clip-test-привет-{}", std::process::id());
        let has_display = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
        let start = Instant::now();

        if !has_display {
            let set_err = clipboard
                .set_text(payload.clone())
                .expect_err("headless Linux without display should fail set_text");
            assert!(
                matches!(
                    set_err,
                    ClipboardError::NotSupported | ClipboardError::Backend(_)
                ),
                "unexpected headless set_text error: {set_err:?}"
            );
            assert!(
                matches!(clipboard.backend, ClipboardBackend::Unavailable),
                "failed deferred init should transition backend to Unavailable"
            );

            let get_err = clipboard
                .get_text()
                .expect_err("headless Linux without display should fail get_text");
            assert!(
                matches!(
                    get_err,
                    ClipboardError::NotSupported | ClipboardError::Backend(_)
                ),
                "unexpected headless get_text error: {get_err:?}"
            );

            let repeat_err = clipboard
                .set_text(payload)
                .expect_err("repeated set_text on unavailable backend should keep failing cleanly");
            assert!(
                matches!(
                    repeat_err,
                    ClipboardError::NotSupported | ClipboardError::Backend(_)
                ),
                "unexpected repeated headless set_text error: {repeat_err:?}"
            );
        } else {
            match clipboard.set_text(payload.clone()) {
                Ok(()) => {
                    assert!(matches!(clipboard.backend, ClipboardBackend::System(_)));
                    match clipboard.get_text() {
                        Ok(actual) => assert_eq!(actual, payload),
                        Err(
                            ClipboardError::ContentNotAvailable
                            | ClipboardError::NotSupported
                            | ClipboardError::Backend(_),
                        ) => {}
                    }
                }
                Err(err) => {
                    assert!(
                        matches!(
                            err,
                            ClipboardError::NotSupported | ClipboardError::Backend(_)
                        ),
                        "unexpected Linux display set_text error: {err:?}"
                    );
                    if matches!(clipboard.backend, ClipboardBackend::Unavailable) {
                        assert_eq!(clipboard.get_text(), Err(ClipboardError::NotSupported));
                    } else {
                        let _ = clipboard.get_text();
                    }
                }
            }
        }

        assert!(
            start.elapsed() < Duration::from_secs(5),
            "Linux deferred clipboard test should finish promptly, took {:?}",
            start.elapsed()
        );
    }
}
