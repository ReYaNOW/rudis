# Спека: Система автообновления Rudis

Дата: 2026-12-30
Ветка / worktree: `feat/auto-update` (`.worktrees/auto-update`)
Охват: `rudis-proto`, `rudis-server`, `rudis-platform`, `rudis-core`, `rudis-ui`, `rudis-desktop`, `rudis-headless`, `scripts/`, `deploy/homesrv/` (0 миграций БД).

## 1. Цель и поведение глазами пользователя

При запуске `rudis-desktop` автоматически проверяет манифест версий на сервере (базовый сервер по умолчанию — `https://rudis.wexy-dev.ru`, его больше не нужно вводить вручную на экране входа, но можно изменить на любой другой):

1. **Вышла `minor`- или `patch`-версия** (например, `0.1.0 → 0.1.1` или `0.1.0 → 0.2.0` при `current >= min_supported_version`):
   - Клиент продолжает обычный запуск (экран входа или автологин в чат) и показывает поверх всего интерфейса необязательную модалку обновления с номером новой версии, кратким описанием изменений (`release_notes`) и размером загрузки.
   - Пользователь может нажать **«Обновить»** (автоматическое скачивание архива с прогрессом, проверка SHA-256, безопасная подмена обоих бинарей `rudis-desktop` и `rudis-media-worker` и перезапуск) или **«Позже»** (скрывает модалку до следующего запуска приложения).
2. **Вышла несовместимая версия** (`latest.major > current.major`, либо `current < min_supported_version`, если `min_supported_version` задано в манифесте):
   - Клиент **блокирует вход в приложение** (не переходит в `Authenticated`, не поднимает WebSocket, но сохраняет существующий refresh-токен в системном хранилище для автоматического входа после обновления).
   - Поверх экрана отображается неразрывная модалка без кнопок «Позже» / «Закрыть» (не закрывается по `Esc` или клику по фону). Доступны только **«Обновить сейчас»** и **«Выйти»**.
   - Аналогичная проверка выполняется перед завершением ручного входа (`Login` / `Register` / `GuestLogin`), если пользователь ввёл адрес другого сервера.
3. **Сервер недоступен или обновления на сервере не настроены (`404` / таймаут / сетевая ошибка):**
   - Проверка обновлений работает по принципу **fail-open**: логируется предупреждение, работа экрана входа и сохранённой сессии не блокируется.

## 2. Принятые решения

| # | Вопрос | Решение |
|---|---|---|
| Q1 | Откуда клиент берёт сервер для проверки обновлений при старте? | Базовый сервер по умолчанию — `https://rudis.wexy-dev.ru` (переопределяемый при сборке через `RUDIS_DEFAULT_SERVER_URL`). Он предзаполнен в поле сервера на экране входа (для чата вводить не нужно, можно сменить вручную) и используется для проверки обновлений при отсутствии сохранённой сессии. При наличии сохранённой сессии стартовая проверка идёт по `stored.server_url`; при ручном входе на другой сервер — по введённому URL. При 404/сетевой ошибке проверки — fail-open. |
| Q2 | Как `rudis-server` хранит манифест и раздаёт файлы? | Опциональный каталог на диске через `RUDIS_RELEASES_DIR` с `manifest.json` и (опционально) локальными архивами. Чтение `manifest.json` с кэшем по метаданным файла (без перезапуска сервера при выкладке). Два публичных эндпоинта: `GET /api/v1/updates/manifest` и `GET /api/v1/updates/artifacts/{filename}`. В манифесте допустимы и внешние `https://` URL. |
| Q3 | Формат пакета и случай отсутствия прав записи (например `Program Files`)? | Единый `.zip` на все ОС с обоими бинарями (`rudis-desktop` + `rudis-media-worker` для Linux/Windows; `Rudis.app` для macOS). На Windows без прав записи в каталог установки: если в манифесте задан `installer_url` + `installer_sha256`, скачиваем и проверяем установщик, запускаем его через `ShellExecuteW` (UAC) и закрываем клиент; иначе показываем понятное сообщение и кнопку «Открыть папку». |
| Q4 | Поведение для `patch`, «Позже» и `0.x`? | `patch` ведёт себя как `minor` (необязательное предложение). «Позже» скрывает модалку до следующего запуска приложения. Обязательная блокировка включается при `latest.major > current.major` **или** `current < min_supported_version` (опциональное поле в манифесте). |
| Q5 | Охват ветки `.worktrees/auto-update` и проверка подлинности? | Полный охват в `.worktrees/auto-update`: 6 крейтов + `rudis-headless`, скрипты упаковки/генерации манифеста (`scripts/`) и volume релизов в `deploy/homesrv/docker-compose.yml` + прокси-таймауты в `openresty/rudis.conf`. Проверка подлинности: `HTTPS (rustls) + SHA-256` из манифеста (без Ed25519 в ядре). |

## 3. Версионирование и формат манифеста (`rudis-proto`)

