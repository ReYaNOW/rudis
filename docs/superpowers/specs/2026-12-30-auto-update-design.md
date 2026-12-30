# Спека: Система автообновления Rudis

Дата: 2026-12-30 (rev3)
Ветка / worktree: `feat/auto-update` (`.worktrees/auto-update`)
Охват: `rudis-proto`, `rudis-server`, `rudis-platform`, `rudis-core`, `rudis-ui`, `rudis-desktop`, `rudis-headless`, `scripts/`, `deploy/homesrv/` (0 миграций БД).

## 1. Цель и поведение глазами пользователя

При запуске `rudis-desktop` автоматически проверяет манифест версий на сервере (базовый сервер по умолчанию — `https://rudis.wexy-dev.ru`, его больше не нужно вводить вручную на экране входа, но можно изменить на любой другой):

1. **Вышла `minor`- или `patch`-версия** (например, `0.1.0 → 0.1.1` или `0.1.0 → 0.2.0` при `current >= min_supported_version`):
   - Клиент продолжает обычный запуск (экран входа или автологин в чат) и показывает поверх всего интерфейса необязательную модалку обновления с номером новой версии, хостом-источником, кратким описанием изменений (`release_notes`) и размером загрузки.
   - Пользователь может нажать **«Обновить»** (автоматическое скачивание архива с прогрессом, проверка SHA-256, безопасная подмена обоих бинарей `rudis-desktop` и `rudis-media-worker` и перезапуск) или **«Позже»** (скрывает модалку до следующего запуска приложения).
2. **Вышла несовместимая версия** (`latest.major > current.major`, либо `current < min_supported_version`, если `min_supported_version` задано в манифесте):
   - Клиент **блокирует вход в приложение** (не переходит в `Authenticated`, не поднимает WebSocket, но сохраняет существующий refresh-токен в системном хранилище для автоматического входа после обновления).
   - Поверх экрана отображается блокирующая модалка без кнопок «Позже» / «Закрыть» (не закрывается по `Esc` или клику по фону). Для базового сервера и сохранённой сессии доступны только **«Обновить сейчас»** и **«Выйти»**.
   - Аналогичная проверка выполняется перед отправкой учётных данных при ручном входе (`Login` / `Register` / `GuestLogin`), если пользователь ввёл адрес другого сервера. Если блокировка пришла именно от вручную введённого стороннего сервера (без сохранённой сессии), дополнительно доступна кнопка **«Сменить сервер»**, возвращающая на экран входа.
3. **Сервер недоступен или обновления не настроены (`404` / `429` / `5xx` / таймаут / сетевая ошибка / не-loopback `http://`):**
   - Стартовая проверка и проверка при входе работают по принципу **fail-open**: логируется предупреждение, экран входа и сохранённая сессия не блокируются.

## 2. Принятые решения

| # | Вопрос | Решение |
|---|---|---|
| Q1 | Откуда клиент берёт сервер для проверки обновлений при старте? | Базовый сервер по умолчанию — `https://rudis.wexy-dev.ru` (переопределяемый при сборке через `RUDIS_DEFAULT_SERVER_URL`). Он предзаполнен в поле сервера на экране входа (для чата вводить не нужно, можно сменить вручную) и используется для проверки обновлений при отсутствии сохранённой сессии. При наличии сохранённой сессии стартовая проверка идёт по `stored.server_url`; при ручном входе на другой сервер — по введённому URL. При 404/сетевой ошибке/5xx — fail-open. |
| Q2 | Как `rudis-server` хранит манифест и раздаёт файлы? | Опциональный каталог на диске через `RUDIS_RELEASES_DIR` с `manifest.json` и (опционально) локальными архивами. Чтение `manifest.json` с кэшем по метаданным файла (без перезапуска сервера при выкладке). Два публичных эндпоинта: `GET /api/v1/updates/manifest` и `GET /api/v1/updates/artifacts/{filename}`. В манифесте допустимы и внешние `https://` URL. |
| Q3 | Формат пакета и случай отсутствия прав записи (например `Program Files`)? | Единый `.zip` на все ОС с обоими бинарями (`rudis-desktop` + `rudis-media-worker` для Linux/Windows; `Rudis.app` для macOS). На Windows без прав записи в каталог установки: если в манифесте задан `installer_url` + `installer_sha256`, скачиваем и проверяем `.exe` установщик, запускаем его из не-повышенного helper-процесса через `ShellExecuteExW("runas", ...)` с `/SILENT /SUPPRESSMSGBOXES /ALLUSERS` (повышается только дочерний `setup.exe`, а не-повышенный helper по завершении перезапускает клиент от исходного пользователя и очищает staging); иначе показываем понятное сообщение и кнопку «Открыть папку». |
| Q4 | Поведение для `patch`, «Позже» и `0.x`? | `patch` ведёт себя как `minor` (необязательное предложение). «Позже» скрывает модалку до следующего запуска приложения. Обязательная блокировка включается при `latest.major > current.major` **или** `current < min_supported_version` (опциональное поле в манифесте). |
| Q5 | Охват ветки `.worktrees/auto-update` и проверка подлинности? | Полный охват в `.worktrees/auto-update`: 6 крейтов + `rudis-headless`, скрипты упаковки/генерации манифеста (`scripts/`, включая `build_windows.py`, `build_macos.py`, `build_linux.py`, `build_manifest.py`) и volume релизов в `deploy/homesrv/docker-compose.yml` + прокси в `openresty/rudis.conf`. Проверка подлинности: `HTTPS (rustls) + SHA-256` из манифеста (без Ed25519 в ядре). |

## 3. Версионирование, ошибки и формат манифеста (`rudis-proto`)

### 3.1. Источник версии клиента и `AppVersion`
- Единый источник версии — `[workspace.package] version` в корневом `Cargo.toml`.
- `crates/rudis-desktop/Cargo.toml` и остальные крейты workspace (где задан литерал `version = "0.1.0"`) переводятся на `version.workspace = true`, чтобы `env!("CARGO_PKG_VERSION")` во всех крейтах и скриптах сборки всегда совпадал.
- Вводится строгий тип `AppVersion { pub major: u64, pub minor: u64, pub patch: u64 }` в `rudis-proto::updates`:
  - Парсит ровно три ASCII-десятичных компонента `MAJOR.MINOR.PATCH` без пробелов, префикса `v`, prerelease-суффиксов и ведущих нулей (кроме одиночного `0`).
  - Реализует `Ord`, `PartialOrd`, `Eq`, `Display`, `FromStr`; сериализуется и десериализуется в JSON строго как строка `"MAJOR.MINOR.PATCH"`.

### 3.2. Расширение `ErrorCode` (`crates/rudis-proto/src/error.rs`)
В закрытый enum `ErrorCode` (`#[serde(rename_all = "SCREAMING_SNAKE_CASE")]`) добавляются два варианта (с обновлением `ErrorCode::ALL`, `http_status()`, `Display` и теста `error_code_serde_roundtrip`):
- `UpdatesNotConfigured` → `"UPDATES_NOT_CONFIGURED"` (HTTP `404 Not Found`)
- `UpdateManifestInvalid` → `"UPDATE_MANIFEST_INVALID"` (HTTP `503 Service Unavailable`)

