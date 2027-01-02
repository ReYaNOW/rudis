use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;

use rudis_core::format_human_bytes;
use rudis_platform::{Clipboard, ExternalRequestSink};
use rudis_proto::validation::{
    MAX_ATTACHMENTS_PER_MSG, MAX_IMAGE_UPLOAD_BYTES, MAX_UPLOAD_IMAGE_DIM, MAX_UPLOAD_IMAGE_PIXELS,
};
use rudis_ui::FilePickMode;
use uuid::Uuid;
use winit::event_loop::EventLoopProxy;

use crate::platform_bridges::{DesktopUserEvent, dispatch_dialog_then_background};

const MAX_PASTE_FILES: usize = MAX_ATTACHMENTS_PER_MSG;
const MAX_DROP_QUEUE: usize = MAX_ATTACHMENTS_PER_MSG;
const MAX_AVATAR_PICK_BYTES: u64 = 8 * 1024 * 1024;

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

pub(crate) fn effective_upload_limit(mode: FilePickMode, max_attachment_bytes: u64) -> u64 {
    match mode {
        FilePickMode::Image => max_attachment_bytes.min(MAX_IMAGE_UPLOAD_BYTES),
        FilePickMode::File => max_attachment_bytes,
    }
}

pub(crate) fn spawn_pick_file_dialog(
    sink: ExternalRequestSink,
    proxy: EventLoopProxy<DesktopUserEvent>,
    error_tx: mpsc::Sender<String>,
    mode: FilePickMode,
    max_attachment_bytes: u64,
    target_chat_id: Uuid,
    expected_user_id: Option<Uuid>,
) {
    dispatch_dialog_then_background(
        rudis_platform::native_dialog_requires_main_thread(),
        "rudis-pick-file",
        move || open_pick_file_dialog(&sink, mode),
        move |path| match read_picked_file_event(
            mode,
            &path,
            max_attachment_bytes,
            Some(target_chat_id),
            expected_user_id,
        ) {
            Ok(event) => {
                let _ = proxy.send_event(event);
            }
            Err(message) => {
                let _ = error_tx.send(message);
                let _ = proxy.send_event(DesktopUserEvent::CoreWake);
            }
        },
    );
}

pub(crate) fn spawn_pick_avatar_image(
    sink: ExternalRequestSink,
    proxy: EventLoopProxy<DesktopUserEvent>,
    expected_user_id: Option<Uuid>,
) {
    dispatch_dialog_then_background(
        rudis_platform::native_dialog_requires_main_thread(),
        "rudis-pick-avatar",
        move || open_pick_file_dialog(&sink, FilePickMode::Image),
        move |path| match read_picked_avatar_event(&path, expected_user_id) {
            Ok(event) => {
                let _ = proxy.send_event(event);
            }
            Err(message) => {
                tracing::warn!(error = %message, "avatar image pick failed");
                let _ = proxy.send_event(DesktopUserEvent::AvatarPickFailed {
                    expected_user_id,
                    message,
                });
            }
        },
    );
}