### 3.1. Источник версии клиента
- Единый источник версии — `[workspace.package] version` в корневом `Cargo.toml`.
- `crates/rudis-desktop/Cargo.toml` переводится с литерала `version = "0.1.0"` на `version.workspace = true`, чтобы `env!("CARGO_PKG_VERSION")` в `rudis-desktop`, `rudis-core` и `scripts/build_*.py` всегда совпадали.
- Вводится строгий тип `AppVersion { pub major: u64, pub minor: u64, pub patch: u64 }` в `rudis-proto::updates`:
  - Парсит ровно три ASCII-десятичных компонента `MAJOR.MINOR.PATCH` без пробелов, префикса `v`, prerelease-суффиксов и ведущих нулей (кроме одиночного `0`).
  - Реализует `Ord`, `PartialOrd`, `Eq`, `Display`, `FromStr`, `Serialize`, `Deserialize`.

### 3.2. Схема `manifest.json` (`UpdateManifestDto`)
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

### 3.3. Инварианты и валидация `UpdateManifestDto::validate()`
- `schema_version == 1` (иначе ошибка валидации).
- `version`: валидный `AppVersion`.
- `min_supported_version`: если `Some`, то валидный `AppVersion` и `min_supported_version <= version`.
- `release_notes`: если `Some`, длина не более `4096` байт; запрещены NUL и управляющие символы, кроме `\n` и `\t` (перед показом `\r\n` нормализуется в `\n`).
- `targets`: `BTreeMap<String, UpdateTargetDto>`, непустой словарь (до 16 записей); разрешённые ключи таргетов:
  - `linux-x86_64`, `linux-aarch64`
  - `windows-x86_64`, `windows-aarch64`
  - `macos-aarch64`, `macos-x86_64`, `macos-universal`
- Для каждого `UpdateTargetDto`:
  - `sha256`: ровно 64 ASCII hex-символа (`0-9a-f`, канонизируется в lowercase; неканонические/пробельные строки отклоняются при валидации).
  - `size_bytes`: `1..=268_435_456` (максимум `256 MiB`).
  - `url`: непустая строка до 2048 байт; либо относительный путь строго вида `/api/v1/updates/artifacts/<valid_filename>`, либо абсолютный URL со схемой `https://` (с валидным хостом). Для локальных тестов разрешается `http://` на loopback (`127.0.0.1`, `localhost`, `[::1]`) — клиент дополнительно проверяет, что `http://` допустим **только** если сам `server_url` был loopback `http://`.
  - `installer_url`, `installer_sha256`, `installer_size_bytes`: должны быть либо все три `Some` (с теми же правилами валидации, что и `url`/`sha256`/`size_bytes`), либо все три `None`.
- Правило валидации `<valid_filename>` (общее для `rudis-proto` и `rudis-server`):
  - длина `1..=128` символов;
  - только ASCII `[A-Za-z0-9._-]`;
  - не начинается с `.`;
  - не содержит подстроку `..`;
  - не равно `manifest.json` (в любом регистре).

### 3.4. Правила оценки обновления (`evaluate_update`)
Чистая функция `evaluate_update(current: AppVersion, manifest: &UpdateManifestDto, target_key: &str) -> UpdateEvaluation`:
1. Если `manifest.version <= current` → `UpdateEvaluation::UpToDate` (откаты на старую или ту же версию не предлагаются).
2. Вычисляем `mandatory = manifest.version.major > current.major || manifest.min_supported_version.is_some_and(|min| current < min)`.
3. Резолвим таргет: сначала `manifest.targets.get(target_key)`; если `target_key` начинается с `macos-` и точного совпадения нет — fallback на `manifest.targets.get("macos-universal")`.
4. Если таргет найден → `UpdateEvaluation::Available { mandatory, target }`.
5. Если таргет не найден:
   - при `mandatory == true` → `UpdateEvaluation::MandatoryUnsupportedPlatform` (вход всё равно блокируется!);
   - при `mandatory == false` → `UpdateEvaluation::UpToDate` (не мешаем пользователю, если для его ОС сборка ещё не выложена).

## 4. Эндпоинты и хранение на `rudis-server`

### 4.1. Конфигурация и хранилище
- В `ServerConfig` (`crates/rudis-server/src/config.rs`) добавляется поле `pub releases_dir: Option<PathBuf>`, читаемое из `RUDIS_RELEASES_DIR` (пустое/незаданное → `None`).
- Отсутствие каталога `releases_dir` или `manifest.json` при старте сервера **не роняет** `rudis-server` (пишется `tracing::info!`/`warn!`), чтобы сервер нормально поднимался с пустым volume до первой публикации релиза.
- Кэш манифеста в `AppState`: `Arc<tokio::sync::RwLock<Option<CachedManifest>>>`, где хранятся:
  - метаданные файла `(modified: SystemTime, len: u64, file_id)` (на Unix `(dev, ino)` для отслеживания атомарной замены `rename` даже в ту же секунду; на не-Unix `(modified, len)`),
  - сырые байты `Bytes`,
  - `etag: String` (SHA-256 hex сырых байтов),
  - распарсенный и провалидированный `UpdateManifestDto`,
  - `allowed_artifacts: HashMap<String, (String, u64)>` — белый список локальных `<filename>` из `url` и `installer_url` вида `/api/v1/updates/artifacts/<filename>` с их `(sha256, size_bytes)`.
