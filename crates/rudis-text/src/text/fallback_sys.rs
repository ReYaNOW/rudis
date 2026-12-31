//! System fallback font chain for Cyrillic, symbols, and extended scripts.
//!
//! Discovers well-known OS font files without spawning external tools and
//! degrades cleanly when no system fonts are present (or in deterministic
//! headless mode).

use std::path::PathBuf;

use swash::FontRef;

use super::fallback::{FallbackFonts, FontData};

/// OS-provided fallback font chain implementing [`FallbackFonts`].
///
/// Use [`SystemFallbackFonts::new`] for desktop runtime discovery or
/// [`SystemFallbackFonts::headless`] for deterministic rendering with no host
/// font dependency.
#[derive(Clone, Debug)]
pub struct SystemFallbackFonts {
    paths: Vec<PathBuf>,
}

impl SystemFallbackFonts {
    /// Discovers existing system fallback fonts for Cyrillic and general
    /// Unicode symbols on the current OS. Missing paths are silently skipped.
    pub fn new() -> Self {
        let paths = candidate_paths()
            .into_iter()
            .filter(|p| p.is_file())
            .collect();
        Self { paths }
    }

    /// Deterministic fallback chain for headless tests and snapshots: loads no
    /// host OS fonts so output does not depend on the machine's font set.
    pub fn headless() -> Self {
        Self { paths: Vec::new() }
    }

    /// Builds a fallback chain from an explicit list of font file paths.
    /// Non-existent or unreadable paths degrade cleanly to `None` on load.
    pub fn from_paths(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            paths: paths.into_iter().collect(),
        }
    }

    /// Returns the discovered candidate font file paths.
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }
}

impl Default for SystemFallbackFonts {
    fn default() -> Self {
        Self::new()
    }
}

impl FallbackFonts for SystemFallbackFonts {
    fn len(&self) -> usize {
        self.paths.len()
    }

    fn load(&mut self, index: usize) -> Option<FontData> {
        let path = self.paths.get(index)?;
        let bytes = std::fs::read(path).ok()?;
        // Reject empty or non-font files so TextSystem degrades cleanly.
        FontRef::from_index(&bytes, 0)?;
        Some(FontData::new(bytes))
    }
}

#[cfg(target_os = "linux")]
fn candidate_paths() -> Vec<PathBuf> {
    const LINUX_CANDIDATES: &[&str] = &[
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
        "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
        "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
        "/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansSymbols-Regular.ttf",
        "/usr/share/fonts/noto/NotoSansSymbols-Regular.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    ];
    LINUX_CANDIDATES.iter().map(PathBuf::from).collect()
}

#[cfg(target_os = "macos")]
fn candidate_paths() -> Vec<PathBuf> {
    const MACOS_CANDIDATES: &[&str] = &[
        "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        "/System/Library/Fonts/Helvetica.ttc",
        "/System/Library/Fonts/Supplemental/Arial.ttf",
        "/System/Library/Fonts/Apple Symbols.ttf",
        "/System/Library/Fonts/Menlo.ttc",
    ];
    MACOS_CANDIDATES.iter().map(PathBuf::from).collect()
}

#[cfg(target_os = "windows")]
fn candidate_paths() -> Vec<PathBuf> {
    let windir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let fonts = windir.join("Fonts");
    ["segoeui.ttf", "arial.ttf", "seguisym.ttf", "consola.ttf"]
        .into_iter()
        .map(|name| fonts.join(name))
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn candidate_paths() -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(all(
    test,
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
mod tests {
    use super::*;

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_system_fallback_finds_segoeui_and_loads_font() {
        let mut sys = SystemFallbackFonts::new();
        assert!(!sys.is_empty(), "expected Windows system fallback fonts");
        assert!(
            sys.paths().iter().any(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case("segoeui.ttf"))
            }),
            "expected segoeui.ttf in Windows fallback paths: {:?}",
            sys.paths()
        );
        let font = sys.load(0).expect("load first Windows fallback font");
        assert!(!font.bytes().is_empty());
        assert!(
            FontRef::from_index(font.bytes(), 0).is_some(),
            "loaded Windows fallback font must parse"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_system_fallback_finds_helvetica_and_loads_font() {
        let mut sys = SystemFallbackFonts::new();
        assert!(!sys.is_empty(), "expected macOS system fallback fonts");
        assert!(
            sys.paths().iter().any(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == "Helvetica.ttc")
            }),
            "expected Helvetica.ttc in macOS fallback paths: {:?}",
            sys.paths()
        );
        let font = sys.load(0).expect("load first macOS fallback font");
        assert!(!font.bytes().is_empty());
        assert!(
            FontRef::from_index(font.bytes(), 0).is_some(),
            "loaded macOS fallback font must parse"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_system_fallback_finds_installed_font_and_loads() {
        let mut sys = SystemFallbackFonts::new();
        assert!(
            !sys.is_empty(),
            "expected installed Linux system fallback fonts"
        );
        let font = sys.load(0).expect("load first Linux fallback font");
        assert!(!font.bytes().is_empty());
        assert!(
            FontRef::from_index(font.bytes(), 0).is_some(),
            "loaded Linux fallback font must parse"
        );
    }
}