fn is_supported_avatar_image(bytes: &[u8]) -> bool {
    const PNG_MAGIC: &[u8] = b"\x89PNG\r\n\x1a\n";
    const JPEG_MAGIC: &[u8] = &[0xFF, 0xD8, 0xFF];
    bytes.starts_with(PNG_MAGIC)
        || bytes.starts_with(JPEG_MAGIC)
        || (bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP".as_slice()))
        || bytes.starts_with(b"GIF87a")
        || bytes.starts_with(b"GIF89a")
}

pub(crate) fn read_picked_avatar_event(
    path: &Path,
    expected_user_id: Option<Uuid>,
) -> Result<DesktopUserEvent, String> {
    let pre_meta =
        std::fs::metadata(path).map_err(|err| format!("Не удалось прочитать аватар: {err}"))?;
    if !pre_meta.is_file() {
        return Err("Аватар должен быть обычным файлом".to_string());
    }
    let file =
        std::fs::File::open(path).map_err(|err| format!("Не удалось открыть аватар: {err}"))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("Не удалось прочитать метаданные аватара: {err}"))?;
    if !meta.is_file() {
        return Err("Аватар должен быть обычным файлом".to_string());
    }
    let size = meta.len();
    if size > MAX_AVATAR_PICK_BYTES {
        return Err(format!(
            "Файл аватара слишком большой ({size} байт; максимум {MAX_AVATAR_PICK_BYTES})"
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    file.take(MAX_AVATAR_PICK_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Не удалось прочитать аватар: {err}"))?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_AVATAR_PICK_BYTES {
        return Err("Некорректный размер файла аватара".to_string());
    }
    if !is_supported_avatar_image(&bytes) {
        return Err(
            "Неподдерживаемый формат файла аватара (поддерживаются PNG, JPEG, WebP, GIF)"
                .to_string(),
        );
    }
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("avatar.png")
        .to_string();
    Ok(DesktopUserEvent::AvatarPicked {
        expected_user_id,
        filename,
        bytes,
    })
}

pub(crate) fn read_picked_file_event(
    mode: FilePickMode,
    path: &Path,
    max_attachment_bytes: u64,
    target_chat_id: Option<Uuid>,
    expected_user_id: Option<Uuid>,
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
            "Файл слишком большой ({}; лимит сервера — {})",
            format_human_bytes(size),
            format_human_bytes(effective_limit)
        ));
    }
    let mut bytes = Vec::with_capacity(usize::try_from(size.min(effective_limit)).unwrap_or(0));
    file.take(effective_limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Не удалось прочитать файл: {err}"))?;
    if bytes.len() as u64 > effective_limit {
        return Err(format!(
            "Файл слишком большой ({}; лимит сервера — {})",
            format_human_bytes(bytes.len() as u64),
            format_human_bytes(effective_limit)
        ));
    }
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment.bin")
        .to_string();
    let mime_type = guess_mime_type(path).to_string();
    Ok(DesktopUserEvent::FilePicked {
        expected_user_id,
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
    expected_user_id: Option<Uuid>,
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
            "Изображение из буфера слишком большое ({}; лимит сервера — {})",
            format_human_bytes(bytes.len() as u64),
            format_human_bytes(image_limit)
        ));
    }
    Ok(DesktopUserEvent::FilePicked {
        expected_user_id,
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
        expected_user_id: Option<Uuid>,
        max_attachment_bytes: u64,
    },
}

#[derive(Clone)]
enum WorkerEventSink {
    EventLoop(EventLoopProxy<DesktopUserEvent>),
    #[cfg(test)]
    Channel(mpsc::Sender<DesktopUserEvent>),
}

impl WorkerEventSink {
    fn send_event(&self, event: DesktopUserEvent) {
        match self {
            Self::EventLoop(proxy) => {
                let _ = proxy.send_event(event);
            }
            #[cfg(test)]
            Self::Channel(tx) => {
                let _ = tx.send(event);
            }
        }
    }
}

/// Lazily spawned clipboard worker thread so idle memory/threads stay at zero
/// and `arboard` calls never block the `winit` UI thread.
pub(crate) struct LazyClipboardWorker {
    tx: Option<mpsc::Sender<ClipboardCommand>>,
    proxy: WorkerEventSink,
    error_tx: mpsc::Sender<String>,
}

impl LazyClipboardWorker {
    pub(crate) fn new(
        proxy: EventLoopProxy<DesktopUserEvent>,
        error_tx: mpsc::Sender<String>,
    ) -> Self {
        Self {
            tx: None,
            proxy: WorkerEventSink::EventLoop(proxy),
            error_tx,
        }
    }

    #[cfg(test)]
    fn with_sender_for_test(
        tx: mpsc::Sender<ClipboardCommand>,
        event_tx: mpsc::Sender<DesktopUserEvent>,
        error_tx: mpsc::Sender<String>,
    ) -> Self {
        Self {
            tx: Some(tx),
            proxy: WorkerEventSink::Channel(event_tx),
            error_tx,
        }
    }

    fn report_error(&self, message: String) {
        let _ = self.error_tx.send(message);
        self.proxy.send_event(DesktopUserEvent::CoreWake);
    }

    pub(crate) fn send(&mut self, cmd: ClipboardCommand) {
        if self.tx.is_none() {
            let (tx, rx) = mpsc::channel::<ClipboardCommand>();
            let proxy = self.proxy.clone();
            let error_tx = self.error_tx.clone();
            match thread::Builder::new()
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
                                expected_user_id,
                                max_attachment_bytes,
                            } => {
                                handle_clipboard_paste(
                                    &mut clipboard,
                                    allow_attachments,
                                    target_chat_id,
                                    expected_user_id,
                                    max_attachment_bytes,
                                    &proxy,
                                    &error_tx,
                                );
                            }
                        }
                    }
                }) {
                Ok(_) => {
                    self.tx = Some(tx);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to spawn clipboard worker thread");
                    self.report_error(
                        "Не удалось выполнить операцию с буфером обмена: не удалось запустить фоновый обработчик"
                            .to_string(),
                    );
                    return;
                }
            }
        }
        let disconnected = match &self.tx {
            Some(tx) => tx.send(cmd).is_err(),
            None => false,
        };
        if disconnected {
            tracing::warn!("clipboard worker channel disconnected");
            self.tx = None;
            self.report_error(
                "Не удалось выполнить операцию с буфером обмена: фоновый обработчик недоступен"
                    .to_string(),
            );
        }
    }
}