### 3.3. Схема `manifest.json` (`UpdateManifestDto`)
```json
{
  "schema_version": 1,
  "version": "0.2.0",
  "min_supported_version": "0.1.0",
  "published_at": "2026-12-30T12:00:00Z",
  "release_notes": "Исправлены ошибки звука и улучшена стабильность.",
  "targets": {
    "linux-x86_64": {
      "url": "/api/v1/updates/artifacts/Rudis-0.2.0-linux-x86_64.zip",
      "sha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
      "size_bytes": 18432000
    },
    "windows-x86_64": {
      "url": "/api/v1/updates/artifacts/Rudis-0.2.0-x86_64-portable.zip",
      "sha256": "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210",
      "size_bytes": 21504000,
      "installer_url": "/api/v1/updates/artifacts/Rudis-0.2.0-x86_64-setup.exe",
      "installer_sha256": "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789",
      "installer_size_bytes": 22100000
    },
    "macos-aarch64": {
      "url": "/api/v1/updates/artifacts/Rudis-0.2.0-aarch64-apple-darwin.zip",
      "sha256": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
      "size_bytes": 24117248
    }
  }
}
```
В `crates/rudis-proto/Cargo.toml` подключается `url = { workspace = true }` для строгой валидации URL.

### 3.4. Инварианты и валидация `UpdateManifestDto::validate()`
- `schema_version == 1` (иначе ошибка валидации).
- `version`: валидный `AppVersion`.
- `min_supported_version`: `Option<AppVersion>`; если `Some`, то `min_supported_version <= version`.
- `published_at`: `Option<DateTime<Utc>>` (RFC 3339, если задано).
- `release_notes`: `Option<String>`; если `Some`, длина не более `4096` байт; запрещены NUL и управляющие символы, кроме `\n`, `\r` и `\t` (перед отображением и в `build_manifest.py` `\r\n` и одиночный `\r` нормализуются в `\n`).
- `targets`: `BTreeMap<String, UpdateTargetDto>`, непустой словарь (до 16 записей); разрешённые ключи таргетов:
  - `linux-x86_64`, `linux-aarch64`
  - `windows-x86_64`, `windows-aarch64`
  - `macos-aarch64`, `macos-x86_64`, `macos-universal`
- Для каждого `UpdateTargetDto`:
  - `sha256`: строго 64 lowercase ASCII hex-символа (`0-9a-f`).
  - `size_bytes`: `1..=268_435_456` (максимум `256 MiB`).
  - `url`: непустая строка до 2048 байт; либо относительный путь строго вида `/api/v1/updates/artifacts/<valid_filename>`, либо абсолютный URL со схемой `https://` с валидным хостом и **без userinfo** (`username().is_empty() && password().is_none()`). Для локальных тестов допустим `http://` строго на loopback (`127.0.0.1`, `localhost`, `[::1]`) без userinfo.
  - `installer_url`, `installer_sha256`, `installer_size_bytes`: либо все три `Some`, либо все три `None`. При `Some` действуют те же правила, что для `url`/`sha256`/`size_bytes`, **плюс** путь `installer_url` обязан оканчиваться на `.exe` (ASCII case-insensitive).
- **Отсутствие коллизий локальных артефактов:** если два поля (`url` / `installer_url` разных таргетов) ссылаются на одно и то же локальное имя `/api/v1/updates/artifacts/<filename>`, их `(sha256, size_bytes)` обязаны совпадать; иначе `validate()` возвращает ошибку.
- Правило валидации `<valid_filename>` (общее для `rudis-proto` и `rudis-server`):
  - длина `1..=128` символов;
  - только ASCII `[A-Za-z0-9._-]`;
  - не начинается с `.`;
  - не содержит подстроку `..`;
  - не равно `manifest.json` (в любом регистре).

### 3.5. Правила оценки обновления (`evaluate_update`)
Чистая функция `evaluate_update(current: AppVersion, manifest: &UpdateManifestDto, target_key: &str) -> UpdateEvaluation`:
1. Если `manifest.version <= current` → `UpdateEvaluation::UpToDate` (даунгрейды не предлагаются).
2. `mandatory = manifest.version.major > current.major || manifest.min_supported_version.is_some_and(|min| current < min)`.
3. Резолв таргета: `manifest.targets.get(target_key)`; если `target_key` начинается с `macos-` и точного совпадения нет — fallback на `manifest.targets.get("macos-universal")`.
4. Таргет найден → `UpdateEvaluation::Available { mandatory, target }`.
5. Таргет не найден:
   - `mandatory == true` → `UpdateEvaluation::MandatoryUnsupportedPlatform` (вход блокируется);
   - `mandatory == false` → `UpdateEvaluation::UpToDate`.

## 4. Эндпоинты и хранение на `rudis-server`

### 4.1. Конфигурация и кэш манифеста
- В `ServerConfig` (`crates/rudis-server/src/config.rs`) добавляется `pub releases_dir: Option<PathBuf>`, читаемое из `RUDIS_RELEASES_DIR` (пустое/незаданное → `None`).
- Отсутствие каталога `releases_dir` или `manifest.json` при старте сервера **не роняет** `rudis-server` (пишется `tracing::info!`/`warn!`).
- В `crates/rudis-server/Cargo.toml` добавляется `[target.'cfg(unix)'.dependencies] libc = "0.2"` для `O_NOFOLLOW`.
- Кэш манифеста в `AppState`: `Arc<tokio::sync::RwLock<Option<CachedManifest>>>`, где хранятся:
  - метаданные файла `(modified: SystemTime, len: u64, file_id)` (на Unix `(dev, ino)` для отслеживания `rename` даже в ту же секунду; на не-Unix `(modified, len)`),
  - сырые байты `Bytes`,
  - `etag: String` (SHA-256 hex сырых байтов),
  - распарсенный и провалидированный `UpdateManifestDto`,
  - `allowed_artifacts: HashMap<String, (String, u64)>` — белый список локальных `<filename>` из `url` и `installer_url` вида `/api/v1/updates/artifacts/<filename>` с их `(sha256, size_bytes)`.
- Чтение `manifest.json` выполняется через `tokio::fs` вне write-lock (на Unix открытие с `O_NOFOLLOW`, проверка `fstat` что это regular file и `len <= 256 KiB`), после чего парсинг и `validate()`.
- **Fail-closed при ошибках и сброс кэша:**
  - `releases_dir == None` или `manifest.json` отсутствует (`NotFound`) → сброс кэша (`*guard = None`), ответ `404` (`ErrorCode::UpdatesNotConfigured`).
  - `manifest.json` является симлинком, превышает `256 KiB`, не читается (`EACCES`) или не проходит парсинг/`validate()` → сброс кэша (`*guard = None`), `tracing::error!`, ответ `503` (`ErrorCode::UpdateManifestInvalid`).

### 4.2. Публичные роуты, rate-limit и модель угроз
`RateLimiter` (`crates/rudis-server/src/auth.rs`) расширяется отдельными per-IP скоупами (не разделяя бакет с `ip_auth` 10 req/min):
- `UpdateManifest`: `60 req / 60 s` на клиентский IP (с учётом `TRUSTED_PROXY_CIDRS`).
- `UpdateArtifact`: `20 req / 60 s` на клиентский IP.

В `build_router` (`crates/rudis-server/src/lib.rs`) добавляются два публичных read-only `GET`-маршрута (без `AuthUser`):

1. **`GET /api/v1/updates/manifest`**
   - Проверка rate-limit `UpdateManifest`.
   - Разбор заголовка `If-None-Match` по RFC 9110 (`*`, кавычки `"<etag>"`, `W/"<etag>"`, списки через запятую): при совпадении с `etag` → `304 Not Modified` с `ETag: "<etag>"` и `Cache-Control: no-cache`.
   - Иначе `200 OK`, `Content-Type: application/json`, `Cache-Control: no-cache`, `ETag: "<etag>"`, `X-Content-Type-Options: nosniff`.