- При чтении `manifest.json` размер ограничен `256 KiB`; файловое чтение выполняется через `tokio::fs` вне записи в `RwLock` (при обновлении кэша берём write-lock только на swap значения).
- **Поведение при отказах на сервере (fail-closed для битых данных):**
  - `releases_dir == None` или `manifest.json` не найден (`NotFound`) → `404 Not Found` (`code: "updates_not_configured"`).
  - `manifest.json` существует, но невалиден (битый JSON, не прошёл `validate()`, размер > 256 KiB, ошибка чтения) → `503 Service Unavailable` (`code: "update_manifest_invalid"`) + `tracing::error!`; устаревший кэш не маскирует сломанный файл на диске.

### 4.2. Публичные роуты и модель угроз
Оба маршрута добавляются в `build_router` (`crates/rudis-server/src/lib.rs`) как публичные read-only `GET`-эндпоинты (без `AuthUser`, так как клиент проверяет их до логина):

1. **`GET /api/v1/updates/manifest`**
   - Rate-limit по IP (с учётом `TRUSTED_PROXY_CIDRS`, существующий экстрактор клиента IP): отдельный бакет `60 req / 60 s` на IP (при превышении — `429 Too Many Requests`).
   - Проверяет `If-None-Match`: при совпадении с `etag` возвращает `304 Not Modified` с заголовками `ETag` и `Cache-Control: no-cache`.
   - Иначе `200 OK`, `Content-Type: application/json`, `Cache-Control: no-cache`, `ETag: "<etag>"`, `X-Content-Type-Options: nosniff`.

2. **`GET /api/v1/updates/artifacts/{filename}`**
   - Rate-limit по IP: отдельный бакет `20 req / 60 s` на IP.
   - Валидация `filename` по строгому правилу из раздела 3.3 (любое нарушение → `400 Bad Request`).
   - Загружает/проверяет актуальный кэш `manifest.json` и проверяет, что `filename` входит в `allowed_artifacts` (белый список манифеста; отсутствует → `404 Not Found`). Это исключает скачивание посторонних, временных или неопубликованных файлов из `RUDIS_RELEASES_DIR`.
   - Проверяет, что путь на диске не является симлинком (`symlink_metadata().is_file()`), канонический путь строго внутри канонического `releases_dir` (на Unix открытие с `O_NOFOLLOW` через `OpenOptionsExt::custom_flags(libc::O_NOFOLLOW)`).
   - Стримит тело через `tokio_util::io::ReaderStream` (как `download_attachment`), возвращает `Content-Type: application/octet-stream`, `Content-Length`, `ETag: "<sha256 из манифеста>"`, `Content-Disposition: attachment; filename="<filename>"`, `Cache-Control: public, max-age=3600`, `X-Content-Type-Options: nosniff`.

### 4.3. Деплой (`deploy/homesrv/`)
- `deploy/homesrv/docker-compose.yml`: в сервис `rudis-server` добавляется env `RUDIS_RELEASES_DIR: /var/lib/rudis/releases` и bind-mount `${RELEASES_DIR:-./releases}:/var/lib/rudis/releases:ro` (read-only внутри контейнера; выкладка нового релиза на хосте — атомарное копирование архивов и `mv manifest.json.tmp manifest.json` в каталог `./releases`).
- `deploy/homesrv/openresty/rudis.conf`: добавляется `location ^~ /api/v1/updates/artifacts/` с `proxy_buffering off; proxy_read_timeout 600s; proxy_send_timeout 600s;` (чтобы крупные архивы до 256 MiB не обрывались по 60-секундному таймауту nginx на медленных каналах).

## 5. Клиентское ядро (`rudis-core`) и интеграция со стартом/входом

### 5.1. Константа базового сервера и конфиг
- В `rudis-core` вводится:
  ```rust
  pub const DEFAULT_SERVER_URL: &str = match option_env!("RUDIS_DEFAULT_SERVER_URL") {
      Some(url) if !url.is_empty() => url,
      _ => "https://rudis.wexy-dev.ru",
  };
  ```
- В `CoreConfig` добавляется:
  - `pub default_server_url: Option<String>` (по умолчанию в prod `Some(DEFAULT_SERVER_URL.to_owned())`; в тестах `rudis-core` и `rudis-server` может быть `None` или URL локального тестового сервера, чтобы юнит-тесты не делали сетевых запросов во внешний интернет),
  - `pub current_version: AppVersion` (по умолчанию парсится из `env!("CARGO_PKG_VERSION")`),
  - `pub target_platform: String` (по умолчанию определяется на этапе компиляции для текущей ОС/архитектуры: `linux-x86_64`, `windows-x86_64`, `macos-aarch64` и т.д.).

