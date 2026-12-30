use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;

use rudis_platform::{Clipboard, ExternalRequestSink};
use rudis_proto::validation::{
    MAX_ATTACHMENTS_PER_MSG, MAX_IMAGE_UPLOAD_BYTES, MAX_UPLOAD_IMAGE_DIM, MAX_UPLOAD_IMAGE_PIXELS,
};
use rudis_ui::FilePickMode;
use uuid::Uuid;
use winit::event_loop::EventLoopProxy;

use crate::platform_bridges::DesktopUserEvent;

const MAX_PASTE_FILES: usize = MAX_ATTACHMENTS_PER_MSG;
const MAX_DROP_QUEUE: usize = MAX_ATTACHMENTS_PER_MSG;

pub(crate) fn file_pick_mode_for_path(path: &Path) -> FilePickMode {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("png" | "jpg" | "jpeg" | "webp" | "gif") => FilePickMode::Image,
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
            &["png", "jpg", "jpeg", "webp", "gif"],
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

pub(crate) fn effective_upload_limit(mode: FilePickMode, max_attachment_bytes: u64) -> u64 {
    match mode {
        FilePickMode::Image => max_attachment_bytes.min(MAX_IMAGE_UPLOAD_BYTES),
        FilePickMode::File => max_attachment_bytes,
    }
}

pub(crate) fn read_picked_file_event(
    mode: FilePickMode,
    path: &Path,
    max_attachment_bytes: u64,
    target_chat_id: Option<Uuid>,
) -> Result<DesktopUserEvent, String> {
    let pre_meta =
        std::fs::metadata(path).map_err(|err| format!("Не удалось прочитать файл: {err}"))?;
    if !pre_meta.is_file() {
        return Err("Можно прикреплять только обычные файлы".to_string());
    }
    let effective_limit = effective_upload_limit(mode, max_attachment_bytes);
    let file =
        std::fs::File::open(path).map_err(|err| format!("Не удалось прочитать файл: {err}"))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("Не удалось прочитать файл: {err}"))?;
    if !meta.is_file() {
        return Err("Можно прикреплять только обычные файлы".to_string());
    }
    let size = meta.len();
    if size > effective_limit {
        return Err(format!(
            "Файл слишком большой ({} байт; лимит сервера — {})",
            size,
            format_attachment_limit(effective_limit)
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size.min(effective_limit)).unwrap_or(0));
    file.take(effective_limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Не удалось прочитать файл: {err}"))?;
    if bytes.len() as u64 > effective_limit {
        return Err(format!(
            "Файл слишком большой ({} байт; лимит сервера — {})",
            bytes.len(),
            format_attachment_limit(effective_limit)
        ));
    }
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment.bin")
        .to_string();
    let mime_type = guess_mime_type(path).to_string();
    Ok(DesktopUserEvent::FilePicked {
        target_chat_id,
        mode,
        filename,
        mime_type,
        bytes,
    })
}

pub(crate) fn encode_clipboard_image_event(
    width: usize,
    height: usize,
    rgba: &[u8],
    max_attachment_bytes: u64,
    target_chat_id: Option<Uuid>,
) -> Result<DesktopUserEvent, String> {
    let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
        return Err("Некорректный размер изображения из буфера".to_string());
    };
    if width == 0 || height == 0 {
        return Err("Некорректный размер изображения из буфера".to_string());
    }
    let pixels = u64::from(width).saturating_mul(u64::from(height));
    if width > MAX_UPLOAD_IMAGE_DIM
        || height > MAX_UPLOAD_IMAGE_DIM
        || pixels > MAX_UPLOAD_IMAGE_PIXELS
    {
        return Err(format!(
            "Изображение из буфера слишком большое ({width}x{height}; максимум {} млн пикселей)",
            MAX_UPLOAD_IMAGE_PIXELS / 1_000_000
        ));
    }
    let bytes = rudis_platform::encode_rgba_to_png(width, height, rgba)
        .map_err(|err| format!("Не удалось закодировать изображение: {err}"))?;
    let image_limit = effective_upload_limit(FilePickMode::Image, max_attachment_bytes);
    if bytes.len() as u64 > image_limit {
        return Err(format!(
            "Изображение из буфера слишком большое ({} байт; лимит сервера — {})",
            bytes.len(),
            format_attachment_limit(image_limit)
        ));
    }
    Ok(DesktopUserEvent::FilePicked {
        target_chat_id,
        mode: FilePickMode::Image,
        filename: "clipboard.png".to_string(),
        mime_type: "image/png".to_string(),
        bytes,
    })
}

pub(crate) enum ClipboardCommand {
    Copy(String),
    Paste {
        allow_attachments: bool,
        target_chat_id: Option<Uuid>,
        max_attachment_bytes: u64,
    },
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
                                allow_attachments,
                                target_chat_id,
                                max_attachment_bytes,
                            } => {
                                handle_clipboard_paste(
                                    &mut clipboard,
                                    allow_attachments,
                                    target_chat_id,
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

pub(crate) struct DropFileTask {
    pub(crate) path: PathBuf,
    pub(crate) target_chat_id: Uuid,
    pub(crate) max_attachment_bytes: u64,
}

/// Lazily spawned single background worker with a bounded queue for drag-and-drop
/// file reads so dropping many files cannot spawn unbounded threads or block the UI.
pub(crate) struct LazyDropWorker {
    tx: Option<mpsc::SyncSender<DropFileTask>>,
    proxy: EventLoopProxy<DesktopUserEvent>,
    error_tx: mpsc::Sender<String>,
}

impl LazyDropWorker {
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

    pub(crate) fn enqueue(&mut self, task: DropFileTask) {
        if self.tx.is_none() {
            let (tx, rx) = mpsc::sync_channel::<DropFileTask>(MAX_DROP_QUEUE);
            let proxy = self.proxy.clone();
            let error_tx = self.error_tx.clone();
            if thread::Builder::new()
                .name("rudis-drop-file".to_string())
                .spawn(move || {
                    while let Ok(task) = rx.recv() {
                        let mode = file_pick_mode_for_path(&task.path);
                        match read_picked_file_event(
                            mode,
                            &task.path,
                            task.max_attachment_bytes,
                            Some(task.target_chat_id),
                        ) {
                            Ok(event) => {
                                let _ = proxy.send_event(event);
                            }
                            Err(message) => {
                                let _ = error_tx.send(message);
                                let _ = proxy.send_event(DesktopUserEvent::CoreWake);
                            }
                        }
                    }
                })
                .is_ok()
            {
                self.tx = Some(tx);
            }
        }
        if let Some(tx) = &self.tx
            && let Err(mpsc::TrySendError::Full(_)) = tx.try_send(task)
        {
            let _ = self.error_tx.send(format!(
                "Можно прикрепить не более {MAX_ATTACHMENTS_PER_MSG} файлов к одному сообщению"
            ));
            let _ = self.proxy.send_event(DesktopUserEvent::CoreWake);
        }
    }
}

fn handle_clipboard_paste(
    clipboard: &mut Clipboard,
    allow_attachments: bool,
    target_chat_id: Option<Uuid>,
    max_attachment_bytes: u64,
    proxy: &EventLoopProxy<DesktopUserEvent>,
    error_tx: &mpsc::Sender<String>,
) {
    if allow_attachments {
        if let Ok(image) = clipboard.get_image() {
            match encode_clipboard_image_event(
                image.width,
                image.height,
                &image.rgba,
                max_attachment_bytes,
                target_chat_id,
            ) {
                Ok(event) => {
                    let _ = proxy.send_event(event);
                }
                Err(message) => {
                    let _ = error_tx.send(message);
                    let _ = proxy.send_event(DesktopUserEvent::CoreWake);
                }
            }
            return;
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
                    match read_picked_file_event(mode, &path, max_attachment_bytes, target_chat_id)
                    {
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
    }

    if let Ok(text) = clipboard.get_text() {
        let _ = proxy.send_event(DesktopUserEvent::ClipboardText(text));
    }
}