2. **`GET /api/v1/updates/artifacts/{filename}`**
   - Проверка rate-limit `UpdateArtifact`.
   - Валидация `filename` по правилу раздела 3.4 (нарушение → `400 Bad Request`).
   - Получение актуального кэша `manifest.json` и проверка наличия `filename` в `allowed_artifacts` (отсутствует → `404 Not Found`).
   - Проверка, что `releases_dir` существует, открытие файла с `O_NOFOLLOW` на Unix (`symlink_metadata` на не-Unix) и проверка `fstat` **на открытом дескрипторе**:
     - `NotFound` → `404 Not Found`;
     - не regular file или `metadata.len() != expected_size_bytes` → `tracing::error!`, `503 Service Unavailable` (`ErrorCode::UpdateManifestInvalid`) — исключает раздачу недокопированного или подменённого файла под чужим `ETag` и 1-часовым кэшем.
   - Стриминг через `tokio_util::io::ReaderStream`, заголовки: `Content-Type: application/octet-stream`, `Content-Length`, `ETag: "<sha256 из манифеста>"`, `Content-Disposition: attachment; filename="<filename>"`, `Cache-Control: public, max-age=3600`, `X-Content-Type-Options: nosniff`.

### 4.3. Деплой (`deploy/homesrv/`)
- `deploy/homesrv/docker-compose.yml`: в сервис `rudis-server` добавляется env `RUDIS_RELEASES_DIR: /var/lib/rudis/releases` и bind-mount `${RELEASES_DIR:-./releases}:/var/lib/rudis/releases:ro`. Поскольку контейнер работает от `USER rudis` (`uid 10001`), каталог `./releases` на хосте должен иметь права `0755`, а `manifest.json` и все архивы — `0644` (гарантируется скриптами из раздела 8).
- `deploy/homesrv/openresty/rudis.conf`: добавляется полный блок до `location /api/v1/`:
  ```nginx
  location ^~ /api/v1/updates/artifacts/ {
      proxy_pass http://rudis_backend;
      proxy_http_version 1.1;
      proxy_buffering off;
      gzip off;
      proxy_read_timeout 600s;
      proxy_send_timeout 600s;
      send_timeout 600s;
      proxy_set_header Connection "";
      proxy_set_header Host $host;
      proxy_set_header X-Real-IP $remote_addr;
      proxy_set_header X-Forwarded-For $remote_addr;
      proxy_set_header X-Forwarded-Proto https;
  }
  ```

## 5. Клиентское ядро (`rudis-core`) и интеграция со стартом/входом

### 5.1. Константа базового сервера и `CoreRuntimeConfig`
- В `rudis-core`:
  ```rust
  pub const DEFAULT_SERVER_URL: &str = match option_env!("RUDIS_DEFAULT_SERVER_URL") {
      Some(url) if !url.is_empty() => url,
      _ => "https://rudis.wexy-dev.ru",
  };
  ```
- В `CoreRuntimeConfig` (`crates/rudis-core/src/runtime.rs`) добавляются поля:
  - `pub default_server_url: Option<String>`
  - `pub current_version: AppVersion` (по умолчанию из `env!("CARGO_PKG_VERSION")`)
  - `pub target_platform: String` (compile-time определение текущей ОС/архитектуры: `linux-x86_64`, `windows-x86_64`, `macos-aarch64` и т.д.)
  - `pub update_installer: Arc<dyn UpdateInstaller>`
- **Изоляция тестов:** `CoreRuntimeConfig::default()` задаёт `default_server_url: None` и `NoopUpdateInstaller`, чтобы все существующие тесты (`rudis-core`, `e2e_core_server.rs`, `e2e_rtc_call.rs`) не делали сетевых походов в интернет. Реальный `Some(DEFAULT_SERVER_URL.to_owned())` и `PlatformUpdateInstaller` передаются явно через `CoreRuntimeConfig::for_desktop(...)` в `crates/rudis-desktop/src/main.rs`.

### 5.2. Абстракция установщика (`UpdateInstaller` trait)
В `crates/rudis-core/src/traits.rs` добавляется `UpdateInstaller: Send + Sync + std::fmt::Debug + 'static` (без зависимости `rudis-core` от `rudis-platform`; `CoreRuntimeConfig` сохраняет `#[derive(Clone, Debug)]`):
- `fn check_install_target(&self) -> UpdateTargetAccess` (`Writable`, `ReadOnlyRequiresElevation { install_dir }`, `Unsupported { reason }`).
- `fn staging_root(&self) -> Result<PathBuf, UpdateError>` (`<app_paths.cache>/updates`).
- `fn prepare_update(&self, staged_archive: &Path, kind: StagedArtifactKind, version: &str) -> Result<PreparedUpdate, UpdateError>` — распаковывает и валидирует архив/установщик (для `WindowsInstaller` проверяет PE `MZ` + допустимый COFF `Machine` для WOW64/нативной архитектуры и подготавливает `stage-<rand>/` с копией текущего `rudis-desktop.exe` и проверенным `setup.exe`); на Linux выполняет атомарную подмену бинарей с откатом ещё при открытом UI.
- `fn take_last_update_error(&self) -> Option<String>` — однократно читает и удаляет `<app_paths.state>/last-update-error.txt`.
- `fn cleanup_stale_staging(&self)` — best-effort уборка старых `run-*`/`stage-*` каталогов и `*.bak.*` от прерванных прошлых попыток.
- `fn notify_restart_ready(&self, prepared: PreparedUpdate)` — отправляет `DesktopUserEvent::RestartForUpdate(prepared)` в `rudis-desktop`.

Все блокирующие методы `UpdateInstaller` (`check_install_target`, `prepare_update`, `take_last_update_error`, `cleanup_stale_staging`) вызываются из `CoreWorker` строго через `tokio::task::spawn_blocking`.

### 5.3. HTTPS-клиент обновлений и матрица отказов
Для всех запросов обновлений (и `GET /api/v1/updates/manifest`, и скачивания артефакта/установщика) используется выделенный `reqwest::Client` с единой политикой безопасности:
- `redirect::Policy::custom`: не более `5` переходов; на каждом hop проверяется схема:
  - разрешён только `https://` без userinfo;
  - `http://` (без userinfo) разрешён **строго** когда и исходный `server_url`, и текущий hop указывают на loopback (`localhost`, `127.0.0.1`, `[::1]`).
  - Любой downgrade `https:// → http://` или переход на другую схему немедленно отклоняется.
- Отключены cookie store и заголовок `Authorization`; для loopback включён `.no_proxy()`.
- Если сам `server_url` — не-loopback `http://`: проверка обновлений пропускается с `tracing::warn!` (fail-open `UpToDate`), чтобы исключить и MITM-подмену, и дедлок на `Mandatory`.
- Для манифеста: клиентский лимит чтения тела `256 KiB` (чтение чанками с обрывом при превышении до `serde_json::from_slice`).
- Для артефакта: заголовок `Accept-Encoding: identity`, таймаут `600 s`, ранняя проверка `Content-Length` (если присутствует и `!= expected_size_bytes` → немедленная ошибка до выкачивания тела), поточная запись чанков в `<staging_root>/run-<rand>/<artifact_filename>` с одновременным подсчётом `sha2::Sha256` (обрыв при превышении `expected_size_bytes` или `256 MiB`).
- **Матрица HTTP-кодов:**
  - Стартовая проверка и проверка перед входом: `200` → `evaluate_update`; `404` / `429` / `5xx` / таймаут / сетевая ошибка / невалидный JSON → **fail-open** (`Idle` + `tracing::warn!`).
  - `RetryUpdate`: сетевые ошибки, `429`, `5xx`, невалидный JSON → `Failed` с понятной причиной; `404` или `UpToDate` (релиз откатили на сервере) → `Idle`; `MandatoryUnsupportedPlatform` (если сервер убрал платформу из манифеста) → `UpdateUiState::MandatoryUnsupported`.