### 5.2. Абстракция установщика (`UpdateInstaller` trait)
Поскольку `rudis-core` не зависит от `rudis-platform`, в `crates/rudis-core/src/traits.rs` добавляется trait `UpdateInstaller: Send + Sync + 'static`:
- `fn check_install_target(&self) -> UpdateTargetAccess` — проверяет, можно ли писать в текущий каталог установки (`Writable`, `ReadOnlyRequiresElevation { install_dir }`, `Unsupported { reason }`).
- `fn staging_root(&self) -> Result<PathBuf, UpdateError>` — возвращает каталог для временного скачивания (`<app_paths.cache>/updates`).
- `fn prepare_update(&self, staged_archive: &Path, kind: StagedArtifactKind, version: &str) -> Result<PreparedUpdate, UpdateError>` — валидирует и распаковывает zip (или проверяет installer exe), подготавливает план применения; на Linux здесь же (пока ещё открыт UI, чтобы ошибка диска/прав показалась пользователю) может выполнить проверку/staging в каталог установки.
- `fn take_last_update_error(&self) -> Option<String>` — однократно читает и удаляет `<app_paths.state>/last-update-error.txt` (если прошлая попытка подмены после выхода процесса откатилась с ошибкой).
- `fn notify_restart_ready(&self, prepared: PreparedUpdate)` — передаёт готовый `PreparedUpdate` в `rudis-desktop` и инициирует чистое завершение event loop для перезапуска.

В тестах `rudis-core` используется `NoopUpdateInstaller` / `MockUpdateInstaller`.

### 5.3. Жизненный цикл проверки и блокировки входа
1. **Инициализация (`CoreWorker::run`):**
   - Сначала читаем `installer.take_last_update_error()`: если прошлая попытка установки после закрытия окна не удалась и откатилась, записываем это в `status_banner` / `update_state` (если свежее обновление доступно — покажем в состоянии `Failed` с текстом причины).
   - Определяем стартовый URL проверки: `stored_session.server_url` (если сессия есть в `SecretStore`) либо `config.default_server_url`.
   - Запускаем проверку манифеста (`GET /api/v1/updates/manifest`, таймаут `8 s`, connect `5 s`):
     - **Если сессия сохранена:** ждём ответа проверки манифеста **до** вызова `complete_auth` (чтобы при `Mandatory` клиент гарантированно не вошёл в чат и не поднял WS!).
       - `Mandatory` или `MandatoryUnsupportedPlatform`: `restoring_session = false`, `auth_phase = LoggedOut`, refresh-токен в `SecretStore` **сохраняется** (не удаляется!), `update_state` переходит в блокирующее состояние.
       - `Optional` / `UpToDate` / ошибка сети или `404` (fail-open): запускается обычный `restore_stored_session()`; если было `Optional`, модалка отобразится поверх приложения после входа.
     - **Если сессии нет:** проверка идёт при старте; `state.server_url` инициализируется `default_server_url` (если задан), `auth_screen` предзаполняется им и запускает `ProbeServerInfo`. При `Mandatory` модалка перекрывает экран входа.
2. **Проверка при ручном входе (`Login`, `Register`, `GuestLogin`):**
   - Перед вызовом auth-эндпоинта (или до `complete_auth`, если проверяем параллельно — лучше **до** отправки учётных данных на сервер, чтобы не создавать сессию на сервере, в который клиент всё равно не пустит):
   - Если `target_url` отличается от уже проверенного URL (или проверка ещё не выполнялась) — делаем `GET {target_url}/api/v1/updates/manifest` (таймаут `5 s`, fail-open при `404`/сетевой ошибке).
   - Если ответ `Mandatory` или `MandatoryUnsupportedPlatform`: вход прерывается, `auth_phase = LoggedOut`, сессия не сохраняется, `update_state` переходит в блокирующее состояние.
   - Если ответ `Optional`: сохраняем предложение в `update_state` и продолжаем вход.
