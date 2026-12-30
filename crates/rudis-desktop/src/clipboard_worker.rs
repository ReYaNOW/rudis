use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;

use rudis_platform::{Clipboard, ExternalRequestSink};
use rudis_ui::FilePickMode;
use winit::event_loop::EventLoopProxy;

use crate::platform_bridges::DesktopUserEvent;

const MAX_PASTE_FILES: usize = 10;

pub(crate) fn file_pick_mode_for_path(path: &Path) -> FilePickMode {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp") => FilePickMode::Image,
        _ => FilePickMode::File,
    }
}

pub(crate) fn guess_mime_type(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("bmp") => "image/bmp",
        Some("pdf") => "application/pdf",
        Some("txt") | Some("md") | Some("log") => "text/plain",
        Some("json") => "application/json",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

pub(crate) fn open_pick_file_dialog(
    sink: &ExternalRequestSink,
    mode: FilePickMode,
) -> Option<PathBuf> {
    match mode {
        FilePickMode::Image => rudis_platform::pick_file_with_filter(
            sink,
            "Выберите изображение",
            "Images",
            &["png", "jpg", "jpeg", "webp", "gif", "bmp"],
        ),
        FilePickMode::File => rudis_platform::pick_file(sink, "Выберите файл"),
    }
}

pub(crate) fn format_attachment_limit(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} МБ", bytes / MIB)
    } else if bytes >= MIB {
        format!("{:.1} МБ", bytes as f64 / MIB as f64)
    } else {
        format!("{bytes} байт")
    }
}

pub(crate) fn read_picked_file_event(
    mode: FilePickMode,
    path: &Path,
    max_attachment_bytes: u64,
) -> Result<DesktopUserEvent, String> {
    let meta =
        std::fs::metadata(path).map_err(|err| format!("Не удалось прочитать файл: {err}"))?;
    let size = meta.len();
    if size > max_attachment_bytes {
        return Err(format!(
            "Файл слишком большой ({} байт; лимит сервера — {})",
            size,
            format_attachment_limit(max_attachment_bytes)
        ));
    }
    let bytes = std::fs::read(path).map_err(|err| format!("Не удалось прочитать файл: {err}"))?;
    if bytes.len() as u64 > max_attachment_bytes {
        return Err(format!(
            "Файл слишком большой ({} байт; лимит сервера — {})",
            bytes.len(),
            format_attachment_limit(max_attachment_bytes)
        ));
    }
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment.bin")
        .to_string();
    let mime_type = guess_mime_type(path).to_string();
    Ok(DesktopUserEvent::FilePicked {
        mode,
        filename,
        mime_type,
        bytes,
    })
}

pub(crate) enum ClipboardCommand {
    Copy(String),
    Paste { max_attachment_bytes: u64 },
}

/// Lazily spawned clipboard worker thread so idle memory/threads stay at zero
/// and `arboard` calls never block the `winit` UI thread.
pub(crate) struct LazyClipboardWorker {
    tx: Option<mpsc::Sender<ClipboardCommand>>,
    proxy: EventLoopProxy<DesktopUserEvent>,
    error_tx: mpsc::Sender<String>,
}

impl LazyClipboardWorker {
    pub(crate) fn new(
        proxy: EventLoopProxy<DesktopUserEvent>,
        error_tx: mpsc::Sender<String>,
    ) -> Self {
        Self {
            tx: None,
            proxy,
            error_tx,
        }
    }

    pub(crate) fn send(&mut self, cmd: ClipboardCommand) {
        if self.tx.is_none() {
            let (tx, rx) = mpsc::channel::<ClipboardCommand>();
            let proxy = self.proxy.clone();
            let error_tx = self.error_tx.clone();
            if thread::Builder::new()
                .name("rudis-clipboard".to_string())
                .spawn(move || {
                    let mut clipboard = Clipboard::deferred_system();
                    while let Ok(command) = rx.recv() {
                        match command {
                            ClipboardCommand::Copy(text) => {
                                let _ = clipboard.set_text(text);
                            }
                            ClipboardCommand::Paste {
                                max_attachment_bytes,
                            } => {
                                handle_clipboard_paste(
                                    &mut clipboard,
                                    max_attachment_bytes,
                                    &proxy,
                                    &error_tx,
                                );
                            }
                        }
                    }
                })
                .is_ok()
            {
                self.tx = Some(tx);
            }
        }
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }
}

fn handle_clipboard_paste(
    clipboard: &mut Clipboard,
    max_attachment_bytes: u64,
    proxy: &EventLoopProxy<DesktopUserEvent>,
    error_tx: &mpsc::Sender<String>,
) {
    if let Ok(image) = clipboard.get_image()
        && let (Ok(width), Ok(height)) = (u32::try_from(image.width), u32::try_from(image.height))
    {
        match rudis_platform::encode_rgba_to_png(width, height, &image.rgba) {
            Ok(bytes) => {
                if bytes.len() as u64 > max_attachment_bytes {
                    let _ = error_tx.send(format!(
                        "Изображение из буфера слишком большое ({} байт; лимит сервера — {})",
                        bytes.len(),
                        format_attachment_limit(max_attachment_bytes)
                    ));
                    let _ = proxy.send_event(DesktopUserEvent::CoreWake);
                } else {
                    let _ = proxy.send_event(DesktopUserEvent::FilePicked {
                        mode: FilePickMode::Image,
                        filename: "clipboard.png".to_string(),
                        mime_type: "image/png".to_string(),
                        bytes,
                    });
                }
                return;
            }
            Err(err) => {
                let _ = error_tx.send(format!("Не удалось закодировать изображение: {err}"));
                let _ = proxy.send_event(DesktopUserEvent::CoreWake);
                return;
            }
        }
    }

    if let Ok(paths) = clipboard.get_file_list() {
        let regular_files: Vec<PathBuf> = paths
            .into_iter()
            .filter(|path| path.is_file())
            .take(MAX_PASTE_FILES)
            .collect();
        if !regular_files.is_empty() {
            for path in regular_files {
                let mode = file_pick_mode_for_path(&path);
                match read_picked_file_event(mode, &path, max_attachment_bytes) {
                    Ok(event) => {
                        let _ = proxy.send_event(event);
                    }
                    Err(message) => {
                        let _ = error_tx.send(message);
                        let _ = proxy.send_event(DesktopUserEvent::CoreWake);
                    }
                }
            }
            return;
        }
    }

    if let Ok(text) = clipboard.get_text() {
        let _ = proxy.send_event(DesktopUserEvent::ClipboardText(text));
    }
}