### 5.4. Конкурентность `CoreWorker::run` и жизненный цикл проверок
1. **Инициализация без зависания `shutdown_rx`:**
   - При старте `CoreWorker::run` в одном `spawn_blocking` вызывает `cleanup_stale_staging()` и `take_last_update_error()`. Если найдена ошибка прошлого отката: при `LoggedOut` она записывается в `auth_error`, при успешном автологине — в `status_banner` (если асинхронная проверка затем находит доступное обновление и переводит `update` в `UpdateUiState::Failed` с этим текстом, дублирующий `auth_error` очищается).
   - **С сохранённой сессией (`StoredSession`):** проверка манифеста на `stored.server_url` (таймаут `8 s`, connect `5 s`) и последующий `restore_stored_session()` оборачиваются в `tokio::select!` с `shutdown_rx` (гарантирует мгновенное завершение при закрытии окна, `SIGTERM`, `--smoke-exit-ms` и `measure_rss.py`).
     - `Mandatory` / `MandatoryUnsupportedPlatform`: `restoring_session = false`, `auth_phase = LoggedOut`, refresh-токен в `SecretStore` **не удаляется**, `update` переходит в блокирующее состояние (`can_switch_server = false`).
     - `Optional` / `UpToDate` / fail-open: выполняется штатный `restore_stored_session()`; при `Optional` модалка рисуется поверх приложения.
   - **Без сохранённой сессии:** `state.server_url` инициализируется `default_server_url` (если задан), а стартовая проверка манифеста и начальный `ProbeServerInfo` запускаются фоновыми `tokio::spawn`-задачами с отменой по `watch::Sender<bool>` и `check_generation: u64`, доставляя результат через `mpsc`-канал в главный `select!` цикла `CoreWorker::run`.
2. **Защита от гонок между серверами и ручной вход (`Login`, `Register`, `GuestLogin`):**
   - `checked_server_url: Option<String>` (нормализованный `normalize_base_url`) запоминается **только** после не-блокирующего валидного HTTP-исхода (`UpToDate` / `Optional` / `404`), и **никогда** при `Mandatory` / `MandatoryUnsupportedPlatform`, сетевой ошибке, таймауте или `5xx`.
   - При поступлении `Login` / `Register` / `GuestLogin` на `target_url`:
     - Если `checked_server_url != Some(normalized_target)` (включая случай, когда стартовая проверка на тот же URL ещё идёт, ранее упала по сети или давала `Mandatory`): инкрементируется `check_generation` (отменяя фоновую проверку), старое `update`-состояние от другого сервера сбрасывается в `Idle`, и **до** отправки учётных данных выполняется проверка манифеста на `target_url` (таймаут `5 s`, под `select!` с `shutdown_rx`).
     - Если `Mandatory` / `MandatoryUnsupportedPlatform`: вход прерывается, `auth_phase = LoggedOut`, сессия не сохраняется, `checked_server_url` не кэшируется. Если `normalized_target` отличается от `default_server_url` и нет сохранённой сессии, выставляется `can_switch_server = true`.
     - Если `Optional`: сохраняется новое предложение от `target_url` в `update`, и вход продолжается штатно.
     - Если `UpToDate` / `404` / fail-open: `update` остаётся `Idle`, вход продолжается штатно.
3. **Выбор цели до скачивания, загрузка, проверка SHA-256, отмена и остановка медиа:**
   - Задача загрузки запускается отдельным `tokio::spawn` (`single-flight`: повторный `StartUpdateDownload` или `RetryUpdate` во время `Downloading`/`Verifying`/`Installing` игнорируется) с отменой через `tokio::sync::watch<bool>` (без новой фичи `tokio-util/sync`) и `mpsc`-каналом событий `UpdateTaskEvent` в главный `select!`.
   - **До начала скачивания** вызывается `spawn_blocking(installer.check_install_target())`:
     - `UpdateTargetAccess::Unsupported { reason }` (например, macOS `AppTranslocation`) → немедленный переход в `ManualActionRequired { info, message: reason, archive_path: None }` без скачивания;
     - `UpdateTargetAccess::ReadOnlyRequiresElevation { .. }` на Windows при наличии `installer_url` + `installer_sha256` + `installer_size_bytes` → выбирается артефакт `StagedArtifactKind::WindowsInstaller` с параметрами `(installer_url, installer_sha256, installer_size_bytes)`, а в `UpdateOfferView` обновляются `size_bytes` и `download_host` для отображения в `Downloading`;
     - `UpdateTargetAccess::ReadOnlyRequiresElevation { .. }` в остальных случаях (нет `installer_url` на Windows, либо Linux/macOS без прав записи) → выбирается `(url, sha256, size_bytes)` для ручной установки после проверки;
     - `UpdateTargetAccess::Writable` → выбирается `StagedArtifactKind::ZipArchive` с `(url, sha256, size_bytes)`.
   - Прогресс публикуется в `AppStateSnapshot` с троттлингом не чаще 1 раза в `80 ms` (и обязательно на 100%).
   - При переходе в `Downloading` (а также пока активно `Mandatory`/`Verifying`/`Installing`) подавляется/останавливается ringtone входящих звонков.
   - **После проверки `size_bytes` и `SHA-256`:**
     - `ReadOnlyRequiresElevation` (если не выбран `WindowsInstaller`) → проверенный `.zip` сохраняется в `<staging_root>/run-<rand>/<filename>`, переход в `ManualActionRequired { info, message, archive_path: Some(...) }`.
     - `Writable` (`ZipArchive`) или Windows `ReadOnlyRequiresElevation` с `installer_url` (`WindowsInstaller`) → в `spawn_blocking` вызывается `installer.prepare_update(staged_path, kind, version)`.
   - **После** успешного `prepare_update` (чтобы ошибка распаковки/валидации не рвала активный звонок), прямо перед `notify_restart_ready`: `CoreWorker` вызывает `call_fsm.leave_call` (если в звонке) и `call_fsm.force_reset` (останавливает звонок, mic test, camera preview, ringtone и `rudis-media-worker`), переводит `update` в `ReadyToRestart` и вызывает `installer.notify_restart_ready(prepared)`.
   - При `CancelUpdateDownload` во время `Downloading` или при `shutdown_rx`: посылается сигнал в `watch`-канал отмены, задача абортается, временный `run-*` каталог удаляется; при `CancelUpdateDownload` состояние возвращается в `Available { mandatory, dismissed: false, .. }`.

### 5.5. Контракт `UpdateUiState`, `CoreCommand` и `UiAction`
В `crates/rudis-core/src/ui_contract.rs`:
```rust
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateOfferView {
    pub current_version: String,
    pub latest_version: String,
    pub min_supported_version: Option<String>,
    pub release_notes: Option<String>,
    pub size_bytes: u64,
    pub source_host: String,
    pub download_host: String,
    pub mandatory: bool,
    pub can_switch_server: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateUiState {
    #[default]
    Idle,
    Available { info: UpdateOfferView, dismissed: bool },
    MandatoryUnsupported {
        current_version: String,
        latest_version: String,
        min_supported_version: Option<String>,
        release_notes: Option<String>,
        source_host: String,
        can_switch_server: bool,
    },
    Downloading { info: UpdateOfferView, downloaded_bytes: u64, total_bytes: u64 },
    Verifying { info: UpdateOfferView },
    Installing { info: UpdateOfferView },
    ReadyToRestart { info: UpdateOfferView },
    ManualActionRequired { info: UpdateOfferView, message: String, archive_path: Option<String> },
    Failed { info: UpdateOfferView, message: String },
}
```
- В `AppStateSnapshot` добавляется `pub update: UpdateUiState`.
- В `CoreCommand` добавляются ровно:
  - `StartUpdateDownload`
  - `CancelUpdateDownload`
  - `RetryUpdate`
  - `DismissUpdate` (в `CoreWorker` закрывает модалку из `Available`, `Failed` и `ManualActionRequired` строго если `!info.mandatory`; при `mandatory && can_switch_server` в `Available`, `Failed`, `ManualActionRequired` **и** `MandatoryUnsupported` сбрасывает `update` в `Idle` и очищает `checked_server_url = None`, возвращая на экран входа)