3. **Загрузка, проверка SHA-256 и отмена (`StartUpdateDownload`, `CancelUpdateDownload`):**
   - В `CoreWorker` может быть активна только одна задача скачивания (`single-flight`; повторный `StartUpdateDownload` во время `Downloading`/`Verifying`/`Installing` игнорируется).
   - Сначала проверяем `installer.check_install_target()`:
     - Если каталог установки только для чтения (`ReadOnlyRequiresElevation`):
       - На Windows, если у таргета есть `installer_url` + `installer_sha256` + `installer_size_bytes`: скачиваем и проверяем установщик (`StagedArtifactKind::WindowsInstaller`).
       - Иначе (нет `installer_url` на Windows, либо Linux/macOS без прав записи): скачиваем `.zip`, проверяем `size_bytes` и `SHA-256`, сохраняем проверенный `.zip` в `<staging_root>/<filename>` и переходим в `ManualActionRequired` с путём к файлу и кнопкой «Открыть папку» (`UiAction::RevealPath`).
   - Скачивание выполняется через `reqwest` (`bytes_stream()`) с таймаутом `600 s`, лимитом редиректов `5`, валидацией схемы каждого редиректа (`https://`; `http://` разрешён только если и `server_url`, и целевой URL — loopback), поточным подсчётом `sha2::Sha256` и записью в `<staging_root>/run-<rand>/artifact.part` (в памяти держится только буфер чанка, без буферизации архива целиком).
   - Если объём полученных байт превышает ожидаемый `size_bytes` или `MAX_UPDATE_ARCHIVE_BYTES` (`256 MiB`) — поток немедленно обрывается, временный каталог удаляется, состояние переходит в `Failed`.
   - Прогресс публикуется в `AppStateSnapshot` с троттлингом не чаще 1 раза в `80 ms` (и обязательно при 100%).
   - После EOF: проверяется точное совпадение `downloaded_bytes == expected_size_bytes` и `computed_sha256 == expected_sha256`. При любом расхождении временный файл удаляется, состояние переходит в `Failed`.
   - При `CancelUpdateDownload` во время `Downloading`: отменяется `CancellationToken`, удаляется временный каталог; состояние возвращается в `Available { mandatory, dismissed: false }`.
   - При «Повторить» из состояния `Failed`: клиент сначала перепроверяет `GET /api/v1/updates/manifest` (на случай если на сервере обновили релиз), и если обновление всё ещё актуально — сразу запускает скачивание заново.
   - Перед вызовом `prepare_update` / `notify_restart_ready` клиент, если активен звонок, вызывает `leave_call` / завершает `rudis-media-worker`, чтобы на Windows освободить файловую блокировку `rudis-media-worker.exe`.

### 5.4. Расширение `AppStateSnapshot` и `CoreCommand` (`crates/rudis-core/src/ui_contract.rs`)
- В `AppStateSnapshot` добавляется `pub update: UpdateUiState`.
- В `CoreCommand` добавляются:
  - `CheckForUpdates { server_url: String }`
  - `StartUpdateDownload`
  - `CancelUpdateDownload`
  - `RetryUpdate`
  - `DismissUpdate`
- В `UiAction` (`crates/rudis-ui/src/lib.rs`) добавляется `RevealPath(String)` для открытия папки со скачанным файлом через существующий `rudis_platform::desktop_request::reveal_path`.

## 6. Атомарная замена бинарей и перезапуск (`rudis-platform` + `rudis-desktop`)

В `crates/rudis-platform/src/process.rs` добавляется `spawn_detached(command: &mut Command) -> io::Result<u32>` (возвращает PID), который намеренно **не** использует `ManagedChild`, `ProcessTree` и `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`:
- **Unix (Linux/macOS):** `command.process_group(0)`, перенаправление stdin/stdout/stderr в `Stdio::null()`, `spawn()` без `Drop`-убийства.
- **Windows:** `CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS` (с попыткой добавить `CREATE_BREAKAWAY_FROM_JOB` и откатом без этого флага при `ERROR_ACCESS_DENIED`, если родитель запущен в чужом Job Object без breakaway), `Stdio::null()`, `spawn()` без привязки к Job Object.

В `crates/rudis-platform/src/updater.rs` реализуются распаковка, проверка и подмена:

### 6.1. Безопасная распаковка `.zip`
- Зависимость `zip` (версия выровнена с транзитивной веткой в `Cargo.lock`, `default-features = false, features = ["deflate"]`) добавляется в `[workspace.dependencies]` и подключается только в `rudis-platform`.
- Для каждого entry в zip:
  - Путь проверяется через `enclosed_name()` (отклоняются `..`, абсолютные пути, `:` на Windows).
  - Симлинки внутри zip отклоняются (защита от symlink-escape).
  - Лимиты: не более `2048` записей, суммарный распакованный размер не более `512 MiB` (контроль через `Read::take(remaining + 1)`, защита от zip-бомбы).
- Валидация структуры распакованного архива:
  - **Linux:** обязательны оба файла `rudis-desktop` и `rudis-media-worker` (в корне или в одной верхней папке `Rudis-*/`); проверка ELF magic `\x7fELF`, установка прав `0o755`.
  - **Windows:** обязательны `rudis-desktop.exe` и `rudis-media-worker.exe` (в корне или в одной верхней папке `Rudis-*/`); проверка PE magic `MZ`.
  - **macOS (`.app` bundle):** обязательна одна верхняя директория `*.app/` с `Contents/Info.plist`, `Contents/MacOS/Rudis` и `Contents/MacOS/rudis-media-worker`; проверка Mach-O / Universal magic и прав `0o755` на оба бинаря; для голого dev-бинаря — как на Linux с проверкой Mach-O magic.

### 6.2. Подмена и перезапуск по платформам

