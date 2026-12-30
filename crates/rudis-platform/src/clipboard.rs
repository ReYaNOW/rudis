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
    mut action: impl FnMut() -> Result<T, ClipboardError>,
) -> Result<T, ClipboardError> {
    let attempts = if cfg!(windows) {
        CLIPBOARD_RETRY_COUNT
    } else {
        1
    };
    let mut last_error = None;
    for attempt in 0..attempts {
        match action() {
            Ok(value) => return Ok(value),
            Err(error) => last_error = Some(error),
        }
        if attempt + 1 < attempts {
            std::thread::sleep(CLIPBOARD_RETRY_DELAY);
        }
    }
    Err(last_error.unwrap_or(ClipboardError::NotSupported))
}

#[cfg(test)]
mod png_encode_tests {
    use super::encode_rgba_to_png;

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
}