- В `UiAction` (`crates/rudis-ui/src/lib.rs`) добавляется `RevealPath(String)`.

## 6. Атомарная замена бинарей и перезапуск (`rudis-platform` + `rudis-desktop`)

Все OS-вызовы (`spawn_detached`, `CommandExt::exec`, `ShellExecuteExW`, `removexattr`, `close_range`) изолируются строго внутри `rudis-platform`.

В `crates/rudis-platform/src/process.rs` добавляется `spawn_detached_with_stdin(command: &mut Command, stdin: Stdio) -> io::Result<u32>` (и обёртка `spawn_detached` с `Stdio::null()`), который намеренно **не** использует `ManagedChild`, `ProcessTree` и `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`:
- **Unix:** `command.process_group(0)`, stdout/stderr в `Stdio::null()`, `spawn()` без `Drop`-убийства.
- **Windows:** `CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS` (с попыткой добавить `CREATE_BREAKAWAY_FROM_JOB` и откатом без этого флага при `ERROR_ACCESS_DENIED`), stdout/stderr в `Stdio::null()`, `spawn()` без Job Object.

### 6.1. Проверка прав записи, безопасная распаковка `.zip` и проверка CPU-архитектуры
- **Проверка прав записи (`check_install_target`):** выполняется исключительно реальным созданием и удалением уникального probe-файла в целевом каталоге (на Windows `permissions().readonly()` для каталогов не используется). На macOS дополнительно проверяется наличие `/AppTranslocation/` в `current_exe()` (отдельное понятное сообщение «Переместите Rudis.app в папку Программы») и права на переименование самого `app_bundle` (при sticky-bit в `/Applications`).
- **Распаковка `.zip` (`crates/rudis-platform/src/updater.rs`):**
  - В `[workspace.dependencies]` добавляется `zip` (версия выровнена с транзитивной веткой в `Cargo.lock`, `default-features = false, features = ["deflate"]`), подключается только в `rudis-platform`.
  - Для каждого entry:
    - Проверка `enclosed_name()`, валидация каждого сегмента через `rudis_platform::validate_child_name` + запрет `\` и `:`.
    - Отклонение дубликатов нормализованных путей (защита от перезаписи проверенного бинаря вторым entry).
    - Проверка `unix_mode`: допускаются только regular file и directory; симлинки, FIFO, device и socket отклоняются (если в Stage 2 на macOS появятся `.framework` с симлинками, потребуется поддержка intra-bundle relative symlinks).
    - Лимиты: не более `2048` записей, суммарный распакованный размер не более `512 MiB` (через `Read::take(remaining + 1)`).
    - Восстановление `unix_mode` для файлов (с гарантией `0o755` на исполняемых файлах).
- **Валидация структуры и CPU-архитектуры (защита от окирпичивания):**
  - **Linux:** обязательны оба файла `rudis-desktop` и `rudis-media-worker` (в корне архива или внутри ровно одной верхней папки); проверка ELF magic `\x7fELF` **и** `e_machine` (`0x3E` x86_64 / `0xB7` aarch64) на совпадение с текущей архитектурой.
  - **Windows:** для `ZipArchive` обязательны `rudis-desktop.exe` и `rudis-media-worker.exe` (в корне или внутри одной верхней папки) со строгой проверкой PE `MZ` + `PE\0\0` + нативный COFF `Machine` (`0x8664` x86_64 / `0xAA64` aarch64). Для `StagedArtifactKind::WindowsInstaller` (установщик Inno Setup 6 — 32-битный x86 PE, работающий через WOW64) проверяются PE `MZ` + `PE\0\0` и допустимый COFF `Machine` (`0x014C | 0x8664` на `x86_64`; `0x014C | 0x8664 | 0xAA64` на `aarch64`).
  - **macOS (`.app`):** ровно одна верхняя папка `*.app/` с `Contents/Info.plist`, `Contents/MacOS/Rudis` и `Contents/MacOS/rudis-media-worker` (игнорирование посторонних `__MACOSX` не требуется, т.к. `build_macos.py` их не создаёт); проверка Mach-O (`FEEDFACF`/`CFFAEDFE` + `cputype`) или Universal FAT (`CAFEBABE`/`BEBAFECA` + наличие slice для текущей архитектуры). Для голого dev-бинаря — как на Linux с проверкой Mach-O.

### 6.2. Подмена и перезапуск по платформам

**Общий гарант чистого закрытия в `crates/rudis-desktop/src/main.rs`:**
Создание и работа `event_loop`, `_signal_guard`, `core`, `tray` и `app` выносятся в отдельную функцию/блок `run_desktop_session(...) -> Result<Option<PreparedUpdate>, ExitCode>`, чтобы к моменту вызова `rudis_platform::updater::finalize_and_restart(prepared)` в `main()` **все** ресурсы (окно, OpenGL, сокеты Wayland/X11, `_signal_guard`, `CoreRuntime`, `rudis-media-worker`, `tray`) были гарантированно дропнуты.

**Общий механизм ожидания выхода родителя на Windows и macOS (без PID reuse):**
Родитель создаёт анонимный OS-pipe через `std::io::pipe()` (что гарантирует `FD_CLOEXEC` / `HANDLE_FLAG_INHERIT = 0` для `write_end`, исключая его наследование дочерним процессом), передаёт `read_end` как `stdin` в `spawn_detached_with_stdin` (`--apply-update --wait-stdin ...` или `--apply-installer --wait-stdin ...`) и **после успешного спавна** удерживает `write_end` до выхода процесса (`std::mem::forget(write_end)`, чтобы ОС закрыла его автоматически при завершении родителя; при ошибке спавна `write_end` дропается штатно). Helper читает `stdin` до EOF в отдельном потоке с таймаутом `15 s`. При таймауте без EOF helper **прерывает операцию** (никогда не пишет поверх живого процесса), записывает ошибку в `last-update-error.txt` через `atomic_write` и выходит.

1. **Linux:**
   - В `prepare_update` (до закрытия окна):
     1. `canonical_exe = current_exe()?.canonicalize()?` фиксируется один раз и сохраняется в `PreparedUpdate` (после `rename` `/proc/self/exe` становится `(deleted)` — повторно `current_exe()` не вызывается). Целевое имя основного бинаря берётся из `canonical_exe.file_name()`.
     2. Проверка прав записи (probe-файл) в `install_dir = canonical_exe.parent()`.
     3. Копирование новых бинарей в `install_dir/.rudis-media-worker.new.<pid>` и `install_dir/.rudis-desktop.new.<pid>`, `chmod 0o755`, `sync_all()`.
     4. Подготовка отката: `hard_link` с fallback на `fs::copy` в `*.bak.<pid>` (никогда не `rename` до подмены, чтобы не было окна отсутствия бинаря!). Если старого `rudis-media-worker` не было (`NotFound`), бэкап пропускается.
     5. Атомарная замена: `rename(.rudis-media-worker.new, rudis-media-worker)` → `rename(.rudis-desktop.new, target_main_name)`. При ошибке 2-го `rename` — немедленный откат 1-го (восстановление из `.bak.<pid>` либо удаление нового `rudis-media-worker`, если старого не было) и возврат ошибки в UI.
     6. Удаление `.bak.<pid>` и staging-каталога, `fsync(install_dir)`.
   - В `finalize_and_restart` (после полного `drop` в `main()`):
     - Простановка `FD_CLOEXEC` на все FDs `>= 3` (`libc::syscall(libc::SYS_close_range, 3, !0u32, CLOSE_RANGE_CLOEXEC)` для совместимости с glibc < 2.34, с fallback по `/proc/self/fd`) и `CommandExt::exec` на `canonical_exe`. При ошибке `exec` — запись причины в `last-update-error.txt` через `atomic_write`.

2. **Windows:**
   - **Portable / writable каталог:**
     1. В `prepare_update` (до выхода): probe-file проверка прав в `install_dir`, распаковка и валидация `.exe` в `<cache>/updates/stage-<rand>/`.
     2. В `finalize_and_restart` (после полного `drop`): `spawn_detached_with_stdin` на `<stage>/rudis-desktop.exe --apply-update --wait-stdin --source-dir <stage> --target-dir <install_dir> --relaunch` с read-end pipe на `stdin`, затем немедленный выход с `ExitCode::SUCCESS`.
     3. Helper в `--apply-update`:
        - Ждёт EOF на `stdin` (до `15 s`).
        - Однократно (до retry-цикла) копирует новые файлы в `<target_dir>/.rudis-desktop.new.<pid>` и `.rudis-media-worker.new.<pid>`.
        - В retry-цикле (до `5 s`, шаг `100 ms` для пережидания Defender и асинхронного `TerminateJobObject`) переименовывает существующие целевые `.exe` в `.rudis-*.bak.<pid>` (терпимость к `NotFound` для старого `rudis-media-worker.exe`), затем `rename` `.new.<pid>` на целевые имена.
        - При сбое: откат в обратном порядке с retry-циклом, запись `last-update-error.txt` через `atomic_write`, detached-перезапуск старого `<target_dir>/rudis-desktop.exe`, выход.
        - При успехе: detached-запуск `<target_dir>/rudis-desktop.exe --cleanup-update <stage>` и выход.
     4. В новом `rudis-desktop.exe` при старте: `--cleanup-update <stage>` запускает фоновую задачу с коротким retry (до `5 s`, чтобы дождаться выхода helper и освобождения его `.exe`) для удаления `<stage>` (строго внутри `<cache>/updates/`) и старых `.rudis-*.bak.*` рядом с `current_exe`.
   - **Read-only каталог (`Program Files`) + Inno Setup:**
     - Если в манифесте задан `installer_url` + `installer_sha256`:
       1. В `prepare_update(..., WindowsInstaller, ...)`: проверяется PE `MZ` + `PE\0\0` + допустимый COFF `Machine` (`0x014C` WOW64 или нативный) у скачанного `.exe`, создаётся каталог `<staging_root>/stage-<rand>/`, куда переносятся `setup.exe` и копия текущего `rudis-desktop.exe` (исходный `run-<rand>` удаляется).
       2. В `finalize_and_restart` (после полного `drop`): `spawn_detached_with_stdin` запускает не-повышенный helper `<stage>/rudis-desktop.exe --apply-installer --wait-stdin --installer <stage>/<setup.exe> --target-dir <install_dir> --relaunch` с read-end pipe на `stdin`, затем родитель выходит.
       3. Helper в `--apply-installer` ждёт EOF на `stdin` (до `15 s`), вызывает `CoInitializeEx(COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)` и запускает `<setup.exe>` через `ShellExecuteExW` с глаголом **`"runas"`** и флагами `SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC` с аргументами `/SILENT /SUPPRESSMSGBOXES /ALLUSERS /DIR="<install_dir без хвостового \>" /CLOSEAPPLICATIONS` (повышается только дочерний `setup.exe`, сам helper остаётся не-повышенным; отказ UAC сразу возвращает `ERROR_CANCELLED` без зависших диалогов Inno Setup), проверяет `hProcess != null`, ждёт завершения (`WaitForSingleObject` + `GetExitCodeProcess`) и закрывает хендл (`CloseHandle(hProcess)`):
          - при коде возврата `0`: не-повышенный helper (он уже работает под исходным пользователем, что исключает запуск Rudis от Administrator даже при Over-The-Shoulder UAC и не требует хрупких `[Code]`/`[Run]` хуков в `.iss`) запускает `<install_dir>/rudis-desktop.exe --cleanup-update <stage>` (detached) и выходит;
          - при ошибке `ShellExecuteExW` (включая `ERROR_CANCELLED` при отмене UAC) или коде возврата `!= 0`: записывает причину в `last-update-error.txt` через `atomic_write` и запускает обратно `<install_dir>/rudis-desktop.exe --cleanup-update <stage>` (detached), чтобы пользователь увидел ошибку в UI, а `<stage>` с `setup.exe` был очищен.
     - Если `installer_url` отсутствует: UI переходит в `ManualActionRequired` с путём к проверенному `.zip` и кнопкой «Открыть папку».

3. **macOS:**
   - Определение `.app`: проверка `exe.parent().file_name() == Some("MacOS")` и наличия `exe.parent()?.parent()?.join("Info.plist")`. Для голого dev-бинаря — схема Linux (`rename` + `exec`).
   - Для `.app`-бандла:
     1. В `prepare_update`: проверка `AppTranslocation` и probe-file прав в `app_bundle.parent()` (+ права переименования `app_bundle`), распаковка `Rudis.app` в `<app_bundle.parent()>/.Rudis.app.new.<pid>`, немедленное удаление исходного `<cache>/updates/run-<rand>` (zip больше не нужен), best-effort снятие `com.apple.quarantine` на бандле и обоих бинарях (`Contents/MacOS/Rudis`, `Contents/MacOS/rudis-media-worker`).
     2. В `finalize_and_restart` (после полного `drop`): `spawn_detached_with_stdin` на `<new_app>/Contents/MacOS/Rudis --apply-update --wait-stdin --source-dir <new_app> --target-dir <app_bundle> --relaunch` с read-end pipe на `stdin`, затем выход.
     3. Helper ждёт EOF на `stdin` (до `15 s`), выполняет `rename(app_bundle, <parent>/.Rudis.app.bak.<pid>)` → `rename(new_app, app_bundle)` (при сбое — откат из `.bak.<pid>`, запись `last-update-error.txt` и перезапуск старого бандла). Удаление `.Rudis.app.bak.<pid>` выполняется best-effort (ошибка удаления `.bak` после успешного второго `rename` **не** откатывает обновление). Затем запуск `/usr/bin/open <app_bundle>` (без `-n`, так как в `Info.plist` стоит `LSMultipleInstancesProhibited = True`; до 3 попыток с шагом `200 ms`; fallback на прямой detached-запуск `<app_bundle>/Contents/MacOS/Rudis`).
   - **Примечание по macOS Keychain:** при ad-hoc подписи (`--sign-identity "-"`) после замены бинаря меняется `CDHash`, поэтому macOS Keychain может разово показать диалог доступа к сохранённой сессии `rudis_session_v1` (при Developer ID подписи доступ сохраняется автоматически).

### 6.3. Безопасность CLI-флагов в `rudis-desktop`
В `crates/rudis-desktop/src/main.rs` сначала обрабатывается `RUDIS_APP_ROOT` и `init_tracing`, а затем **до** `initialize_gui_application()` и `EventLoop::build()` разбираются флаги:
- `--apply-update --wait-stdin --source-dir <path> --target-dir <path> [--relaunch]`:
  - отклоняет симлинки в `--source-dir` и `--target-dir`;
  - на Windows требует, чтобы `--source-dir` совпадал с `current_exe.parent()` и строго лежал внутри `<app_paths.cache>/updates/`, а `--target-dir` уже содержал `rudis-desktop.exe`;
  - на macOS требует, чтобы `--target-dir` был существующим `*.app` с `Contents/Info.plist`, а `--source-dir` лежал в том же родительском каталоге с префиксом `.Rudis.app.new.`;
  - проверяет наличие и CPU-архитектуру бинарей в `--source-dir`, не выполняет произвольных команд.
- `--apply-installer --wait-stdin --installer <path> --target-dir <path> [--relaunch]` (Windows):
  - отклоняет симлинки; требует, чтобы `<path>` лежал внутри `current_exe.parent()` (внутри `<app_paths.cache>/updates/`), имел расширение `.exe` и проходил проверку PE `MZ` + `PE\0\0` + допустимый COFF `Machine` (`0x014C` WOW64 или нативный), а `--target-dir` содержал `rudis-desktop.exe`.
- `--cleanup-update <path>`: удаляет только каталоги, канонический путь которых строго лежит внутри `<app_paths.cache>/updates/` (без следования по симлинкам).

## 7. UI-модалка (`rudis-ui`), `rudis-desktop` и визуальная верификация (`rudis-headless`)

### 7.1. Порядок событий, курсор, фокус и закрытие окна
- В `UiApp::handle_event` (`crates/rudis-ui/src/lib.rs`) порядок обработки:
  1. Обновление позиции курсора (`pointer_pos`);
  2. `FocusChanged(focused)` (обновление `window_focused` и сброс зажатого PTT при потере фокуса);
  3. `handle_hotkey_key_up` (отпускание зажатых PTT/Mute хоткеев);
  4. **`update_modal`** (если видима — перехватывает **все** остальные события мыши/клавиатуры/колеса);
  5. Ветка `auth_phase != Authenticated` → остальной UI.
- `UiApp::is_any_text_input_focused()` возвращает `false`, пока `update_modal` видима (исключает 500 ms пробуждения event loop ради скрытого курсора).
- В `UiApp::render`: `update_modal` рисуется **последним** поверх и экрана входа (`auth_screen`/`restoring_session`), и основного окна, и `settings_modal`, с полным затемнением (`Color::hex(0x0B0C10).with_alpha(0.72)`). При видимой `update_modal` поле `self.desired_cursor` присваивается напрямую из `self.update_modal.desired_cursor(...)` (подложка не протекает).
- В `rudis-desktop`:
  - Во время `Verifying` и `Installing`: `CloseRequested` и `TrayCommand::Quit` **игнорируются** (окно не сворачивается и не закрывается до перехода в `ReadyToRestart` или `Failed`).
  - При `Mandatory` в `LoggedOut`: `CloseRequested` вызывает `event_loop.exit()` (без сворачивания в трей).
  - `DesktopUserEvent::RestartForUpdate(prepared)` всегда сохраняет `pending_update` и вызывает `event_loop.exit()` (в т.ч. если окно было скрыто в трей).

### 7.2. Состояния и макет `UpdateModal`
Карточка по центру viewport (ширина `min(480 * s, viewport.w - 32 * s)`, округлённые целочисленные координаты и baseline по `AGENTS.md`, перенос через `Paragraph::new(Wrap::Words)`):
1. **Необязательное обновление (`Available { dismissed: false }` при `!mandatory`):**
   - Заголовок: «Доступно обновление Rudis»
   - Строка версий и источника: `v0.1.0 → v0.2.0 · 18.4 МБ · rudis.wexy-dev.ru` (если `download_host != source_host`, указывается хост загрузки; рендерится с переносом через `Paragraph::new(Wrap::Words)` или в две строки, чтобы длинный внешний хост не давал overflow на `1280x720`)
   - Блок `release_notes` (если задан): фиксированная максимальная высота с `push_clip` и прокруткой колесом мыши (либо усечение с `…`), чтобы текст до `4096` байт гарантированно не выходил за карточку на `1280x720` и `2560x1440`
   - Кнопки: «Обновить» (primary) и «Позже» (secondary); `Esc` и клик по фону вызывают `CoreCommand::DismissUpdate`.
2. **Обязательное обновление (`Available` при `mandatory == true`):**
   - Заголовок: «Требуется обновление Rudis»
   - Пояснение: «Текущая версия больше не поддерживается сервером. Чтобы продолжить, установите обновление.»
   - Строка версий/размера/источника и `release_notes`
   - Кнопки: «Обновить сейчас» (primary), «Сменить сервер» (только если `can_switch_server == true`, шлёт `DismissUpdate`) и «Выйти» (`UiAction::Quit`). `Esc` и клик по фону **заблокированы**.
3. **Загрузка (`Downloading`):**
   - Заголовок: «Загрузка обновления...», прогресс-бар (без per-frame аллокаций), строка `6.4 / 18.4 МБ (35%)`, кнопка «Отмена» (`CoreCommand::CancelUpdateDownload`).
4. **Проверка / Установка (`Verifying`, `Installing`, `ReadyToRestart`):**
   - Статус: «Проверка целостности (SHA-256)...» / «Установка обновления и перезапуск...», прогресс 100%, кнопки отключены.
5. **Ошибка (`Failed`):**
   - Красный error-баннер с причиной, кнопки: «Повторить» (`CoreCommand::RetryUpdate`) и «Позже» (`!mandatory`) / «Сменить сервер» (`mandatory && can_switch_server`) / «Выйти» (`mandatory`).
6. **Требуется ручное действие (`ManualActionRequired`) / Неподдерживаемая платформа (`MandatoryUnsupported`):**
   - Пояснение причины; путь `archive_path` при отрисовке усекается посередине (`.../updates/Rudis-...zip`), чтобы не ломать `Wrap::Words` и `layout_audit`; кнопка «Открыть папку» (`UiAction::RevealPath`) + «Позже» / «Сменить сервер» / «Выйти».

### 7.3. Предзаполненный сервер на `AuthScreenState`
- `AuthScreenState` получает флаг `user_edited_server_url: bool` (ставится при ручном редактировании поля `server_url`, сбрасывается при переходе `Authenticated → LoggedOut`).
- `AuthScreenState::new()` инициализирует `server_url` значением `DEFAULT_SERVER_URL` (`https://rudis.wexy-dev.ru`) и placeholder `"https://rudis.wexy-dev.ru"`.
- `sync_from_snapshot` обновляет `self.server_url` из `snapshot.server_url`, если `!self.user_edited_server_url` и `!snapshot.server_url.trim().is_empty()` — так корректно работает и предзаполненный дефолт, и возврат с другого сервера после разлогина.
- Стартовый `ProbeServerInfo` для `default_server_url` (при отсутствии сессии) запускается из `CoreWorker` (отменяется при ручной смене URL/логине).
- Тесты в `crates/rudis-ui/tests/widgets_auth.rs` адаптируются под предзаполненный дефолт.