1. **Linux:**
   - Целевой каталог: `install_dir = current_exe.canonicalize()?.parent()`.
   - В `prepare_update` (до закрытия окна):
     1. Проверка прав записи в `install_dir`.
     2. Копирование обоих новых бинарей в ту же ФС (`install_dir/.rudis-media-worker.new.<pid>` и `install_dir/.rudis-desktop.new.<pid>`), `chmod 0o755`, `sync_all()`.
     3. Подготовка отката: сохранение старых файлов под `.rudis-media-worker.bak.<pid>` и `.rudis-desktop.bak.<pid>` (через `hard_link` либо `rename` перед подменой).
     4. Атомарная замена: `rename(.rudis-media-worker.new, rudis-media-worker)` → `rename(.rudis-desktop.new, rudis-desktop)`. Если 2-й `rename` не удался — немедленный откат 1-го из `.bak` и возврат ошибки в UI!
     5. Удаление `.bak` и staging-каталога, `fsync(install_dir)`.
   - После выхода `event_loop.exit()` и полного `drop(app)` в `main()` (окно, OpenGL, трей, `CoreRuntime`, `rudis-media-worker` уже закрыты):
     - Вызов `CommandExt::exec` на `<install_dir>/rudis-desktop` с сохранением окружения (`DISPLAY`, `WAYLAND_DISPLAY`, `RUDIS_APP_ROOT`). Никакой гонки двух экземпляров.

2. **Windows:**
   - Два пути:
     - **Portable / доступный на запись каталог:**
       1. В `prepare_update` (до выхода) проверяются права записи в `install_dir`, архив распаковывается и валидируется в `<cache>/updates/stage-<rand>/`.
       2. После `event_loop.exit()` и `drop(app)` в `main()`: спавнится **detached** новый `<stage>/rudis-desktop.exe` с аргументами:
          `--apply-update --wait-pid <old_pid> --source-dir <stage> --target-dir <install_dir> --relaunch`
          и текущий процесс завершается с `ExitCode::SUCCESS`.
       3. Новый бинарь в начале `main()` (до GUI/OpenGL/tray) перехватывает `--apply-update`:
          - Ждёт завершения `<old_pid>` (`OpenProcess(SYNCHRONIZE)` + `WaitForSingleObject` до `15 s`).
          - В retry-цикле (до `5 s`, шаг `100 ms`, чтобы переждать файловый скан Defender) копирует новые бинари в `<target_dir>/.rudis-*.new`, переименовывает старые `rudis-desktop.exe` / `rudis-media-worker.exe` в `*.bak`, затем `rename` новых на целевые имена.
          - При ошибке на любом шаге: откатывает оба файла из `*.bak`, записывает текст ошибки в `<app_paths.state>/last-update-error.txt`, запускает старый `<target_dir>/rudis-desktop.exe` (detached) и выходит.
          - При успехе: запускает новый `<target_dir>/rudis-desktop.exe --cleanup-update <stage>` (detached) и выходит.
       4. При обычном старте `rudis-desktop.exe`: если передан `--cleanup-update <dir>`, проверяет, что `<dir>` строго внутри `<app_paths.cache>/updates/` (защита от удаления произвольных путей!), удаляет `<dir>` и старые `*.bak` рядом с `current_exe` (best-effort).
     - **Каталог только для чтения (например, Inno Setup в `Program Files`):**
       - Если манифест содержит `installer_url` + `installer_sha256`: после скачивания и проверки SHA-256 `setup.exe` в `<cache>/updates/`, после выхода из `event_loop` и `drop(app)` запускается `ShellExecuteW(..., "open", setup_exe, "/SILENT /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS", ...)` (Windows показывает штатный UAC-запрос, установщик обновляет и перезапускает Rudis).
       - Если `installer_url` отсутствует: UI переходит в `ManualActionRequired` с кнопкой «Открыть папку».

3. **macOS:**
   - Определяем режим запуска: `.app`-бандл (`.../Rudis.app/Contents/MacOS/Rudis` с `../../Info.plist`) или голый бинарь (dev).
   - Для голого бинаря — та же схема `rename` + `exec`, что и на Linux.
   - Для `.app`-бандла:
     1. В `prepare_update`: проверка прав записи в `app_bundle.parent()`, распаковка нового `*.app` в `<app_bundle.parent()>/.Rudis.app.new.<pid>` (та же ФС APFS/HFS+, чтобы `rename` был атомарным!), best-effort снятие `com.apple.quarantine` через `libc::removexattr`.
     2. После `event_loop.exit()` и `drop(app)` в `main()`: спавн detached helper `<new_app>/Contents/MacOS/Rudis --apply-update --wait-pid <old_pid> --source-dir <new_app> --target-dir <app_bundle> --relaunch` и выход.
     3. Helper ждёт завершения `<old_pid>` (`kill(pid, 0)` до `15 s`), делает `rename(app_bundle, app_bundle.bak)` → `rename(new_app, app_bundle)` (при сбое — откат из `.bak` и запись `last-update-error.txt`), удаляет `.bak` и staging-каталог, запускает `/usr/bin/open -n <app_bundle>` (чтобы LaunchServices корректно обновил метаданные и активировал окно) и выходит.