pub(crate) struct DropFileTask {
    pub(crate) path: PathBuf,
    pub(crate) target_chat_id: Uuid,
    pub(crate) expected_user_id: Option<Uuid>,
    pub(crate) max_attachment_bytes: u64,
}

/// Lazily spawned single background worker with a bounded queue for drag-and-drop
/// file reads so dropping many files cannot spawn unbounded threads or block the UI.
pub(crate) struct LazyDropWorker {
    tx: Option<mpsc::SyncSender<DropFileTask>>,
    proxy: WorkerEventSink,
    error_tx: mpsc::Sender<String>,
}

impl LazyDropWorker {
    pub(crate) fn new(
        proxy: EventLoopProxy<DesktopUserEvent>,
        error_tx: mpsc::Sender<String>,
    ) -> Self {
        Self {
            tx: None,
            proxy: WorkerEventSink::EventLoop(proxy),
            error_tx,
        }
    }

    #[cfg(test)]
    fn with_sender_for_test(
        tx: mpsc::SyncSender<DropFileTask>,
        event_tx: mpsc::Sender<DesktopUserEvent>,
        error_tx: mpsc::Sender<String>,
    ) -> Self {
        Self {
            tx: Some(tx),
            proxy: WorkerEventSink::Channel(event_tx),
            error_tx,
        }
    }

    fn report_error(&self, message: String) {
        let _ = self.error_tx.send(message);
        self.proxy.send_event(DesktopUserEvent::CoreWake);
    }

    pub(crate) fn enqueue(&mut self, task: DropFileTask) {
        if self.tx.is_none() {
            let (tx, rx) = mpsc::sync_channel::<DropFileTask>(MAX_DROP_QUEUE);
            let proxy = self.proxy.clone();
            let error_tx = self.error_tx.clone();
            match thread::Builder::new()
                .name("rudis-drop-file".to_string())
                .spawn(move || {
                    while let Ok(task) = rx.recv() {
                        let mode = file_pick_mode_for_path(&task.path);
                        match read_picked_file_event(
                            mode,
                            &task.path,
                            task.max_attachment_bytes,
                            Some(task.target_chat_id),
                            task.expected_user_id,
                        ) {
                            Ok(event) => {
                                proxy.send_event(event);
                            }
                            Err(message) => {
                                let _ = error_tx.send(message);
                                proxy.send_event(DesktopUserEvent::CoreWake);
                            }
                        }
                    }
                }) {
                Ok(_) => {
                    self.tx = Some(tx);
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to spawn drop-file worker thread");
                    self.report_error(
                        "Не удалось обработать перетащенный файл: не удалось запустить фоновый обработчик"
                            .to_string(),
                    );
                    return;
                }
            }
        }
        let send_result = self.tx.as_ref().map(|tx| tx.try_send(task));
        match send_result {
            Some(Ok(())) | None => {}
            Some(Err(mpsc::TrySendError::Full(_))) => {
                self.report_error(format!(
                    "Можно прикрепить не более {MAX_ATTACHMENTS_PER_MSG} файлов к одному сообщению"
                ));
            }
            Some(Err(mpsc::TrySendError::Disconnected(_))) => {
                tracing::warn!("drop-file worker channel disconnected");
                self.tx = None;
                self.report_error(
                    "Не удалось обработать перетащенный файл: фоновый обработчик недоступен"
                        .to_string(),
                );
            }
        }
    }
}