### 7.4. Автотесты и визуальная проверка (`rudis-headless`)
- 5 новых сцен добавляются в отдельную константу `UPDATE_SCENES` (не меняя `STAGE1_SCENES.len() == 12`) и подключаются в `build_named_scene` и `run_all_screen_audits()` (аудит на **обеих** резолюциях `1280x720 @ 1.0` и `2560x1440 @ 1.333`):
  - `update-optional` (поверх чата, с длинным `release_notes`)
  - `update-mandatory` (поверх экрана входа `auth_screen`)
  - `update-downloading` (прогресс 45% + кнопка «Отмена»)
  - `update-error` (ошибка SHA-256 + «Повторить» / «Выйти»)
  - `update-manual-action` (длинный путь без пробелов + «Открыть папку»)
- Обязательный рендер всех 5 сцен + `02-auth-login` (с предзаполненным `https://rudis.wexy-dev.ru`) в PNG на **`2560x1440` scale `1.333`** и визуальный осмотр глазами.

## 8. Скрипты упаковки и публикации (`scripts/`)

1. **`scripts/build_windows.py`** (доработка + `--self-test`):
   - В генерируемом `.iss`-шаблоне: заменить `DefaultDirName` на `{autopf}\Rudis` (в non-admin режиме равно `{localappdata}\Programs\Rudis`, в `/ALLUSERS` — `Program Files\Rudis`), добавить `PrivilegesRequiredOverridesAllowed=dialog commandline` и использовать `Root: HKA` вместо `HKCU`. (Перезапуск после тихого автообновления выполняет не-повышенный helper `--apply-installer`, без `[Code]`-хуков в `.iss`.)
   - Выставлять `os.chmod(..., 0o644)` на создаваемый portable `.zip` (на Unix-хостах).