### 6.3. Безопасность новых CLI-флагов в `rudis-desktop`
В `parse_cli_args` (`crates/rudis-desktop/src/main.rs`) добавляются два внутренних флага:
- `--apply-update --wait-pid <u32> --source-dir <path> --target-dir <path> [--relaunch]`: обрабатывается до создания окна и `CoreRuntime`; проверяет, что `source-dir` содержит валидные бинари / `.app`, никогда не выполняет произвольные команды.
- `--cleanup-update <path>`: удаляет только каталоги, канонический путь которых строго лежит внутри `<app_paths.cache>/updates/` (не следует по симлинкам).

## 7. UI-модалка (`rudis-ui`) и визуальная верификация (`rudis-headless`)

### 7.1. Место в слое событий и рендера
- В `UiApp::handle_event` (`crates/rudis-ui/src/lib.rs`): `update_modal` обрабатывается **первым** (после обновления позиции курсора и отпускания зажатых PTT/Mute хоткеев на `KeyUp`), **до** ветки `auth_phase != Authenticated` и **до** `settings_modal`.
- В `UiApp::render`: `update_modal` рисуется **последним** поверх и экрана входа (`auth_screen` / `restoring_session`), и основного окна, и `settings_modal`, с полным затемнением фона (`Color::hex(0x0B0C10).with_alpha(0.72)`).
- При `ReadyToRestart` / `Installing`: `CloseRequested` в `rudis-desktop` не сворачивает окно в трей; `ReadyToRestart` всегда вызывает `event_loop.exit()`.

### 7.2. Состояния и макет `UpdateModal`
Карточка по центру viewport (ширина `min(480 * s, viewport.w - 32 * s)`, округлённые целочисленные координаты и baseline по правилам `AGENTS.md`, перенос текста через `Paragraph::new(Wrap::Words)`):
1. **Необязательное обновление (`Available { mandatory: false, dismissed: false }`):**
   - Заголовок: «Доступно обновление Rudis»
   - Строка версий: `v0.1.0 → v0.2.0` + размер (`18.4 МБ`)
   - Блок `release_notes` (если задан, ограничен по высоте, без выхода за границы карточки)
   - Кнопки: «Обновить» (primary) и «Позже» (secondary); `Esc` и клик по фону закрывают до следующего запуска.
2. **Обязательное обновление (`Available { mandatory: true }`):**
   - Заголовок: «Требуется обновление Rudis» (с акцентным/warning индикатором)
   - Пояснение: «Текущая версия больше не поддерживается сервером. Чтобы продолжить, установите обновление.»
   - Строка версий, размер, `release_notes`
   - Кнопки: «Обновить сейчас» (primary) и «Выйти» (secondary, `UiAction::Quit`). `Esc` и клик по фону **заблокированы**.
3. **Загрузка (`Downloading`):**
   - Заголовок: «Загрузка обновления...»
   - Прогресс-бар (закруглённый фон + заливка пропорционально `downloaded_bytes / total_bytes`, без per-frame аллокаций)
   - Подпись: `6.4 / 18.4 МБ (35%)`
   - Кнопка: «Отмена» (`CoreCommand::CancelUpdateDownload`).
4. **Проверка / Установка (`Verifying`, `Installing`):**
   - Статус: «Проверка целостности (SHA-256)...» / «Установка обновления и перезапуск...»
   - Прогресс-бар на 100%, интерактивные кнопки закрытия/отмены недоступны.
5. **Ошибка (`Failed`):**
   - Красный баннер с понятной причиной (сеть, несовпадение SHA-256, ошибка записи/отката)
   - Кнопки: «Повторить» (`CoreCommand::RetryUpdate`) и «Позже» (optional) / «Выйти» (mandatory).
6. **Требуется ручное действие (`ManualActionRequired`) / Неподдерживаемая платформа (`MandatoryUnsupported`):**
   - Понятное пояснение причины; при наличии `archive_path` — кнопка «Открыть папку» (`UiAction::RevealPath`), плюс «Позже» (optional) / «Выйти» (mandatory).

### 7.3. Дефолт сервера на `AuthScreenState`
- `AuthScreenState::new()` инициализирует поле `server_url` значением `DEFAULT_SERVER_URL` (`https://rudis.wexy-dev.ru`) и placeholder `"https://rudis.wexy-dev.ru"`.
- Если в `AppStateSnapshot` приходит другой `server_url` (например, из сохранённой сессии после разлогина или в тестах), синхронизация обновляет поле корректно, не затирая ввод пользователя во время редактирования.
- Существующие тесты в `crates/rudis-ui/tests/widgets_auth.rs`, опирающиеся на пустое поле или `https://chat.example.com`, адаптируются под новое поведение предзаполненного URL.

### 7.4. Автотесты и визуальная проверка (`rudis-headless`)
- Новые сцены в `crates/rudis-headless/src/lib.rs` (и `STAGE1_SCENES` / отдельная группа сцен):
  - `update-optional` (поверх основного экрана чата, с длинным `release_notes`)
  - `update-mandatory` (поверх экрана входа `auth_screen`)
  - `update-downloading` (прогресс 45% + кнопка «Отмена»)
  - `update-error` (ошибка SHA-256 + кнопки «Повторить» / «Выйти»)
  - `update-manual-action` (нет прав записи + кнопка «Открыть папку»)