fn handle_clipboard_paste(
    clipboard: &mut Clipboard,
    allow_attachments: bool,
    target_chat_id: Option<Uuid>,
    expected_user_id: Option<Uuid>,
    max_attachment_bytes: u64,
    proxy: &WorkerEventSink,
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
                expected_user_id,
            ) {
                Ok(event) => {
                    proxy.send_event(event);
                }
                Err(message) => {
                    let _ = error_tx.send(message);
                    proxy.send_event(DesktopUserEvent::CoreWake);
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
                    match read_picked_file_event(
                        mode,
                        &path,
                        max_attachment_bytes,
                        target_chat_id,
                        expected_user_id,
                    ) {
                        Ok(event) => {
                            proxy.send_event(event);
                        }
                        Err(message) => {
                            let _ = error_tx.send(message);
                            proxy.send_event(DesktopUserEvent::CoreWake);
                        }
                    }
                }
                return;
            }
        }
    }

    if let Ok(text) = clipboard.get_text() {
        proxy.send_event(DesktopUserEvent::ClipboardText(text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_picked_avatar_event_accepts_supported_magic_bytes() {
        let dir = std::env::temp_dir().join(format!("rudis-avatar-ok-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        let cases: &[(&str, &[u8])] = &[
            ("a.png", b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR"),
            ("a.jpg", &[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]),
            ("a.webp", b"RIFF\x24\x00\x00\x00WEBPVP8 "),
            ("a.gif", b"GIF89a\x01\x00\x01\x00"),
            ("b.gif", b"GIF87a\x01\x00\x01\x00"),
        ];

        let user_id = Uuid::new_v4();
        for (name, payload) in cases {
            let path = dir.join(name);
            std::fs::write(&path, payload).unwrap();
            let ev = read_picked_avatar_event(&path, Some(user_id))
                .unwrap_or_else(|e| panic!("expected {name} to succeed, got: {e}"));
            match ev {
                DesktopUserEvent::AvatarPicked {
                    expected_user_id,
                    filename,
                    bytes,
                } => {
                    assert_eq!(expected_user_id, Some(user_id));
                    assert_eq!(filename, *name);
                    assert_eq!(bytes.as_slice(), *payload);
                }
                other => panic!("unexpected event for {name}: {other:?}"),
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_picked_avatar_event_rejects_unsupported_empty_and_oversized() {
        let dir = std::env::temp_dir().join(format!("rudis-avatar-err-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let user_id = Some(Uuid::new_v4());

        let empty_path = dir.join("empty.png");
        std::fs::write(&empty_path, b"").unwrap();
        let empty_err =
            read_picked_avatar_event(&empty_path, user_id).expect_err("empty file must fail");
        assert!(
            empty_err.contains("размер"),
            "unexpected empty file error: {empty_err}"
        );

        let text_path = dir.join("fake.png");
        std::fs::write(&text_path, b"not an image at all").unwrap();
        let text_err = read_picked_avatar_event(&text_path, user_id)
            .expect_err("unsupported format must fail");
        assert!(
            text_err.contains("Неподдерживаемый формат"),
            "unexpected format error: {text_err}"
        );

        let riff_wav_path = dir.join("sound.webp");
        std::fs::write(&riff_wav_path, b"RIFF\x24\x00\x00\x00WAVEfmt ").unwrap();
        let riff_err = read_picked_avatar_event(&riff_wav_path, user_id)
            .expect_err("RIFF/WAVE must not be accepted as WebP");
        assert!(
            riff_err.contains("Неподдерживаемый формат"),
            "unexpected RIFF error: {riff_err}"
        );

        let big_path = dir.join("huge.png");
        let mut big_bytes = vec![0u8; (MAX_AVATAR_PICK_BYTES as usize) + 1];
        big_bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        std::fs::write(&big_path, &big_bytes).unwrap();
        let big_err =
            read_picked_avatar_event(&big_path, user_id).expect_err(">8 MiB avatar must fail");
        assert!(
            big_err.contains("слишком большой"),
            "unexpected oversized error: {big_err}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lazy_drop_worker_reports_error_and_clears_sender_when_disconnected() {
        let (drop_tx, drop_rx) = mpsc::sync_channel::<DropFileTask>(MAX_DROP_QUEUE);
        drop(drop_rx);
        let (event_tx, event_rx) = mpsc::channel();
        let (error_tx, error_rx) = mpsc::channel();
        let mut worker = LazyDropWorker::with_sender_for_test(drop_tx, event_tx, error_tx);

        worker.enqueue(DropFileTask {
            path: PathBuf::from("report.pdf"),
            target_chat_id: Uuid::new_v4(),
            expected_user_id: Some(Uuid::new_v4()),
            max_attachment_bytes: 1024,
        });

        assert!(
            worker.tx.is_none(),
            "dead drop-file sender must be cleared after disconnect"
        );
        let error = error_rx
            .try_recv()
            .expect("disconnected drop worker must emit a user-facing error");
        assert!(
            error.contains("фоновый обработчик недоступен"),
            "unexpected disconnect error: {error}"
        );
        assert!(matches!(
            event_rx.try_recv(),
            Ok(DesktopUserEvent::CoreWake)
        ));
    }

    #[test]
    fn lazy_drop_worker_reports_error_when_queue_is_full() {
        let (drop_tx, _drop_rx) = mpsc::sync_channel::<DropFileTask>(1);
        drop_tx
            .try_send(DropFileTask {
                path: PathBuf::from("first.txt"),
                target_chat_id: Uuid::new_v4(),
                expected_user_id: Some(Uuid::new_v4()),
                max_attachment_bytes: 1024,
            })
            .expect("first slot must fit");
        let (event_tx, event_rx) = mpsc::channel();
        let (error_tx, error_rx) = mpsc::channel();
        let mut worker = LazyDropWorker::with_sender_for_test(drop_tx, event_tx, error_tx);

        worker.enqueue(DropFileTask {
            path: PathBuf::from("overflow.txt"),
            target_chat_id: Uuid::new_v4(),
            expected_user_id: Some(Uuid::new_v4()),
            max_attachment_bytes: 1024,
        });

        assert!(
            worker.tx.is_some(),
            "full queue must keep the live worker sender"
        );
        let error = error_rx
            .try_recv()
            .expect("full drop queue must emit a user-facing error");
        assert!(
            error.contains("не более"),
            "unexpected full-queue error: {error}"
        );
        assert!(matches!(
            event_rx.try_recv(),
            Ok(DesktopUserEvent::CoreWake)
        ));
    }

    #[test]
    fn lazy_clipboard_worker_reports_error_and_clears_sender_when_disconnected() {
        let (clip_tx, clip_rx) = mpsc::channel::<ClipboardCommand>();
        drop(clip_rx);
        let (event_tx, event_rx) = mpsc::channel();
        let (error_tx, error_rx) = mpsc::channel();
        let mut worker = LazyClipboardWorker::with_sender_for_test(clip_tx, event_tx, error_tx);

        worker.send(ClipboardCommand::Copy("hello".to_string()));

        assert!(
            worker.tx.is_none(),
            "dead clipboard sender must be cleared after disconnect"
        );
        let error = error_rx
            .try_recv()
            .expect("disconnected clipboard worker must emit a user-facing error");
        assert!(
            error.contains("фоновый обработчик недоступен"),
            "unexpected clipboard disconnect error: {error}"
        );
        assert!(matches!(
            event_rx.try_recv(),
            Ok(DesktopUserEvent::CoreWake)
        ));
    }
}