2. **`scripts/build_linux.py`** (новый, по образцу `build_windows.py`, с `--self-test`):
   - Упаковывает `rudis-desktop` и `rudis-media-worker` в `dist/linux/Rudis-{version}-linux-x86_64.zip` с корневой папкой `Rudis-{version}-linux-x86_64/`, правами `0o755` в zip `external_attr` и `os.chmod(..., 0o644)` на сам архив.
3. **`scripts/build_macos.py`** (доработка + `--self-test`):
   - Создаёт дистрибутивный архив `dist/macos/Rudis-{version}-{architecture_label}.zip` **после** `sign_bundle` и `notarize`/`stapler staple`, упаковывая бандл под именем `Rudis.app/` без `__MACOSX/` (на macOS `ditto -c -k --keepParent --norsrc` из staged `Rudis.app`, в `--self-test` на Linux — Python `zipfile` с правами `0o755`), с `os.chmod(..., 0o644)` на архив.
   - Зафиксировать маппинг имён для `build_manifest.py`: `aarch64-apple-darwin → macos-aarch64`, `x86_64-apple-darwin → macos-x86_64`, `universal2 → macos-universal`.
4. **`scripts/build_manifest.py`** (новый, с `--self-test`):
   - Принимает `--version`, опциональные `--min-supported-version`, `--release-notes` / `--release-notes-file` (нормализует `\r\n`/`\r` → `\n`), `--base-url` (по умолчанию `/api/v1/updates/artifacts`), `--target <key>=<zip_path>`, опциональный `--windows-installer <key>=<exe_path>`.
   - Считает lowercase `sha256` и `size_bytes`, валидирует все инварианты из раздела 3.4 (в т.ч. `.exe` для installer, отсутствие коллизий локальных имён), пишет во временный файл, выставляет **`os.chmod(tmp_path, 0o644)`** до `os.replace()` (проверяется в `--self-test`).