- Покрытие всех новых сцен CPU layout-аудитом в `crates/rudis-headless/src/layout_audit.rs` (отсутствие наложений, выхода за границы, клиппинга).
- Обязательный рендер всех новых сцен + `02-auth-login` (с предзаполненным `https://rudis.wexy-dev.ru`) в PNG на **`2560x1440` scale `1.333`** и визуальный осмотр глазами.

## 8. Скрипты упаковки и публикации (`scripts/`)

1. **`scripts/build_linux.py`** (новый, по образцу `build_windows.py`, с `--self-test`):
   - Собирает или принимает готовые `rudis-desktop` и `rudis-media-worker` и упаковывает `dist/linux/Rudis-{version}-linux-x86_64.zip` с корневым каталогом `Rudis-{version}-linux-x86_64/{rudis-desktop, rudis-media-worker}` и сохранёнными правами `0o755` в zip external_attr.
2. **`scripts/build_macos.py`** (доработка):
   - Добавить создание дистрибутивного архива `dist/macos/Rudis-{version}-{arch}.zip` с `Rudis.app` внутри (сохраняя права `0o755` на бинари) и покрыть в `--self-test`.
3. **`scripts/build_manifest.py`** (новый, с `--self-test`):
   - Принимает `--version`, опциональные `--min-supported-version`, `--release-notes` / `--release-notes-file`, `--base-url` (по умолчанию `/api/v1/updates/artifacts`), список `--target <key>=<zip_path>` и опциональный `--windows-installer <key>=<exe_path>`.
   - Считает `sha256` и `size_bytes`, валидирует все инварианты (согласованные с `rudis-proto`) и атомарно записывает `manifest.json` (через temp-файл + `os.replace`).

## 9. Стратегия тестирования

- **`rudis-proto`**: юнит-тесты `AppVersion` (валидные, ведущие нули, мусор, `Ord`), `UpdateManifestDto::validate()` (негативные кейсы: не-объектный JSON, неверная `schema_version`, `min_supported_version > version`, плохой `sha256`, `size_bytes == 0` / `> 256 MiB`, path traversal в `filename`, `manifest.json` в `url`, неполная тройка `installer_*`, неизвестный target), `evaluate_update` (up-to-date, downgrade ignored, patch/minor optional, major mandatory, `min_supported_version` mandatory, macOS universal fallback, mandatory без таргета).
- **`rudis-server`**: интеграционные тесты (на Axum `Router` без БД или с тестовым стейтом): 404 без `RUDIS_RELEASES_DIR`, 200 + ETag + 304 `If-None-Match`, горячее обновление `manifest.json` на диске без перезапуска, 503 на битом `manifest.json`, скачивание артефакта из whitelist + 404 на посторонний файл + 400 на `../` / `manifest.json` + отказ на симлинк, rate-limit 429.
- **`rudis-platform`**: юнит-тесты безопасной распаковки zip (нормальный архив, Zip Slip `../`, абсолютный путь, симлинк, превышение лимита размера / числа файлов, отсутствующий `rudis-media-worker`), проверки прав записи, атомарного `rename` двух бинарей и отката при сбое второго, `--cleanup-update` traversal guard, `spawn_detached` (дочерний процесс переживает выход/drop).
- **`rudis-core`**: тесты с локальным mock HTTP-сервером и `MockUpdateInstaller`: стартовая проверка при сохранённой сессии (mandatory блокирует вход, не удаляя секрет; optional пускает в чат с модалкой; 404/таймаут — fail-open), проверка при ручном входе на другой сервер, скачивание с прогрессом + проверка SHA-256 (успех и несовпадение SHA-256), превышение `size_bytes`, запрет редиректа на plain HTTP, отмена скачивания, retry с перечитыванием манифеста, read-only install dir (Windows installer vs `ManualActionRequired`).
- **`rudis-ui` + `rudis-headless`**: тесты захвата ввода (`Esc` и backdrop работают только на optional, заблокированы на mandatory и during install; блокировка кликов под модалкой на auth и chat экране), рендер-аудит и PNG-проверка 2560x1440 @ 1.333.
- **`scripts/`**: `--self-test` для `build_linux.py`, `build_macos.py`, `build_windows.py`, `build_manifest.py`.

## 10. Сверх просьбы (опционально, на решение пользователя на Design Gate)

В тело ядра выше **не** включены (их отсутствие не несёт риска для целостности или работы запрошенного потока):
- **O1. Криптоподпись манифеста (`Ed25519`):** подпись `manifest.json` офлайн-ключом с проверкой вшитым в клиент публичным ключом (защищает на случай компрометации самого `homesrv`; требует генерации и хранения приватного ключа релизов).
- **O2. Кнопка «Проверить обновления» в Настройках и периодическая фоновая проверка** (например, раз в 6–12 часов) без перезапуска клиента.
- **O3. Запоминание пропущенной версии («Пропустить эту версию»)** в `settings.json` вместо показа снова при следующем запуске (сейчас по Q4 «Позже» действует до следующего запуска).
