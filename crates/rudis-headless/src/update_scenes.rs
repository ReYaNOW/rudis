//! Offscreen UI scenes for the auto-update modal states.

use rudis_core::ui_contract::{UpdateOfferView, UpdateUiState};
use rudis_ui::UiApp;

/// Factory function building a configured [`UiApp`] for offscreen rendering.
pub type SceneFactory = fn() -> UiApp;

fn sample_offer(
    mandatory: bool,
    can_switch_server: bool,
    release_notes: Option<String>,
) -> UpdateOfferView {
    UpdateOfferView {
        current_version: "0.1.0".to_string(),
        latest_version: "0.2.0".to_string(),
        min_supported_version: if mandatory {
            Some("0.2.0".to_string())
        } else {
            None
        },
        release_notes,
        size_bytes: 42_000_000,
        source_host: "rudis.wexy-dev.ru".to_string(),
        download_host: "rudis.wexy-dev.ru".to_string(),
        mandatory,
        can_switch_server,
    }
}

fn with_update_state(mut app: UiApp, update: UpdateUiState) -> UiApp {
    let mut snap = app.snapshot().clone();
    snap.update = update;
    app.apply_snapshot(snap);
    app
}

/// Optional update modal rendered above the filled chat screen with long multiline release notes.
pub fn scene_update_optional() -> UiApp {
    let notes = concat!(
        "Что нового в Rudis 0.2.0:\n",
        "• Автоматическая проверка и установка обновлений клиента с проверкой SHA-256.\n",
        "• Улучшена стабильность голосовых и видеозвонков при потере пакетов и смене сети.\n",
        "• Исправлена прокрутка длинных обсуждений с вложениями и подсветкой блоков кода.\n",
        "• Добавлены горячие клавиши для быстрого переключения микрофона и звука.\n",
        "• Снижено потребление оперативной памяти в простое и ускорен холодный запуск.\n",
        "• Исправлены редкие артефакты сглаживания шрифтов на мониторах с дробным масштабированием.\n",
        "• Обновлены переводы интерфейса и тексты диагностических сообщений об ошибках."
    )
    .to_string();

    with_update_state(
        crate::scene_chat_filled(),
        UpdateUiState::Available {
            info: sample_offer(false, false, Some(notes)),
            dismissed: false,
        },
    )
}

/// Mandatory update modal rendered above the auth login screen.
pub fn scene_update_mandatory() -> UiApp {
    let notes = concat!(
        "Требуется обязательное обновление протокола:\n",
        "• Сервер rudis.wexy-dev.ru требует клиент версии не ниже 0.2.0.\n",
        "• Обновлено шифрование сессии и формат синхронизации медиапотоков."
    )
    .to_string();

    with_update_state(
        crate::scene_auth_login(),
        UpdateUiState::Available {
            info: sample_offer(true, true, Some(notes)),
            dismissed: false,
        },
    )
}

/// Downloading update modal at 45% progress with the Cancel button.
pub fn scene_update_downloading() -> UiApp {
    let total_bytes = 42_000_000;
    let downloaded_bytes = 18_900_000; // 45%
    with_update_state(
        crate::scene_chat_filled(),
        UpdateUiState::Downloading {
            info: sample_offer(false, false, None),
            downloaded_bytes,
            total_bytes,
        },
    )
}

/// Failed update modal showing a SHA-256 verification error with Retry and Quit actions.
pub fn scene_update_error() -> UiApp {
    with_update_state(
        crate::scene_auth_login(),
        UpdateUiState::Failed {
            info: sample_offer(true, false, None),
            message: "Контрольная сумма SHA-256 не совпала. Загруженный пакет повреждён — повторите попытку.".to_string(),
        },
    )
}

/// Manual action required modal with a long space-free archive path and Reveal Path button.
pub fn scene_update_manual_action() -> UiApp {
    with_update_state(
        crate::scene_chat_filled(),
        UpdateUiState::ManualActionRequired {
            info: sample_offer(false, false, None),
            message: "Автоматическая установка недоступна в текущей среде. Распакуйте архив вручную и перезапустите Rudis.".to_string(),
            archive_path: Some(
                "/home/user/.cache/Rudis/updates/run-9f8e7d6c5b4a/Rudis-0.2.0-linux-x86_64.zip"
                    .to_string(),
            ),
        },
    )
}

/// All auto-update modal scenes for headless PNG dumps and layout audits.
pub const UPDATE_SCENES: &[(&str, SceneFactory)] = &[
    ("update-optional", scene_update_optional),
    ("update-mandatory", scene_update_mandatory),
    ("update-downloading", scene_update_downloading),
    ("update-error", scene_update_error),
    ("update-manual-action", scene_update_manual_action),
];