## 9. Стратегия тестирования

- **`rudis-proto`**: юнит-тесты `AppVersion` (валидные, ведущие нули, мусор, `Ord`, строковый serde), `ErrorCode` roundtrip, `UpdateManifestDto::validate()` (негативные кейсы: не-объектный JSON, `schema_version != 1`, `min_supported_version > version`, uppercase/плохой `sha256`, `size_bytes == 0` / `> 256 MiB`, path traversal, `manifest.json` в `url`, userinfo в URL, неполная тройка `installer_*`, `installer_url` без `.exe`, коллизия метаданных для одного локального имени, `\r\n` vs прочие control-символы в `release_notes`), `evaluate_update`.
- **`rudis-server`**: интеграционные тесты на Axum `Router` (без живой БД, через `PgPool::connect_lazy`): 404 (`UPDATES_NOT_CONFIGURED`) без `RUDIS_RELEASES_DIR`, 200 + ETag + 304 `If-None-Match` (включая `W/"..."` и список), горячее обновление `manifest.json` без перезапуска, сброс кэша при удалении, 503 (`UPDATE_MANIFEST_INVALID`) на битом/симлинк/`>256 KiB` `manifest.json`, скачивание артефакта из whitelist + 404 на посторонний файл + 400 на `../` / `manifest.json` + отказ на симлинк + 503 при расхождении размера с манифестом, per-IP rate-limit 429 (изолированный от `ip_auth`).
- **`rudis-platform`**: юнит-тесты безопасной распаковки zip (валидный архив, Zip Slip `../`, `\` и `:`, дубликат пути, симлинк/FIFO, превышение лимита размера/файлов, неверная CPU-архитектура ELF/PE/Mach-O, отсутствующий `rudis-media-worker`), probe-file проверки прав записи, атомарного `rename` двух бинарей (с существующим и отсутствующим `rudis-media-worker`) и отката при сбое второго, `--apply-update` (в т.ч. pipe EOF + таймаут) и `--cleanup-update` traversal guard, `spawn_detached_with_stdin`.
- **`rudis-core`**: тесты с локальным mock HTTP-сервером и `MockUpdateInstaller`: стартовая проверка с сохранённой сессией (mandatory блокирует вход, сохраняя секрет; optional пускает с модалкой; 404/503/таймаут — fail-open; мгновенная отмена по `shutdown_rx`), гонка стартовой проверки и ручного входа на другой сервер (`check_generation`), `can_switch_server` на стороннем сервере, скачивание с прогрессом + проверка `Content-Length` и SHA-256 (успех, несовпадение, превышение `size_bytes`), запрет redirect-downgrade `https:// → http://` на манифесте и артефакте, отмена скачивания, `RetryUpdate` (включая откат релиза на сервере → `Idle`), `DismissUpdate` из `Failed`/`ManualActionRequired`, `leave_call`/`force_reset` перед перезапуском, `take_last_update_error()`.
- **`rudis-ui` + `rudis-headless`**: тесты захвата ввода (`FocusChanged` и `KeyUp` до модалки, `Esc`/backdrop на optional, блокировка на mandatory и during install, `desired_cursor`, `is_any_text_input_focused == false`, `AuthScreenState::user_edited_server_url`), `run_all_screen_audits` на `1280x720 @ 1.0` и `2560x1440 @ 1.333`, PNG-рендер 6 экранов на `2560x1440 @ 1.333` и визуальная проверка глазами.
- **`scripts/`**: `--self-test` для `build_windows.py`, `build_linux.py`, `build_macos.py`, `build_manifest.py`.

## 10. Сверх просьбы (опционально, на решение пользователя на Design Gate)

В тело ядра выше **не** включены (их отсутствие не несёт риска для целостности или работы запрошенного потока):
- **O1. Криптоподпись манифеста (`Ed25519`):** подпись `manifest.json` офлайн-ключом с проверкой вшитым в клиент публичным ключом (защищает на случай компрометации самого `homesrv`; требует генерации и хранения приватного ключа релизов).
- **O2. Кнопка «Проверить обновления» в Настройках и периодическая фоновая проверка** (например, раз в 6–12 часов) без перезапуска клиента.
- **O3. «Пропустить эту версию»** с сохранением в `settings.json` вместо показа снова при следующем запуске (сейчас по Q4 «Позже» действует до следующего запуска).
- **O4. Докачка прерванной загрузки (`Range` / `206 Partial Content`)** на медленных или нестабильных каналах.
