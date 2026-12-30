# Auto-Update Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Реализовать систему автообновления Rudis (манифест версий, публичные эндпоинты `rudis-server`, атомарная подмена бинарей Linux/Windows/macOS, клиентский жизненный цикл `rudis-core`, `UpdateModal` + дефолтный сервер `https://rudis.wexy-dev.ru` в `rudis-ui`/`rudis-desktop`, сцены `rudis-headless`, скрипты упаковки и деплой `deploy/homesrv/`) в worktree `.worktrees/auto-update` на ветке `feat/auto-update`.

**Architecture:** Протокол версий, ошибок и валидации манифеста живёт в `rudis-proto` (`AppVersion`, `UpdateManifestDto`, `evaluate_update`). `rudis-server` раздаёт манифест и локальные артефакты из `RUDIS_RELEASES_DIR` с кэшем, `O_NOFOLLOW`, проверкой размера `fstat` и изолированными per-IP rate-limit скоупами. Клиентское ядро `rudis-core` управляет стартовой и pre-login проверками, HTTPS-загрузкой с защитой от redirect-downgrade и потоковым SHA-256 через абстрактный трейт `UpdateInstaller`, а `rudis-platform` + `rudis-desktop` реализуют безопасную распаковку `.zip`, проверку CPU-архитектуры, атомарную подмену бинарей (Linux `rename`+`exec`, Windows `--apply-update`/`--apply-installer`+`ShellExecuteExW("runas")`, macOS `.app` swap+`open`) и перезапуск после полного `drop` ресурсов.

**Tech Stack:** Rust (`edition = "2024"`, `rust-version = "1.92"`), Axum, `tokio`, `tokio-util`, `reqwest 0.12` (`rustls-tls`, `stream`), `sha2 0.10`, `url 2`, `zip 9.10.1` (`deflate`), `libc 0.2`, `windows-sys`, `winit`, OpenGL (`rudis-ui`/`rudis-headless`), Python 3 (`scripts/`), Docker Compose + OpenResty (`deploy/homesrv/`).

**Spec:** `docs/superpowers/specs/2026-12-30-auto-update-design.md` (rev3, коммит `60f8cb7`).

## Global Constraints

- Рабочая директория и ветка: `/home/reyan/projects/rudis/.worktrees/auto-update`, ветка `feat/auto-update` (0 миграций БД).
- Единый источник версии: `[workspace.package] version` в корневом `Cargo.toml`; все крейты workspace используют `version.workspace = true`.
- Базовый сервер по умолчанию: `DEFAULT_SERVER_URL = "https://rudis.wexy-dev.ru"` (переопределяется через `option_env!("RUDIS_DEFAULT_SERVER_URL")`); `CoreRuntimeConfig::default()` задаёт `default_server_url: None` и `NoopUpdateInstaller` для изоляции существующих тестов.
- Без `.unwrap()` / `.expect()` в production-коде (только в тестах); без `#[allow(...)]` для обхода clippy.
- Все OS-вызовы (`spawn_detached_with_stdin`, `exec`, `ShellExecuteExW`, `removexattr`, `close_range`, `atomic_write`, `validate_child_name`) строго внутри `rudis-platform` (запрещены `std::process::Command::{spawn,output,status}` и `std::env::{set_var,remove_var}` вне `rudis-platform`).
- Пиксельно-стабильный UI: округлённые целочисленные координаты и baseline, перенос `Paragraph::new(Wrap::Words)`, никаких блокирующих I/O и крупных per-frame аллокаций на рендер-треде.
- Ресурсная гигиена сборок и тестов: каждая команда `cargo`/`make` запускается под `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3` с `CARGO_TARGET_DIR=/home/reyan/projects/rudis/target`, `CARGO_BUILD_JOBS=4`, `--test-threads=4`, `CARGO_PROFILE_DEV_DEBUG=line-tables-only`, `CARGO_PROFILE_TEST_DEBUG=line-tables-only`, `RUSTFLAGS="-C link-arg=-fuse-ld=mold"`; для `rudis-headless` дополнительно `LIBGL_ALWAYS_SOFTWARE=1`.
- Единственный владелец `Cargo.toml` и `Cargo.lock` — Task 1; последующие задачи их не правят.
- Визуальная верификация: все 5 сцен `UPDATE_SCENES` + `02-auth-login` рендерятся в PNG при `2560x1440` scale `1.333` и проверяются глазами; `STAGE1_SCENES.len() == 12` не меняется.

## Review Focus

1. **Кэш манифеста и `O_NOFOLLOW` при битом/удалённом/подменённом `manifest.json` или артефакте:** при удалении `manifest.json` кэш обязан сброситься и вернуть `404` (`UPDATES_NOT_CONFIGURED`), а при подмене на симлинк, битый JSON или несовпадении размера артефакта с `size_bytes` в манифесте — вернуть `503` (`UPDATE_MANIFEST_INVALID`), никогда не отдавая старый кэш или недописанный файл. Покрыто тестами Task 2.
2. **Redirect-downgrade и не-loopback `http://` на клиенте:** любой редирект `https:// -> http://` (как на манифесте, так и на артефакте) обязан отклоняться, а старт/логин на не-loopback `http://` — работать fail-open без дедлока. Покрыто тестами Task 5.
3. **Гонка стартовой проверки и ручного входа на другой сервер:** если стартовая проверка на `default_server_url` ещё идёт или дала `Mandatory`, ручной вход на другой сервер обязан отменить фоновую проверку (`check_generation`), перепроверить целевой сервер до отправки кредов и не кэшировать `Mandatory`/ошибки в `checked_server_url`. Покрыто тестами Task 6.
4. **Zip Slip, дубликаты путей, чужая CPU-архитектура и таймаут pipe EOF в helper'е:** распаковка `.zip` обязана отклонять `../`, `\`, `:`, дубликаты путей, симлинки и бинари чужой архитектуры (допуская WOW64 `0x014C` для `WindowsInstaller`), а helper при таймауте `stdin` EOF обязан прервать замену и записать `last-update-error.txt`, не трогая живой процесс. Покрыто тестами Tasks 3–4.
5. **Захват ввода, закрытие окна и переполнение текста в `UpdateModal`:** `FocusChanged` и `KeyUp` (PTT/Mute) обязаны обрабатываться до модалки; во время `Verifying`/`Installing` `CloseRequested` и `TrayCommand::Quit` игнорируются; длинные `release_notes` (до 4096 байт) и пути без пробелов не вызывают overflow в `layout_audit` на `1280x720@1.0` и `2560x1440@1.333`. Покрыто тестами Tasks 7–9.

## Shared Interfaces

| Символ / Контракт | Владелец | Потребители | Сигнатура / Формат |
|---|---|---|---|
| `AppVersion`, `UpdateManifestDto`, `UpdateTargetDto`, `UpdateEvaluation`, `validate_artifact_filename`, `normalize_release_notes`, `evaluate_update` | Task 1 (`rudis-proto`) | Tasks 2, 5, 6, 8 | `rudis_proto::updates::{AppVersion, UpdateManifestDto, UpdateTargetDto, UpdateEvaluation, ManifestValidationError, validate_artifact_filename, normalize_release_notes, evaluate_update}` |
| `ErrorCode::{UpdatesNotConfigured, UpdateManifestInvalid}` | Task 1 (`rudis-proto`) | Tasks 2, 5 | `404` / `"UPDATES_NOT_CONFIGURED"`, `503` / `"UPDATE_MANIFEST_INVALID"` |
| `GET /api/v1/updates/manifest`, `GET /api/v1/updates/artifacts/{filename}` | Task 2 (`rudis-server`) | Tasks 5, 6 | JSON `UpdateManifestDto` + `ETag`/`304`; octet-stream + `Content-Length`/`ETag` |
| `spawn_detached_with_stdin`, `spawn_detached` | Task 3 (`rudis-platform`) | Tasks 4, 8 | `pub fn spawn_detached_with_stdin(command: &mut Command, stdin: Stdio) -> io::Result<u32>` |
| `rudis_platform::updater::*` | Tasks 3–4 (`rudis-platform`) | Task 8 | `UpdateError`, `StagedArtifactKind`, `UpdateTargetAccess`, `PreparedUpdate`, `check_current_install_target`, `staging_root`, `prepare_update`, `finalize_and_restart`, `take_last_update_error`, `cleanup_stale_staging`, `run_apply_update_cli`, `run_apply_installer_cli`, `run_cleanup_update_cli` (плюс существующий `rudis_platform::reveal_path`) |
| `DEFAULT_SERVER_URL`, `UpdateInstaller`, `NoopUpdateInstaller`, `UpdateOfferView`, `UpdateUiState`, `CoreCommand::{StartUpdateDownload, CancelUpdateDownload, RetryUpdate, DismissUpdate}` | Task 5 (`rudis-core`) | Tasks 6, 7, 8, 9 | `rudis_core::{DEFAULT_SERVER_URL, current_app_version, current_target_platform, UpdateInstaller, NoopUpdateInstaller, CoreUpdateError, CoreUpdateTargetAccess, CoreStagedArtifactKind, CorePreparedUpdate, UpdateOfferView, UpdateUiState}` |
| `CoreRuntimeConfig::for_desktop` | Task 6 (`rudis-core`) | Task 8 | `pub fn for_desktop(installer: Arc<dyn UpdateInstaller>) -> Self` |
| `UiAction::RevealPath(String)`, `UpdateModalState`, `AuthScreenState::user_edited_server_url` | Task 7 (`rudis-ui`) | Tasks 8, 9 | `UiAction::RevealPath(String)`, `rudis_ui::update_modal::UpdateModalState` |
| `DesktopUserEvent::RestartForUpdate(PreparedUpdate)`, `run_desktop_session` | Task 8 (`rudis-desktop`) | `rudis-desktop` | `run_desktop_session(...) -> Result<Option<PreparedUpdate>, ExitCode>` |
| `UPDATE_SCENES` | Task 9 (`rudis-headless`) | `rudis-headless` | `pub type SceneFactory = fn() -> UiApp; pub const UPDATE_SCENES: &[(&str, SceneFactory)]` в `rudis_headless::update_scenes` (реэкспорт из `lib.rs`; 5 сцен, `STAGE1_SCENES.len() == 12` без изменений) |

## Execution Waves

- **Wave 1:** Task 1 (единственный владелец `Cargo.toml` и `Cargo.lock`).
- **Wave 2 (параллельно после Task 1):** Task 2, Task 3, Task 5, Task 10, Task 11.
- **Wave 3 (параллельно после зависимостей):** Task 4 (после 3), Task 6 (после 5), Task 7 (после 5).
- **Wave 4 (параллельно после зависимостей):** Task 8 (после 4, 6, 7), Task 9 (после 7).
- **Wave 5 (финальная приёмка):** hard gates (`make fmt-check`, `make check`, `make clippy`, `make test`, `make test-server-db` если доступен `DATABASE_URL`), рендер PNG `2560x1440 @ 1.333` и осмотр глазами, финальное перекрёстное ревью.

---

### Task 1: Workspace dependencies, version alignment, and `rudis-proto` update protocol

**Files:**
- Modify: `Cargo.toml`, `Cargo.lock`, `crates/rudis-desktop/Cargo.toml`, `crates/rudis-draw/Cargo.toml`, `crates/rudis-gl/Cargo.toml`, `crates/rudis-headless/Cargo.toml`, `crates/rudis-media/Cargo.toml`, `crates/rudis-platform/Cargo.toml`, `crates/rudis-text/Cargo.toml`, `crates/rudis-proto/Cargo.toml`, `crates/rudis-server/Cargo.toml`
- Modify: `crates/rudis-proto/src/error.rs`, `crates/rudis-proto/src/lib.rs`
- Create: `crates/rudis-proto/src/updates.rs`
- Test: `crates/rudis-proto/src/updates.rs` (inline `#[cfg(test)] mod tests`) + `crates/rudis-proto/src/lib.rs` (`error_code_serde_roundtrip`)

**Interfaces:**
- Consumes: `[workspace.package] version`, `url = { workspace = true }`, `chrono`, `serde`, `thiserror`.
- Produces:
  - `ErrorCode::UpdatesNotConfigured` (`404`, `"UPDATES_NOT_CONFIGURED"`), `ErrorCode::UpdateManifestInvalid` (`503`, `"UPDATE_MANIFEST_INVALID"`).
  - `rudis_proto::updates::AppVersion { pub major: u64, pub minor: u64, pub patch: u64 }` (`Ord`, `PartialOrd`, `Eq`, `Copy`, `Clone`, `Debug`, `Display`, `FromStr`, string `Serialize`/`Deserialize`).
  - `rudis_proto::updates::UpdateTargetDto { pub url: String, pub sha256: String, pub size_bytes: u64, pub installer_url: Option<String>, pub installer_sha256: Option<String>, pub installer_size_bytes: Option<u64> }`.
  - `rudis_proto::updates::UpdateManifestDto { pub schema_version: u32, pub version: AppVersion, pub min_supported_version: Option<AppVersion>, pub published_at: Option<DateTime<Utc>>, pub release_notes: Option<String>, pub targets: BTreeMap<String, UpdateTargetDto> }` + `pub fn validate(&self) -> Result<(), ManifestValidationError>`.
  - `rudis_proto::updates::UpdateEvaluation { UpToDate, Available { mandatory: bool, target: UpdateTargetDto }, MandatoryUnsupportedPlatform }`.
  - `pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;`, `pub const MAX_ARTIFACT_BYTES: u64 = 256 * 1024 * 1024;`, `pub const MAX_RELEASE_NOTES_BYTES: usize = 4096;`, `pub const LOCAL_ARTIFACT_PREFIX: &str = "/api/v1/updates/artifacts/";`, `pub const ALLOWED_TARGETS: &[&str] = &["linux-x86_64", "linux-aarch64", "windows-x86_64", "windows-aarch64", "macos-aarch64", "macos-x86_64", "macos-universal"];`.
  - `pub fn validate_artifact_filename(name: &str) -> Result<(), ManifestValidationError>`.
  - `pub fn normalize_release_notes(raw: &str) -> String`.
  - `pub fn evaluate_update(current: AppVersion, manifest: &UpdateManifestDto, target_key: &str) -> UpdateEvaluation`.

Объём: результатов 3 · тестов 7 · вход ~18k · дифф ~550 строк
Агенты: implementer ds-low · reviewer ds-high — high: task review public protocol & validation contract

**Review Focus:**
- `AppVersion` отклоняет ведущие нули (`01.0.0`), префикс `v`, пробелы, prerelease (`1.0.0-rc1`) и не-объектный/числовой JSON.
- `UpdateManifestDto::validate()` проверяет коллизию метаданных `(sha256, size_bytes)` при совпадении локального имени артефакта между любыми `url`/`installer_url`, запрещает `userinfo` в URL и не-`.exe` в `installer_url`, и проверяет `manifest.json` регистронезависимо.
- `version.workspace = true` выставлено во всех 7 крейтах с литералом `"0.1.0"`; `zip = { version = "9.10.1", default-features = false, features = ["deflate"] }` не ломает `Cargo.lock`.

- [ ] **Step 1: Выровнять workspace-версии и зависимости в `Cargo.toml`**
  - В корневом `Cargo.toml` добавить в `[workspace.dependencies]`: `zip = { version = "9.10.1", default-features = false, features = ["deflate"] }`.
  - Заменить `version = "0.1.0"` на `version.workspace = true` в `crates/{rudis-desktop,rudis-draw,rudis-gl,rudis-headless,rudis-media,rudis-platform,rudis-text}/Cargo.toml`.
  - Добавить `url = { workspace = true }` в `crates/rudis-proto/Cargo.toml`.
  - Добавить `[target.'cfg(unix)'.dependencies] libc = "0.2"` в `crates/rudis-server/Cargo.toml`.
  - В `crates/rudis-platform/Cargo.toml` перевести `url` на `url = { workspace = true }` и добавить `zip = { workspace = true }`.

- [ ] **Step 2: Добавить новые варианты `ErrorCode` и обновить `error_code_serde_roundtrip`**
  - В `crates/rudis-proto/src/error.rs` добавить `UpdatesNotConfigured` (`404`, `"UPDATES_NOT_CONFIGURED"`) и `UpdateManifestInvalid` (`503`, `"UPDATE_MANIFEST_INVALID"`) в enum, `http_status()`, `ALL` и `Display`.
  - Проверить, что `error_code_serde_roundtrip` в `crates/rudis-proto/src/lib.rs` покрывает все 27 вариантов.

- [ ] **Step 3: Написать падающие юнит-тесты в `crates/rudis-proto/src/updates.rs`**
  - Тесты (6 штук в `updates.rs` + 1 обновлённый `error_code_serde_roundtrip` в `lib.rs` = 7):
    1. `app_version_parse_ord_and_string_serde` — валидные `0.0.0`, `0.1.0`, `1.2.3`; отклонение `v1.0.0`, `01.0.0`, `1.0`, `1.0.0-alpha`, `1.0.0 `, числового JSON `100`; порядок `Ord`.
    2. `validate_artifact_filename_rules` — валидные `Rudis-0.2.0-linux-x86_64.zip`; отклонение пустого, >128 байт, `.hidden`, `a..b`, `../x`, `manifest.json`, `MANIFEST.JSON`, пробелов и `\`.
    3. `manifest_validate_schema_version_min_supported_and_release_notes` — эталонный JSON из §3.3 спеки валиден; отклонение `schema_version != 1`, `min_supported_version > version`, `release_notes > 4096` байт, NUL/`\x07`, принятие `\r\n`/`\t` и `normalize_release_notes("a\r\nb\rc") == "a\nb\nc"`.
    4. `manifest_validate_urls_sha_size_and_installer_triples` — отклонение uppercase/короткого `sha256`, `size_bytes == 0`, `size_bytes > 256 MiB`, пустого `targets` и >16 записей, неизвестного таргета, `http://example.com/a.zip`, `https://user:pass@example.com/a.zip`, `http://127.0.0.1:8080/a.zip` разрешён, неполной тройки `installer_*`, `installer_url` без `.exe` (и принятие `.EXE`).
    5. `manifest_validate_rejects_local_artifact_collision_with_different_metadata` — два таргета с одинаковым `/api/v1/updates/artifacts/shared.zip` и разными `sha256` или `size_bytes` → ошибка; с одинаковыми → Ok.
    6. `evaluate_update_matrix` — `UpToDate` при `<= current` (даунгрейд), `Optional` на patch/minor, `Mandatory` при `latest.major > current.major`, `Mandatory` при `current < min_supported_version`, fallback `macos-aarch64 -> macos-universal`, отсутствие таргета: `UpToDate` при `!mandatory` и `MandatoryUnsupportedPlatform` при `mandatory`.

- [ ] **Step 4: Реализовать `crates/rudis-proto/src/updates.rs` и реэкспорт в `lib.rs`**
  - Реализовать все типы, `validate()`, `validate_artifact_filename()`, `normalize_release_notes()`, `evaluate_update()` строго по §3 спеки.
  - Подключить `pub mod updates;` в `crates/rudis-proto/src/lib.rs`.

- [ ] **Step 5: Проверить сборку и тесты `rudis-proto`, зафиксировать коммит**
  - Run: `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo test -p rudis-proto -- --test-threads=4`
  - Expected: все тесты `rudis-proto` (включая 7 новых/обновлённых) PASS.
  - Commit: `git add Cargo.toml Cargo.lock crates/*/Cargo.toml crates/rudis-proto/src/ && git commit -m "feat(proto): add auto-update manifest protocol and align workspace versions"`

---

### Task 2: `rudis-server` update endpoints, manifest cache, per-IP rate limits, and `deploy/homesrv/`

**Files:**
- Create: `crates/rudis-server/src/updates.rs`, `crates/rudis-server/tests/updates_api.rs`
- Modify: `crates/rudis-server/src/config.rs`, `crates/rudis-server/src/auth.rs`, `crates/rudis-server/src/lib.rs`, `deploy/homesrv/docker-compose.yml`, `deploy/homesrv/openresty/rudis.conf`

**Interfaces:**
- Consumes: `rudis_proto::updates::{UpdateManifestDto, MAX_MANIFEST_BYTES, LOCAL_ARTIFACT_PREFIX, validate_artifact_filename}`, `rudis_proto::ErrorCode::{UpdatesNotConfigured, UpdateManifestInvalid, BadRequest, NotFound, RateLimited}`, `ClientIp`, `AppError`, `tokio_util::io::ReaderStream`.
- Produces:
  - `ServerConfig.releases_dir: Option<PathBuf>` (`RUDIS_RELEASES_DIR`, пустое/отсутствующее → `None`, в `for_test` → `None`).
  - `RateLimiter` per-IP скоупы `IpRateScope::{Auth, UpdateManifest, UpdateArtifact}` (`10/60s`, `60/60s`, `20/60s`) + `pub fn check_ip_scope(&self, ip: IpAddr, scope: IpRateScope) -> Result<(), AppError>`.
  - `pub struct ManifestCache` (обёртка над `tokio::sync::RwLock<Option<CachedManifest>>`) в `AppState`.
  - Роуты в `build_router`: `GET /api/v1/updates/manifest`, `GET /api/v1/updates/artifacts/{filename}`.
  - Конфиги деплоя: `deploy/homesrv/docker-compose.yml` (`RUDIS_RELEASES_DIR`, volume `${RELEASES_DIR:-./releases}:/var/lib/rudis/releases:ro`) и `deploy/homesrv/openresty/rudis.conf` (`location ^~ /api/v1/updates/artifacts/`).

Объём: результатов 3 · тестов 8 · вход ~28k · дифф ~750 строк
Агенты: implementer ds-low · reviewer ds-high — high: task review security, O_NOFOLLOW, cache invalidation & rate limits

**Review Focus:**
- `manifest.json` и артефакты на Unix открываются с `O_NOFOLLOW` (через `OpenOptionsExt::custom_flags(libc::O_NOFOLLOW)` в `spawn_blocking` или `tokio::fs::OpenOptions`), проверка `is_file()` и размера выполняется через `fstat` (`file.metadata().await`) на открытом дескрипторе.
- При `NotFound` или любой ошибке чтения/парсинга/валидации `manifest.json` write-lock очищает кэш (`*guard = None`), чтобы старый кэш не переживал удаление или порчу файла.
- `If-None-Match` разбирает `*`, `"<etag>"`, `W/"<etag>"` и списки через запятую по RFC 9110.
- `RateLimiter` для `UpdateManifest` / `UpdateArtifact` не делит бакет с `ip_auth`.
- В `deploy/homesrv/openresty/rudis.conf` блок `location ^~ /api/v1/updates/artifacts/` стоит ДО `location /api/v1/` и содержит все proxy-заголовки из §4.3.

- [ ] **Step 1: Написать падающие интеграционные тесты в `crates/rudis-server/tests/updates_api.rs`**
  - Хелпер собирает `AppState::new(PgPoolOptions::new().connect_lazy("postgres://127.0.0.1:1/unused")?, config, Arc::new(NoopLiveKitClient), Arc::new(NoopEventHub))` (из `config.rs:479,548`) и `build_router(state)` (подключает `ConnectInfo<SocketAddr>` через `into_make_service_with_connect_info` на локальном `TcpListener` `127.0.0.1:0` или `Request::extensions_mut().insert(ConnectInfo(...))`).
  - 8 тестов:
    1. `manifest_returns_404_when_unconfigured_or_missing` — `releases_dir: None` и пустой каталог → `404` с `code == "UPDATES_NOT_CONFIGURED"`.
    2. `manifest_returns_200_etag_and_304_on_if_none_match` — `200`, `ETag`, `Cache-Control: no-cache`, `X-Content-Type-Options: nosniff`; затем `304` на `"<etag>"`, `W/"<etag>"`, `"other", "<etag>"`, `*`; `200` на `"wrong"`.
    3. `manifest_hot_reloads_and_clears_cache_on_delete` — замена `manifest.json` меняет `ETag` и версию без рестарта; удаление файла сразу даёт `404` (кэш сброшен).
    4. `manifest_returns_503_and_clears_cache_on_corrupt_oversize_or_symlink` — битый JSON, файл `> 256 KiB` и (на `#[cfg(unix)]`) симлинк → `503` с `code == "UPDATE_MANIFEST_INVALID"` (с проверкой, что ранее прогретый кэш сброшен).
    5. `artifact_downloads_whitelisted_file_and_rejects_unlisted` — `200`, `Content-Type: application/octet-stream`, `Content-Length`, `ETag: "<sha256>"`, `Content-Disposition: attachment; filename="..."`, `Cache-Control: public, max-age=3600`, `X-Content-Type-Options: nosniff`, тело совпадает; посторонний файл в каталоге → `404`.
    6. `artifact_rejects_invalid_filename_symlink_and_size_mismatch` — `%2e%2e%2fetc`, `..`, `a..b`, `manifest.json`, `.dot` → `400` (не незакодированный `../etc`, который роутер Axum нормализует до `404`); (на `#[cfg(unix)]`) симлинк → `503`; изменение размера файла на диске != `size_bytes` в манифесте → `503` (`UPDATE_MANIFEST_INVALID`).
    7. `update_rate_limits_return_429_and_stay_isolated_from_auth` — 61-й запрос на manifest и 21-й на artifact с одного IP дают `429` (`RATE_LIMITED`), при этом `check_auth_ip` для того же IP остаётся доступным.
    8. `server_config_reads_optional_releases_dir` — проверка чистой функции `parse_releases_dir_env(val: Option<&str>) -> Option<PathBuf>` (без `std::env::set_var` вне `rudis-platform`!): `None`/пустая/пробельная строка → `None`, путь → `Some(PathBuf)`.

- [ ] **Step 2: Расширить `ServerConfig`, `RateLimiter` и `AppState`**
  - `crates/rudis-server/src/config.rs`: добавить `pub releases_dir: Option<PathBuf>`, чтение `RUDIS_RELEASES_DIR` в `from_env()`, `releases_dir: None` в `for_test(...)` (и `Debug` формат).
  - `crates/rudis-server/src/auth.rs`: добавить `pub enum IpRateScope { Auth, UpdateManifest, UpdateArtifact }`, константы `UPDATE_MANIFEST_RPM = 60`, `UPDATE_ARTIFACT_RPM = 20`, отдельные бакеты в `RateLimiter` (сохранив `check_auth_ip`/`check_auth_ip_at` обратно совместимыми) и метод `check_ip_scope`.
  - `crates/rudis-server/src/lib.rs`: подключить `pub mod updates;`, добавить `manifest_cache: Arc<updates::ManifestCache>` в `AppState` (инициализировать в **обоих** конструкторах `AppState::new` `:58` и `AppState::with_ws_hub` `:83`), логировать при старте (`info!`/`warn!`) если `releases_dir` отсутствует, смонтировать `GET /api/v1/updates/manifest` и `GET /api/v1/updates/artifacts/{filename}` в `build_router`.

- [ ] **Step 3: Реализовать `crates/rudis-server/src/updates.rs`**
  - `ManifestCache` с проверкой метаданных `(modified, len, unix (dev, ino))`, чтением вне write-lock, `O_NOFOLLOW` + `fstat` regular file + `<= MAX_MANIFEST_BYTES`, парсингом `UpdateManifestDto::validate()`, построением `allowed_artifacts`, сбросом кэша на ошибках/NotFound.
  - Хендлеры `get_manifest` и `get_artifact` строго по §4.1–4.2 спеки.

- [ ] **Step 4: Обновить `deploy/homesrv/docker-compose.yml` и `deploy/homesrv/openresty/rudis.conf`**
  - Добавить `RUDIS_RELEASES_DIR: /var/lib/rudis/releases` и `${RELEASES_DIR:-./releases}:/var/lib/rudis/releases:ro` в `rudis-server` (`docker-compose.yml`).
  - Добавить `location ^~ /api/v1/updates/artifacts/` из §4.3 спеки перед `location /api/v1/` в `openresty/rudis.conf`.

- [ ] **Step 5: Прогнать тесты `rudis-server` и закоммитить**
  - Run: `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo test -p rudis-server --test updates_api -- --test-threads=4`
  - Expected: все 8 тестов PASS; также `cargo check -p rudis-server --all-targets` чистый.
  - Commit: `git add crates/rudis-server/ deploy/homesrv/ && git commit -m "feat(server): add update manifest/artifact endpoints and deploy config"`

---

### Task 3: `rudis-platform` detached spawn, probe-file access, safe zip extraction, and binary arch validation

**Files:**
- Modify: `crates/rudis-platform/src/process.rs`, `crates/rudis-platform/src/lib.rs`
- Create: `crates/rudis-platform/src/updater.rs`, `crates/rudis-platform/tests/updater_extract.rs`

**Interfaces:**
- Consumes: `zip` (из Task 1), `rudis_platform::{AppPaths, app_paths, atomic_write, validate_child_name}`.
- Produces:
  - В `rudis_platform::process`: `pub fn spawn_detached_with_stdin(command: &mut Command, stdin: Stdio) -> io::Result<u32>`, `pub fn spawn_detached(command: &mut Command) -> io::Result<u32>`.
  - В `rudis_platform::updater`:
    - `pub enum UpdateError { Io(String), InvalidArchive(String), InvalidBinary(String), PermissionDenied(String), UnsupportedInstall(String), HelperFailed(String) }` (+ `Display`, `Error`).
    - `pub enum StagedArtifactKind { ZipArchive, WindowsInstaller }`.
    - `pub enum UpdateTargetAccess { Writable, ReadOnlyRequiresElevation { install_dir: PathBuf }, Unsupported { reason: String } }`.
    - `pub enum TargetPlatformOs { LinuxX86_64, LinuxAarch64, WindowsX86_64, WindowsAarch64, MacOsAarch64, MacOsX86_64 }`.
    - `#[derive(Clone, Debug)] pub struct PreparedUpdate` (platform payload: Linux `canonical_exe`, Windows `helper_exe`/`args`/`stage_dir`/`kind`, macOS `helper_exe`/`new_app`/`app_bundle`; `Clone` обязателен для безопасного `downcast_ref::<PreparedUpdate>().cloned()` в Task 8).
    - `pub fn check_install_target_for_dir(dir: &Path) -> UpdateTargetAccess`.
    - `pub fn extract_zip_safely(archive_path: &Path, dest_dir: &Path) -> Result<Vec<PathBuf>, UpdateError>` и `pub fn extract_zip_safely_with_limits(archive_path: &Path, dest_dir: &Path, max_entries: usize, max_unpacked_bytes: u64) -> Result<Vec<PathBuf>, UpdateError>` (лимиты по умолчанию: `MAX_ZIP_ENTRIES = 2048`, `MAX_UNPACKED_BYTES = 512 * 1024 * 1024`).
    - `pub fn validate_elf_header(bytes: &[u8], expected_machine: u16) -> Result<(), UpdateError>`.
    - `pub fn validate_pe_header(bytes: &[u8], allowed_machines: &[u16]) -> Result<(), UpdateError>`.
    - `pub fn validate_macho_header(bytes: &[u8], expected_cputype: u32) -> Result<(), UpdateError>`.
    - `pub fn validate_staged_payload(extracted_dir: &Path, target: TargetPlatformOs) -> Result<StagedBinaries, UpdateError>`.
    - `pub fn take_last_update_error_in(state_dir: &Path) -> Option<String>`, `pub fn write_last_update_error_in(state_dir: &Path, message: &str) -> io::Result<()>`.
    - `pub fn cleanup_stale_staging_in(cache_dir: &Path, install_dir: Option<&Path>)`.
    - `pub fn is_within_updates_cache(cache_dir: &Path, candidate: &Path) -> bool`.

Объём: результатов 3 · тестов 8 · вход ~24k · дифф ~700 строк
Агенты: implementer ds-low-agentic · reviewer ds-high — high: task review security zip extraction & binary validation

**Review Focus:**
- `spawn_detached_with_stdin` НЕ использует `ManagedChild`, `ProcessTree` и `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`; на Windows пробует `CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS | CREATE_BREAKAWAY_FROM_JOB` с откатом без `CREATE_BREAKAWAY_FROM_JOB` при `ERROR_ACCESS_DENIED`.
- `extract_zip_safely` проверяет `enclosed_name()`, `validate_child_name` на каждом сегменте, запрещает `\` и `:`, отклоняет дубликаты нормализованных путей, отклоняет симлинки/FIFO/device/socket по `unix_mode`, ограничивает суммарный размер через `Read::take(remaining + 1)`.
- `validate_pe_header` для `WindowsInstaller` допускает `0x014C` (WOW64) и нативный `Machine`; для `ZipArchive` требует строго нативный `Machine`.
- `validate_macho_header` поддерживает как thin Mach-O (`FEEDFACF`/`CFFAEDFE`), так и Universal FAT (`CAFEBABE`/`BEBAFECA` с проверкой наличия нужного `cputype` slice).

- [ ] **Step 1: Написать падающие тесты в `crates/rudis-platform/tests/updater_extract.rs`**
  - 8 тестов:
    1. `spawn_detached_with_stdin_receives_pipe_eof` — создаёт `std::io::pipe()`, спавнит `/bin/sh -c "cat >/dev/null"` (на Unix), закрывает `write_end`, проверяет ненулевой PID и отсутствие паники.
    2. `extract_zip_safely_valid_root_and_single_top_dir` — распаковывает валидный zip с файлами и подкаталогом, проверяет содержимое и `0o755` права на Unix.
    3. `extract_zip_safely_rejects_traversal_backslash_and_colon` — `../evil`, `a\b`, `C:foo` отклоняются без создания файлов за пределами `dest_dir`.
    4. `extract_zip_safely_rejects_duplicate_paths` — два entry с одинаковым нормализованным путём отклоняются.
    5. `extract_zip_safely_rejects_symlink_and_fifo_modes` — entry с `unix_mode = 0o120777` (symlink) и `0o010644` (FIFO) отклоняются.
    6. `extract_zip_safely_enforces_entry_and_size_limits` — проверка превышения лимита записей и суммарного распакованного размера через `extract_zip_safely_with_limits`.
    7. `validate_binary_headers_elf_pe_macho_and_wow64` — валидные/невалидные ELF (`0x3E`/`0xB7`), PE (`0x8664`/`0xAA64`, WOW64 `0x014C` разрешён для installer и запрещён для portable), Mach-O thin и FAT universal, а также отклонение архива без `rudis-media-worker`.
    8. `probe_file_access_last_error_and_stale_staging_cleanup` — `check_install_target_for_dir` на writable temp dir (и read-only dir на Unix не-root), `write_last_update_error_in` + однократный `take_last_update_error_in`, `cleanup_stale_staging_in` чистит `run-*`/`stage-*`/`*.bak.*`, `is_within_updates_cache` отклоняет `..` и симлинки.

- [ ] **Step 2: Добавить `spawn_detached_with_stdin` и `spawn_detached` в `crates/rudis-platform/src/process.rs`**
  - Реализовать Unix (`process_group(0)`, stdout/stderr null, `stdin`) и Windows (`CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS` + попытка `CREATE_BREAKAWAY_FROM_JOB` с fallback при `ERROR_ACCESS_DENIED`), реэкспортировать в `crates/rudis-platform/src/lib.rs`.

- [ ] **Step 3: Реализовать `crates/rudis-platform/src/updater.rs` и подключить `pub mod updater;` в `lib.rs`**
  - Реализовать все типы, `check_install_target_for_dir`, `extract_zip_safely`/`extract_zip_safely_with_limits`, ELF/PE/Mach-O валидаторы, `validate_staged_payload`, `take_last_update_error_in`/`write_last_update_error_in`, `cleanup_stale_staging_in`, `is_within_updates_cache`. Для уникальных имён `stage-<id>` и probe-файлов использовать существующий `crate::next_operation_id()` (`lib.rs:61-64`) + timestamp (без добавления `rand` в `Cargo.toml`). В `crates/rudis-platform/src/lib.rs` (уже 1489 строк) вносить только минимальные строки `pub mod updater;` и реэкспорт `spawn_detached*`, не превышая 1500 строк.

- [ ] **Step 4: Прогнать тесты `rudis-platform` и закоммитить**
  - Run: `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo test -p rudis-platform --test updater_extract -- --test-threads=4`
  - Expected: все 8 тестов PASS.
  - Commit: `git add crates/rudis-platform/ && git commit -m "feat(platform): add detached spawn, safe zip extraction, and binary validation"`

---

### Task 4: `rudis-platform` OS atomic swap, helper CLI execution, and `finalize_and_restart`

**Files:**
- Create: `crates/rudis-platform/src/updater_os.rs`, `crates/rudis-platform/tests/updater_apply.rs`
- Modify: `crates/rudis-platform/src/updater.rs`, `crates/rudis-platform/src/lib.rs`

**Interfaces:**
- Consumes: Task 3 (`spawn_detached_with_stdin`, `extract_zip_safely`, `validate_staged_payload`, `validate_pe_header`, `check_install_target_for_dir`, `is_within_updates_cache`, `write_last_update_error_in`, `atomic_write`).
- Produces:
  - `pub fn check_current_install_target() -> UpdateTargetAccess` (включая проверку `/AppTranslocation/` и прав переименования `app_bundle` на macOS).
  - `pub fn staging_root() -> Result<PathBuf, UpdateError>` (`app_paths().cache.join("updates")`).
  - `pub fn prepare_update(staged_archive: &Path, kind: StagedArtifactKind, version: &str) -> Result<PreparedUpdate, UpdateError>`.
  - `pub fn finalize_and_restart(prepared: PreparedUpdate) -> Result<(), UpdateError>`.
  - `pub fn run_apply_update_cli(source_dir: &Path, target_dir: &Path, wait_stdin: bool, relaunch: bool) -> Result<(), UpdateError>`.
  - `pub fn run_apply_installer_cli(installer: &Path, target_dir: &Path, wait_stdin: bool, relaunch: bool) -> Result<(), UpdateError>`.
  - `pub fn run_cleanup_update_cli(stage_dir: &Path) -> Result<(), UpdateError>` (с retry до 5 s для освобождения helper `.exe` на Windows; удаляет строго `<stage_dir>` и `.rudis-*.bak.*` с терпимостью к `NotFound`, не трогая чужие активные `run-*`).
  - Кроссплатформенные тестируемые функции (вызываются из `run_*_cli` до OS-специфичного кода, чтобы тесты на Linux не зависели от `OnceLock` `APP_ROOT_OVERRIDE` и не мутировали `XDG_CACHE_HOME`):
    - `pub fn run_cleanup_update_in(cache_dir: &Path, install_dir: Option<&Path>, stage_dir: &Path) -> Result<(), UpdateError>`
    - `pub fn validate_apply_update_paths(target_os: TargetPlatformOs, current_exe: &Path, cache_dir: &Path, source_dir: &Path, target_dir: &Path) -> Result<(), UpdateError>`
    - `pub fn validate_apply_installer_paths(current_exe: &Path, cache_dir: &Path, installer: &Path, target_dir: &Path) -> Result<(), UpdateError>`
    - `pub fn wait_for_stdin_eof(reader: impl Read + Send + 'static, timeout: Duration) -> Result<(), UpdateError>`
    - `pub fn swap_linux_binaries_in_dir(install_dir: &Path, main_name: &OsStr, new_main: &Path, new_worker: &Path) -> Result<(), UpdateError>`

Объём: результатов 2 · тестов 7 · вход ~26k · дифф ~700 строк
Агенты: implementer ds-low-agentic · reviewer ds-high — high: task review OS swap atomicity, rollback & CLI security guards

**Review Focus:**
- На Linux `canonical_exe` фиксируется ДО `rename`; бэкап делается через `hard_link` (fallback `fs::copy`), никогда не `rename` до подмены; при сбое 2-го `rename` 1-й откатывается (восстановление из `.bak.<pid>` или удаление нового `rudis-media-worker`, если старого не было); перед `exec` ставится `FD_CLOEXEC` на FDs `>= 3` через `libc::syscall(libc::SYS_close_range, 3, !0u32, 4)` с fallback по `/proc/self/fd`.
- На Windows/macOS родитель передаёт `read_end` из `std::io::pipe()` в `spawn_detached_with_stdin` и **только после успешного спавна** делает `std::mem::forget(write_end)`. При ошибке `spawn_detached_with_stdin` в `finalize_and_restart` (как и при ошибке `exec` на Linux) причина записывается в `last-update-error.txt` через `atomic_write`. Helper при таймауте 15 s на `stdin` EOF прерывает замену и пишет `last-update-error.txt`.
- На Windows `--apply-installer` зовёт `CoInitializeEx(COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)` + `ShellExecuteExW("runas", ...)` с `SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC`, `/SILENT /SUPPRESSMSGBOXES /ALLUSERS /DIR="<без хвостового \>" /CLOSEAPPLICATIONS`, проверяет `hProcess != null`, ждёт `WaitForSingleObject` + `GetExitCodeProcess` + `CloseHandle`, и сам перезапускает `<target_dir>/rudis-desktop.exe --cleanup-update <stage>` (при ошибке/отмене UAC также пишет `last-update-error.txt`).
- На macOS ошибка удаления `.Rudis.app.bak.<pid>` после успешного второго `rename` не откатывает обновление; запуск через `/usr/bin/open <app_bundle>` (без `-n`, до 3 попыток с шагом 200 ms, fallback на прямой detached-запуск).
- CLI-флаги `--apply-update`, `--apply-installer`, `--cleanup-update` жёстко проверяют пути и отклоняют симлинки по §6.3 спеки.

- [ ] **Step 1: Написать падающие тесты в `crates/rudis-platform/tests/updater_apply.rs`**
  - 7 тестов:
    1. `linux_swap_replaces_both_binaries_atomically` — подмена `rudis-desktop` + `rudis-media-worker`, проверка нового содержимого, `0o755` и отсутствия `.bak.*`/`.new.*`.
    2. `linux_swap_succeeds_when_old_media_worker_absent` — если старого `rudis-media-worker` не было, оба новых файла появляются без ошибки.
    3. `linux_swap_rolls_back_media_worker_when_main_rename_fails` — при сбое 2-го `rename` (например, целевой `rudis-desktop` — непустой каталог) старый `rudis-media-worker` восстанавливается (а если его не было — новый удаляется).
    4. `wait_for_stdin_eof_returns_ok_on_close_and_errors_on_timeout` — через `std::io::pipe()`: закрытие `write_end` → `Ok(())`; открытый `write_end` с коротким timeout `80ms` → `Err(UpdateError::HelperFailed(_))`.
    5. `cleanup_update_cli_removes_valid_stage_and_rejects_escape_or_symlink` — через `run_cleanup_update_in` на временных каталогах: удаляет `<cache>/updates/stage-123` и `.rudis-*.bak.*`, не трогает соседний `run-active`, отклоняет пути вне `<cache>/updates/` и симлинки.
    6. `apply_update_cli_rejects_symlinks_and_untrusted_paths` — через `validate_apply_update_paths` (Windows и macOS ветки): отклоняет симлинк в `source_dir`/`target_dir`, `source_dir` вне `<cache>/updates/` или не равный `current_exe.parent()`, и невалидный `target_dir`.
    7. `apply_installer_cli_rejects_non_exe_symlink_and_outside_cache` — через `validate_apply_installer_paths`: отклоняет не-`.exe`, симлинк, путь вне `<cache>/updates/` и невалидный PE-файл.

- [ ] **Step 2: Реализовать `crates/rudis-platform/src/updater_os.rs` и подключить экспорты в `updater.rs` / `lib.rs`**
  - Реализовать Linux (`prepare_update`, `swap_linux_binaries_in_dir`, `set_cloexec_from_3`, `finalize_and_restart` с `CommandExt::exec`), Windows (`prepare_update` для `ZipArchive` и `WindowsInstaller`, `finalize_and_restart` с `std::io::pipe()`, `run_apply_update_cli` с retry-циклом 5 s / 100 ms, `run_apply_installer_cli` с `ShellExecuteExW("runas")`), macOS (`AppTranslocation`, `.app` swap, `removexattr`, `/usr/bin/open` retry 3x200ms), `run_cleanup_update_cli`, `wait_for_stdin_eof`.

- [ ] **Step 3: Прогнать тесты `rudis-platform` и закоммитить**
  - Run: `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo test -p rudis-platform -- --test-threads=4`
  - Expected: все тесты `rudis-platform` PASS.
  - Commit: `git add crates/rudis-platform/ && git commit -m "feat(platform): implement OS atomic binary swap, CLI helpers, and restart"`

---

### Task 5: `rudis-core` update contracts and secure HTTPS update client

**Files:**
- Modify: `crates/rudis-core/src/traits.rs`, `crates/rudis-core/src/ui_contract.rs`, `crates/rudis-core/src/lib.rs`, `crates/rudis-core/src/store.rs` (строка `1059`: поле `update: UpdateUiState::Idle` в `AppState::snapshot()`), `crates/rudis-core/src/runtime.rs` (заглушки match-веток для 4 новых `CoreCommand` в `handle_command`)
- Create: `crates/rudis-core/src/updater.rs`, `crates/rudis-core/tests/updater_http.rs`

**Interfaces:**
- Consumes: `rudis_proto::updates::*`, `reqwest 0.12`, `sha2 0.10`, `url 2`, `tokio::sync::watch`.
- Produces:
  - `pub const DEFAULT_SERVER_URL: &str` (`option_env!("RUDIS_DEFAULT_SERVER_URL")` или `"https://rudis.wexy-dev.ru"`).
  - `pub fn current_app_version() -> AppVersion`, `pub fn current_target_platform() -> String`.
  - В `crates/rudis-core/src/traits.rs`:
    - `pub enum CoreUpdateError { Message(String) }` (+ `Display`, `Error`), `pub enum CoreStagedArtifactKind { ZipArchive, WindowsInstaller }`, `pub enum CoreUpdateTargetAccess { Writable, ReadOnlyRequiresElevation { install_dir: PathBuf }, Unsupported { reason: String } }`, `pub struct CorePreparedUpdate(pub Arc<dyn std::any::Any + Send + Sync>)` (с `Debug` и `Clone`, чтобы не тащить `rudis-platform` в `rudis-core`).
    - `pub trait UpdateInstaller: Send + Sync + std::fmt::Debug + 'static` с методами `check_install_target`, `staging_root`, `prepare_update`, `take_last_update_error`, `cleanup_stale_staging`, `notify_restart_ready`.
    - `pub struct NoopUpdateInstaller` (реализация для тестов и `CoreRuntimeConfig::default()`).
  - В `crates/rudis-core/src/ui_contract.rs`: `UpdateOfferView`, `UpdateUiState`, поле `pub update: UpdateUiState` в `AppStateSnapshot`, варианты `CoreCommand::{StartUpdateDownload, CancelUpdateDownload, RetryUpdate, DismissUpdate}`.
  - В `crates/rudis-core/src/updater.rs`: `UpdateHttpClient` (держит отдельный `loopback_client` с `.no_proxy()` и `remote_client` со стандартным системным прокси), `ManifestFetchOutcome`, `DownloadProgress`, `is_loopback_http_allowed`, `validate_redirect_hop`, `pub(crate) fn normalize_update_server_url(raw: &str) -> Result<Url, CoreUpdateError>`, `fetch_manifest`, `download_artifact`.

Объём: результатов 3 · тестов 8 · вход ~26k · дифф ~700 строк
Агенты: implementer ds-low · reviewer ds-high — high: task review security redirect policy, streaming SHA-256 & core contracts

**Review Focus:**
- `UpdateHttpClient` использует `redirect::Policy::custom` (максимум 5 хопов; запрещён любой downgrade `https:// -> http://`; `http://` разрешён строго когда и исходный `server_url`, и целевой URL/hop — loopback без userinfo), без cookies и без `Authorization`; ту же проверку `validate_redirect_hop` применяет к **исходному разрешённому `download_url`** из манифеста до отправки запроса (чтобы `https://`-сервер не мог указать `http://127.0.0.1/...` без редиректа). Для loopback используется отдельный клиент с `.no_proxy()`, для удалённых хостов — клиент с системным прокси.
- Не-loopback `http://` `server_url` возвращает `ManifestFetchOutcome::SkippedInsecureHttp` (fail-open).
- Тело манифеста читается чанками с жёстким лимитом `256 KiB` ДО `serde_json::from_slice`.
- Скачивание артефакта шлёт `Accept-Encoding: identity`, таймаут 600 s, проверяет `Content-Length` до скачивания тела (если присутствует и `!= expected_size_bytes` → немедленная ошибка), потоково считает `Sha256`, обрывает при превышении `expected_size_bytes` или `256 MiB`, чистит `run-*` при ошибке или отмене.

- [ ] **Step 1: Добавить контракты в `traits.rs`, `ui_contract.rs` и `lib.rs`**
  - Добавить `UpdateInstaller`, `NoopUpdateInstaller` и core-типы в `crates/rudis-core/src/traits.rs`.
  - Добавить `UpdateOfferView`, `UpdateUiState`, поле `pub update: UpdateUiState` в `AppStateSnapshot` и 4 варианта `CoreCommand` в `crates/rudis-core/src/ui_contract.rs`.
  - В `crates/rudis-core/src/lib.rs` объявить `pub mod updater;`, `DEFAULT_SERVER_URL`, `current_app_version`, `current_target_platform` и реэкспортировать новые публичные типы.

- [ ] **Step 2: Написать падающие тесты в `crates/rudis-core/tests/updater_http.rs`**
  - 8 тестов против локального axum-сервера:
    1. `fetch_manifest_success_and_404_not_configured` — `200` парсит и валидирует `UpdateManifestDto`; `404` → `NotConfigured`.
    2. `fetch_manifest_skips_non_loopback_http_fail_open` — `http://example.com` не делает сетевой запрос и возвращает `SkippedInsecureHttp`.
    3. `fetch_manifest_rejects_oversize_body_over_256kib` — ответ > 256 KiB обрывается до парсинга.
    4. `redirect_policy_rejects_https_to_http_downgrade_userinfo_and_over_5_hops` — проверка `validate_redirect_hop` на downgrade `https -> http`, userinfo, чужую схему, запрет исходного `download_url = "http://127.0.0.1/..."` при не-loopback `https://` `server_url` и лимит 5 хопов (плюс реальный >5 redirect loop на axum).
    5. `download_artifact_streams_verifies_sha256_and_reports_progress` — скачивание в `run-<rand>/<file>`, проверка прогресса (включая 100%) и совпадения SHA-256.
    6. `download_artifact_rejects_content_length_mismatch_early` — неверный `Content-Length` отклоняется сразу.
    7. `download_artifact_rejects_bad_sha256_and_size_overflow_and_cleans_staging` — неверный хеш и превышение `expected_size_bytes` возвращают ошибку и удаляют временный `run-*` каталог.
    8. `download_artifact_cancels_via_watch_and_cleans_staging` — медленный стрим отменяется через `watch::Sender<bool>`, временный каталог удаляется.

- [ ] **Step 3: Реализовать `crates/rudis-core/src/updater.rs`**
  - Реализовать `UpdateHttpClient` и все функции строго по §5.3 спеки.

- [ ] **Step 4: Прогнать тесты `rudis-core` (`updater_http`) и закоммитить**
  - Run: `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo test -p rudis-core --test updater_http -- --test-threads=4`
  - Expected: все 8 тестов PASS (и `cargo check -p rudis-core --all-targets` без ошибок; при необходимости добавить временные заглушки для новых `CoreCommand` в `runtime.rs` чтобы дерево компилировалось).
  - Commit: `git add crates/rudis-core/ && git commit -m "feat(core): add update contracts and secure HTTPS update client"`

---

### Task 6: `rudis-core` `CoreWorker` lifecycle integration

**Files:**
- Create: `crates/rudis-core/src/runtime_update.rs` (вынесенная оркестрация обновлений `impl CoreWorker`, чтобы `runtime.rs` не рос сверх лимита 1500 строк), `crates/rudis-core/tests/updater_runtime.rs`
- Modify: `crates/rudis-core/src/runtime.rs` (карта: `.superpowers/auto-update/facts/runtime-map.md`, диапазоны `34-55`, `84-105`, `192-372`, `435-480`, `576-691`, `901-1010`), `crates/rudis-core/src/store.rs`, `crates/rudis-server/tests/e2e_core_server.rs` (строка `241`: добавить `..CoreRuntimeConfig::default()`), `crates/rudis-server/tests/e2e_rtc_call.rs` (строка `419`: добавить `..CoreRuntimeConfig::default()`)

**Interfaces:**
- Consumes: Task 5 (`UpdateHttpClient`, `UpdateInstaller`, `NoopUpdateInstaller`, `UpdateUiState`, `UpdateOfferView`, `CoreCommand::*`, `DEFAULT_SERVER_URL`, `current_app_version`, `current_target_platform`).
- Produces:
  - `CoreRuntimeConfig` с полями `pub default_server_url: Option<String>`, `pub current_version: AppVersion`, `pub target_platform: String`, `pub update_installer: Arc<dyn UpdateInstaller>` (`Default` задаёт `None` + `NoopUpdateInstaller`).
  - `CoreRuntimeConfig::for_desktop(installer: Arc<dyn UpdateInstaller>) -> Self` (`default_server_url: Some(DEFAULT_SERVER_URL.to_owned())`).
  - Полный жизненный цикл проверок, скачивания, отмены, retry, dismiss и `leave_call`/`force_reset` перед рестартом в `CoreWorker`.

Объём: результатов 2 · тестов 8 · вход ~34k · дифф ~750 строк
Агенты: implementer ds-low-agentic · reviewer ds-high — high: task review concurrency, select! cancellation & auth gating

**Review Focus:**
- Все блокирующие методы `UpdateInstaller` вызываются строго через `tokio::task::spawn_blocking`.
- Стартовая проверка при `StoredSession` (8 s) + `restore_stored_session`, а также pre-login проверка (5 s) обёрнуты в `tokio::select!` с `shutdown_rx`.
- При `Mandatory` с сохранённой сессией refresh-токен в `SecretStore` НЕ удаляется, а `state.server_url` выставляется в `stored.server_url` (для `RetryUpdate`); `checked_server_url` НЕ кэшируется при `Mandatory`, `MandatoryUnsupportedPlatform`, сетевой ошибке, таймауте или `5xx`.
- Без сохранённой сессии: `CoreRuntime::with_config` инициализирует `initial_state.server_url = default_server_url` (если задан), а `CoreWorker::run` запускает фоновые стартовую проверку манифеста **и** стартовый `ProbeServerInfo` для `default_server_url` (с отменой по `watch` + `check_generation` при ручном `ProbeServerInfo`/`Login`/`Register`/`GuestLogin` и `shutdown_rx`, чтобы устаревший ответ не перезаписал `server_info`/`auth_error`).
- Single-flight на скачивании (повторный `StartUpdateDownload`/`RetryUpdate` во время `Downloading`/`Verifying`/`Installing` игнорируется); `leave_call` + `force_reset` вызываются ПОСЛЕ успешного `prepare_update` и ДО `notify_restart_ready`; подавление рингтона при `Mandatory`/`Downloading`/`Verifying`/`Installing` реализовано через `RingtoneMutedNotificationSink<'a>(&'a dyn NotificationSink)` (передаваемый в `call_fsm` из `runtime.rs`) + `notifications.stop_ringtone()` при входе в эти состояния.
- Обработка `take_last_update_error()` (перевод в `Failed` с очисткой дублирующего `auth_error`/`status_banner` при найденном обновлении) работает одинаково для ветки с `StoredSession` и для фоновой проверки без сессии.
- Все существующие тесты `rudis-core` продолжают проходить без сетевых обращений благодаря `CoreRuntimeConfig::default()`.

- [ ] **Step 1: Написать падающие интеграционные тесты в `crates/rudis-core/tests/updater_runtime.rs`**
  - Собрать `MockUpdateInstaller` (реализует `UpdateInstaller`, фиксирует вызовы `check_install_target`, `prepare_update`, `notify_restart_ready`, `take_last_update_error`, `cleanup_stale_staging`) и свой локальный axum mock-сервер (внутри `updater_runtime.rs`, т.к. `spawn_runtime_mock` приватен в `sync_store_regressions.rs`).
  - 8 тестов:
    1. `stored_session_mandatory_blocks_auth_and_keeps_secret_optional_allows_login` — при `Mandatory` `auth_phase == LoggedOut`, `restoring_session == false`, секрет в `InMemorySecretStore` сохранён, `can_switch_server == false`; при `Optional` автологин проходит и `update` в `Available { mandatory: false }`.
    2. `startup_check_fail_open_probes_default_server_and_shutdown_cancels_promptly` — без сессии `initial_state.server_url` равен `default_server_url` и стартовый фоновый `ProbeServerInfo` подтягивает `server_info` (отменяясь при ручном `ProbeServerInfo`/`Login`); 404/503/таймаут не блокируют вход; при висящем манифесте `drop(CoreRuntime)` завершается быстро без зависания.
    3. `manual_login_cancels_startup_check_and_sets_can_switch_server_on_custom_server` — гонка: медленная стартовая проверка на сервере A vs ручной `Login` на сервер B (`check_generation` отбрасывает старый результат, `Mandatory` от B ставит `can_switch_server = true`, не кэшируется в `checked_server_url`).
    4. `download_verify_prepare_mutes_ringtone_stops_call_and_notifies_restart_ready` — полный цикл `StartUpdateDownload` → прогресс (приходящий `CallRinging` не запускает `start_ringtone` через `RingtoneMutedNotificationSink`) → `prepare_update` → `call_fsm` останавливает звонок/медиа → `ReadyToRestart` + `notify_restart_ready`.
    5. `readonly_install_target_selects_windows_installer_or_manual_action` — при `ReadOnlyRequiresElevation` с `installer_url` выбирает `CoreStagedArtifactKind::WindowsInstaller` и обновляет `size_bytes`/`download_host` в `UpdateOfferView`; без `installer_url` скачивает `.zip` и переходит в `ManualActionRequired { archive_path: Some(...) }`; при `Unsupported` сразу `ManualActionRequired { archive_path: None }` без скачивания.
    6. `cancel_download_returns_to_available_and_single_flight_ignores_duplicate_start` — отмена во время `Downloading` возвращает `Available { dismissed: false }`; повторный `StartUpdateDownload` во время загрузки игнорируется.
    7. `retry_update_handles_recovery_rollback_to_idle_and_mandatory_unsupported` — `RetryUpdate` после ошибки перепроверяет манифест: `404`/`UpToDate` → `Idle`, пропавший таргет при mandatory → `MandatoryUnsupported`, валидный манифест → перезапускает загрузку.
    8. `dismiss_update_rules_and_last_update_error_surface` — `DismissUpdate` скрывает optional из `Available`/`Failed`/`ManualActionRequired`, игнорируется на `mandatory && !can_switch_server`, сбрасывает в `Idle` + очищает `checked_server_url` при `mandatory && can_switch_server` (включая `MandatoryUnsupported`); `take_last_update_error` попадает в `auth_error` (или `status_banner`) и дедуплицируется.

- [ ] **Step 2: Интегрировать автообновление в `store.rs`, `runtime_update.rs`, `runtime.rs` и обновить `e2e_*` литералы**
  - Добавить `update: UpdateUiState` в `AppState` (`store.rs`) и маппинг в `snapshot()`.
  - Расширить `CoreRuntimeConfig` (`default()` и `for_desktop()`), инициализировать `initial_state.server_url = default_server_url` в `CoreRuntime::with_config` при отсутствии сессии.
  - Вынести оркестрацию обновлений (`impl CoreWorker` методы проверки, фонового стартового `ProbeServerInfo`, скачивания, `RetryUpdate`, `DismissUpdate`, `UpdateTaskEvent`, `RingtoneMutedNotificationSink`) в новый `crates/rudis-core/src/runtime_update.rs`, оставив в `runtime.rs` тонкую маршрутизацию.
  - Добавить `..CoreRuntimeConfig::default()` в явные литералы `CoreRuntimeConfig` в `crates/rudis-server/tests/e2e_core_server.rs:241` и `crates/rudis-server/tests/e2e_rtc_call.rs:419`.

- [ ] **Step 3: Прогнать все тесты `rudis-core`, проверить компиляцию тестов `rudis-server` и закоммитить**
  - Run: `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo test -p rudis-core -- --test-threads=4 && flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo check -p rudis-server --tests --features e2e-rtc`
  - Expected: все тесты `rudis-core` PASS и `rudis-server --tests --features e2e-rtc` компилируется без ошибок.
  - Commit: `git add crates/rudis-core/ crates/rudis-server/tests/e2e_core_server.rs crates/rudis-server/tests/e2e_rtc_call.rs && git commit -m "feat(core): integrate auto-update lifecycle into CoreWorker"`

---

### Task 7: `rudis-ui` `UpdateModal`, `UiApp` integration, and `AuthScreenState` default server

**Files:**
- Create: `crates/rudis-ui/src/update_modal.rs`, `crates/rudis-ui/tests/update_modal.rs`
- Modify: `crates/rudis-ui/src/lib.rs` (карта: `.superpowers/auto-update/facts/ui-lib-map.md`, диапазоны `8-16`, `195-229`, `330-420`, `436-485`, `713-817`), `crates/rudis-ui/src/auth_screen.rs` (карта: `.superpowers/auto-update/facts/auth-screen-map.md`, диапазоны `93-181`, `251-331`, `954-1032`), `crates/rudis-ui/tests/widgets_auth.rs`, `crates/rudis-desktop/src/main.rs` (строка `676`: 1-строчная заглушка `UiAction::RevealPath(_) => {}` до Task 8, чтобы workspace компилировался)

**Interfaces:**
- Consumes: Task 5 (`UpdateUiState`, `UpdateOfferView`, `CoreCommand::{StartUpdateDownload, CancelUpdateDownload, RetryUpdate, DismissUpdate}`, `DEFAULT_SERVER_URL`, `AppStateSnapshot.update`).
- Produces:
  - `UiAction::RevealPath(String)` в `crates/rudis-ui/src/lib.rs`.
  - `pub mod update_modal;` с `UpdateModalState` (`new()`, `is_visible(&UpdateUiState) -> bool`, `handle_event(&mut self, event: &UiInputEvent, state: &UpdateUiState, viewport: Viewport) -> Vec<UiAction>`, `render(&mut self, list: &mut DrawList, ts: &mut TextSystem, icons: &mut IconRasterizer, state: &UpdateUiState, viewport: Viewport)`, `desired_cursor(&self, state: &UpdateUiState, pointer: Option<(f32, f32)>) -> UiCursor`).
  - `AuthScreenState::user_edited_server_url: bool` + предзаполненный `DEFAULT_SERVER_URL`.

Объём: результатов 2 · тестов 7 · вход ~34k · дифф ~850 строк
Агенты: implementer ds-low-agentic · reviewer ds-low
Снимки: update-optional, update-mandatory, update-downloading, update-error, update-manual-action, 02-auth-login

**Review Focus:**
- В `UiApp::handle_event` строгий порядок: (1) `pointer_pos`, (2) `FocusChanged` (сброс PTT/Mute), (3) `handle_hotkey_key_up`, (4) `update_modal` (перехватывает все остальные события, пока видима), (5) ветка `auth_phase != Authenticated` → остальной UI.
- `UiApp::is_any_text_input_focused()` возвращает `false`, пока `update_modal` видима; в `UiApp::render` `update_modal` рисуется последним поверх всех экранов с затемнением `Color::hex(0x0B0C10).with_alpha(0.72)` и напрямую присваивает `self.desired_cursor`.
- Все координаты и baseline в `UpdateModal` округлены (`snap_dp`/`snap_rect`/`round()`), текст переносится через `Paragraph::new(Wrap::Words)`, блок `release_notes` ограничен по высоте с `push_clip` и прокруткой колесом мыши, `archive_path` усекается посередине (`.../updates/Rudis-...zip`), прогресс-бар без per-frame аллокаций.
- `AuthScreenState::new()` предзаполняет `server_url` значением `DEFAULT_SERVER_URL` и placeholder `"https://rudis.wexy-dev.ru"`; `sync_from_snapshot` обновляет `server_url` только если `!user_edited_server_url && !snapshot.server_url.trim().is_empty()`, а `user_edited_server_url` сбрасывается при `Authenticated -> LoggedOut`.

- [ ] **Step 1: Написать падающие тесты в `crates/rudis-ui/tests/update_modal.rs` и адаптировать `widgets_auth.rs`**
  - 7 тестов в `crates/rudis-ui/tests/update_modal.rs`:
    1. `optional_modal_handles_update_later_esc_and_backdrop` — клик «Обновить» → `Core(StartUpdateDownload)`, «Позже» / `Esc` / клик по фону → `Core(DismissUpdate)`.
    2. `mandatory_modal_blocks_esc_backdrop_and_exposes_quit_and_switch_server` — `Esc` и клик по фону ничего не шлют; «Обновить сейчас» → `StartUpdateDownload`; «Выйти» → `UiAction::Quit`; при `can_switch_server == true` кнопка «Сменить сервер» → `DismissUpdate`.
    3. `ui_app_preserves_focus_and_keyup_before_modal_and_blocks_underlying_input` — при открытой модалке `FocusChanged` и `KeyUp` обрабатываются до модалки, клики/клавиши не доходят до подложки, `is_any_text_input_focused() == false`, `desired_cursor` берётся из модалки.
    4. `downloading_cancels_and_verifying_installing_blocks_actions` — «Отмена» в `Downloading` → `CancelUpdateDownload`; в `Verifying`/`Installing`/`ReadyToRestart` клики и `Esc` не производят действий.
    5. `failed_and_manual_action_and_mandatory_unsupported_actions_and_path_truncation` — «Повторить» → `RetryUpdate`; «Открыть папку» → `UiAction::RevealPath(path)`; серединное усечение длинного пути без пробелов работает корректно.
    6. `auth_screen_prefills_default_server_and_tracks_user_edited_flag` — `AuthScreenState::new()` содержит `DEFAULT_SERVER_URL`; ручное редактирование ставит `user_edited_server_url = true` и не перезаписывается снапшотом; переход `Authenticated -> LoggedOut` сбрасывает флаг и подхватывает `snapshot.server_url`.
    7. `release_notes_wheel_scroll_clamps_bounds` — колесо мыши скроллит длинный `release_notes` в пределах `[0, max_scroll]` без выхода за границы.
  - В `crates/rudis-ui/tests/widgets_auth.rs`: обновить тесты `auth_server_info_hides_invite_when_not_required` (`:290`) и `auth_displays_error_and_keyring_warning` (`:332` — явно очистить `server_url` перед проверкой ошибки пустого URL, поскольку теперь `server_url` предзаполнен `DEFAULT_SERVER_URL`).

- [ ] **Step 2: Реализовать `crates/rudis-ui/src/update_modal.rs`**
  - По образцу `confirm_modal.rs` (`Paragraph::new(Wrap::Words)`, `list.push_clip(...)`) и `settings_modal.rs` (`draw_card_with_fill`, `ButtonStyle::{Primary,Secondary,Danger}`, `snap_dp`/`snap_rect`) реализовать все 6 состояний из §7.2 спеки.

- [ ] **Step 3: Интегрировать в `crates/rudis-ui/src/lib.rs`, `crates/rudis-ui/src/auth_screen.rs` и добавить заглушку в `rudis-desktop/src/main.rs`**
  - Добавить `pub mod update_modal;`, `UiAction::RevealPath(String)`, поле `update_modal: UpdateModalState` в `UiApp`, порядок событий в `handle_event`, проверку в `is_any_text_input_focused`, отрисовку и `desired_cursor` в `render`.
  - В `AuthScreenState::sync_from_snapshot` (`auth_screen.rs:157-170`): вычислять `returned_from_authenticated` и сбрасывать `self.user_edited_server_url = false` **ДО** проверки `if !self.user_edited_server_url && !snapshot.server_url.trim().is_empty()`, чтобы в кадре разлогина `server_url` сразу обновился из снапшота.
  - В `crates/rudis-desktop/src/main.rs:676` добавить 1-строчную заглушку `UiAction::RevealPath(_) => {}` до Task 8.

- [ ] **Step 4: Прогнать тесты `rudis-ui`, проверить `rudis-desktop` и закоммитить**
  - Run: `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo test -p rudis-ui -- --test-threads=4 && flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo check -p rudis-desktop --no-default-features`
  - Expected: все тесты `rudis-ui` PASS и `rudis-desktop --no-default-features` компилируется.
  - Commit: `git add crates/rudis-ui/ crates/rudis-desktop/src/main.rs && git commit -m "feat(ui): add UpdateModal and prefilled default server URL"`

---

### Task 8: `rudis-desktop` CLI hooks, `PlatformUpdateInstaller`, `run_desktop_session` drop-scope, and close/tray guards

**Files:**
- Create: `crates/rudis-desktop/src/update_bridge.rs`
- Modify: `crates/rudis-desktop/src/main.rs` (карта: `.superpowers/auto-update/facts/desktop-main-map.md`, диапазоны `47-95`, `526-646`, `674-707`, `783-818`, `926-1015`, `1243-1304`), `crates/rudis-desktop/src/main_tests.rs` (обновить тесты `parse_cli_args:6` и `decide_close_action:112`), `crates/rudis-desktop/src/platform_bridges.rs`

**Interfaces:**
- Consumes: Task 4 (`rudis_platform::updater::*`), Task 6 (`CoreRuntimeConfig::for_desktop`, `UpdateInstaller`), Task 7 (`UiAction::RevealPath`, `UpdateUiState`).
- Produces:
  - `DesktopUserEvent::RestartForUpdate(rudis_platform::updater::PreparedUpdate)` в `crates/rudis-desktop/src/platform_bridges.rs`.
  - `PlatformUpdateInstaller` в `crates/rudis-desktop/src/update_bridge.rs`.
  - `DesktopLaunchMode` (`RunGui(DesktopConfig)`, `ApplyUpdate { source_dir, target_dir, wait_stdin, relaunch }`, `ApplyInstaller { installer, target_dir, wait_stdin, relaunch }`) + опциональный `cleanup_update_dir: Option<PathBuf>` в `DesktopConfig`.
  - `run_desktop_session(...) -> Result<Option<PreparedUpdate>, ExitCode>` в `crates/rudis-desktop/src/main.rs`.

Объём: результатов 2 · тестов 5 · вход ~26k · дифф ~450 строк
Агенты: implementer ds-low-agentic · reviewer ds-high — high: task review drop-scope lifecycle & CLI dispatch safety
Снимки: нет

**Review Focus:**
- В `main()` порядок строго: `configure_allocator` → rustls provider → `RUDIS_APP_ROOT` → `init_tracing` → разбор CLI-флагов (`--apply-update` / `--apply-installer` выполняются и выходят ДО `initialize_gui_application()` и `EventLoop::build()`; `--cleanup-update <path>` запускает фоновый поток уборки и продолжает обычный запуск GUI).
- Все GUI/Core/Tray/Signal ресурсы (`event_loop`, `_signal_guard`, `core`, `tray`, `app`) создаются и дропаются внутри `run_desktop_session(...)` ДО вызова `rudis_platform::updater::finalize_and_restart(prepared)` в `main()`.
- Во время `UpdateUiState::Verifying | Installing` `WindowEvent::CloseRequested` и `TrayCommand::Quit` игнорируются; при `Mandatory` в `AuthPhase::LoggedOut` `CloseRequested` вызывает `event_loop.exit()` без сворачивания в трей; `DesktopUserEvent::RestartForUpdate(prepared)` сохраняет `pending_update` и вызывает `event_loop.exit()`.
- `UiAction::RevealPath(path)` обрабатывается через `self.spawn_reveal_path(path)` на фоновом потоке (по образцу `spawn_open_url` в `main.rs:774-781`), передавая `self.requests_log.sink().clone()` в `rudis_platform::reveal_path(&sink, Path::new(&path))` — без блокирующих syscalls на UI-треде и без `Command::spawn` в `rudis-desktop`.
- `DesktopLaunchMode`, `parse_cli_args`, `decide_close_action` и `should_ignore_tray_quit` вынесены в `crates/rudis-desktop/src/update_bridge.rs`, чтобы `main.rs` оставался `< 1500` строк.

- [ ] **Step 1: Написать падающие юнит-тесты в `crates/rudis-desktop/src/main_tests.rs` и `update_bridge.rs`**
  - 5 тестов:
    1. `parse_cli_args_apply_update_and_apply_installer_modes` — парсинг `--apply-update --wait-stdin --source-dir ... --target-dir ... --relaunch` и `--apply-installer --wait-stdin --installer ... --target-dir ... --relaunch`.
    2. `parse_cli_args_cleanup_update_and_smoke_exit_ms` — парсинг `--cleanup-update <path>` (в т.ч. совместно с `--smoke-exit-ms`) и отклонение неполных/неизвестных флагов.
    3. `close_policy_blocks_during_verifying_and_installing` — `decide_close_action(minimize_to_tray, tray_available, auth_phase, &update_state)` возвращает `CloseAction::Ignore`, а `should_ignore_tray_quit(&update_state)` возвращает `true` для `Verifying` и `Installing` (и `false` для всех остальных состояний, чтобы `TrayCommand::Quit` всегда выходил вне установки).
    4. `close_policy_exits_without_tray_on_mandatory_logged_out_and_respects_minimize_to_tray` — при `LoggedOut` + `Mandatory` возвращает `CloseAction::Exit` даже при `minimize_to_tray = true && tray_available = true`; при `Authenticated` + `Optional` уважает `minimize_to_tray && tray_available` (сохраняя смысл существующего теста `main_tests.rs:111`).
    5. `platform_update_installer_converts_types_and_forwards_restart_event` — проверка конвертации `CoreStagedArtifactKind` / `CoreUpdateTargetAccess` / `CorePreparedUpdate` (через `downcast_ref::<PreparedUpdate>().cloned()`).

- [ ] **Step 2: Реализовать `crates/rudis-desktop/src/update_bridge.rs` и расширить `platform_bridges.rs`**
  - Добавить `DesktopUserEvent::RestartForUpdate(rudis_platform::updater::PreparedUpdate)`.
  - Реализовать `PlatformUpdateInstaller` (реализует `rudis_core::UpdateInstaller`, оборачивает `PreparedUpdate` в `CorePreparedUpdate` и отправляет `DesktopUserEvent::RestartForUpdate` через `EventLoopProxy`).
  - Вынести `DesktopLaunchMode`, `parse_cli_args`, `decide_close_action(minimize_to_tray, tray_available, auth_phase, update_state)` и `should_ignore_tray_quit(update_state)` в `update_bridge.rs`.
  - В `RudisDesktopApp` (`main.rs`) добавить `spawn_reveal_path(&self, path: String)` по образцу `spawn_open_url` (`main.rs:774-781`), вызывающий `rudis_platform::reveal_path(&sink, Path::new(&path))` на фоновом потоке, и вызвать его из `process_ui_actions` на `UiAction::RevealPath(path)`.

- [ ] **Step 3: Рефакторить `crates/rudis-desktop/src/main.rs` в `run_desktop_session` и подключить CLI/close guards**
  - Вынести создание и запуск `event_loop`, `_signal_guard`, `core` (`CoreRuntime::with_config(..., CoreRuntimeConfig::for_desktop(...))`), `app` в `run_desktop_session(...) -> Result<Option<PreparedUpdate>, ExitCode>`.
  - В `main()` после возврата `Ok(Some(prepared))` вызвать `rudis_platform::updater::finalize_and_restart(prepared)`.
  - Подключить `UiAction::RevealPath`, `DesktopUserEvent::RestartForUpdate`, `decide_close_action` в `CloseRequested` и `TrayCommand::Quit`.

- [ ] **Step 4: Прогнать `cargo test -p rudis-desktop --no-default-features` и закоммитить**
  - Run: `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo test -p rudis-desktop --no-default-features -- --test-threads=4`
  - Expected: все тесты `rudis-desktop` PASS.
  - Commit: `git add crates/rudis-desktop/ && git commit -m "feat(desktop): wire auto-update CLI hooks, installer bridge, and drop-scope restart"`

---

### Task 9: `rudis-headless` `UPDATE_SCENES`, layout audit on both viewports, and PNG export

**Files:**
- Create: `crates/rudis-headless/src/update_scenes.rs` (5 фабрик сцен + `SceneFactory` + `UPDATE_SCENES`, чтобы `lib.rs` оставался `< 1500` строк)
- Modify: `crates/rudis-headless/src/lib.rs` (карта: `.superpowers/auto-update/facts/headless-lib-map.md`, диапазоны `184-270`, `963-1011`), `crates/rudis-headless/src/main.rs`, `crates/rudis-headless/src/layout_audit.rs` (карта: `.superpowers/auto-update/facts/layout-audit-map.md`, диапазоны `607-720`, `1020-1070`)

**Interfaces:**
- Consumes: Task 7 (`UpdateUiState`, `UpdateOfferView`, `UiApp`, `AuthScreenState` с `DEFAULT_SERVER_URL`).
- Produces:
  - В `crates/rudis-headless/src/update_scenes.rs` (с `pub use` из `lib.rs`): `pub type SceneFactory = fn() -> UiApp;`, 5 фабрик (`scene_update_optional`, `scene_update_mandatory`, `scene_update_downloading`, `scene_update_error`, `scene_update_manual_action`) и `pub const UPDATE_SCENES: &[(&str, SceneFactory)]` (5 записей), не изменяя `STAGE1_SCENES.len() == 12`.
  - Обновлённая `scene_auth_login()` (`lib.rs:212,224`) с `rudis_core::DEFAULT_SERVER_URL` (`https://rudis.wexy-dev.ru`).
  - Регистрация всех 5 сцен в `NAMED_SCENES`, `build_named_scene` и `run_all_screen_audits()` (на `1280x720@1.0` и `2560x1440@1.333`).
  - CLI-флаг `--dump-update-scenes <dir>` в `rudis-headless/src/main.rs` для выгрузки 6 PNG (`5 UPDATE_SCENES + 02-auth-login`) на `2560x1440 @ 1.333` (взаимоисключающий с `--scene` и `--dump-stage1-scenes`, сбрасывается в `--smoke`).

Объём: результатов 2 · тестов 3 · вход ~26k · дифф ~350 строк
Агенты: implementer ds-low-agentic · reviewer ds-low
Снимки: update-optional, update-mandatory, update-downloading, update-error, update-manual-action, 02-auth-login (2560x1440 @ 1.333)

**Review Focus:**
- `STAGE1_SCENES.len() == 12` остаётся нетронутым; тест `cli_args_parse_defaults_and_flags` проходит (и покрывает `--dump-update-scenes`).
- `scene_auth_login()` показывает `https://rudis.wexy-dev.ru`, а не старый `chat.wexy-dev.ru`.
- Все 5 сцен + `02-auth-login` проходят `layout_audit_all_screens_no_text_overflow` с `0` нарушениями на обоих вьюпортах (`1280x720 @ 1.0` и `2560x1440 @ 1.333`), включая длинный `release_notes` и длинный `archive_path` без пробелов.
- Рендер `rudis-headless` всегда запускается с `LIBGL_ALWAYS_SOFTWARE=1`.

- [ ] **Step 1: Создать `crates/rudis-headless/src/update_scenes.rs`, обновить `lib.rs` и `main.rs`**
  - В `update_scenes.rs` реализовать `scene_update_optional` (поверх `scene_chat_filled`, длинный многострочный `release_notes`), `scene_update_mandatory` (поверх `scene_auth_login`), `scene_update_downloading` (45%, кнопка «Отмена»), `scene_update_error` (ошибка SHA-256 + «Повторить» / «Выйти»), `scene_update_manual_action` (длинный путь `/home/user/.cache/Rudis/updates/run-9f8e7d6c5b4a/Rudis-0.2.0-linux-x86_64.zip` без пробелов + «Открыть папку») и `pub const UPDATE_SCENES: &[(&str, SceneFactory)]`. Состояние модалки в сценах задаётся через `snapshot.update` (`app.apply_snapshot(...)`).
  - В `crates/rudis-headless/src/lib.rs`: подключить `pub mod update_scenes;` + `pub use`, обновить `scene_auth_login()` (`:212,224`) на `rudis_core::DEFAULT_SERVER_URL`, зарегистрировать 5 сцен в `NAMED_SCENES` и `build_named_scene`.
  - В `crates/rudis-headless/src/main.rs`: подключить `--dump-update-scenes <dir>` (выгружает `5 UPDATE_SCENES + 02-auth-login` при `2560x1440 @ 1.333`, взаимоисключающий с `--scene` и `--dump-stage1-scenes`, сбрасывается в `--smoke`) и расширить `cli_args_parse_defaults_and_flags`.

- [ ] **Step 2: Добавить все 5 сцен в `run_all_screen_audits()` (`crates/rudis-headless/src/layout_audit.rs`)**
  - Убедиться, что аудит прогоняет все 5 сцен на `2560x1440 @ 1.333` и `1280x720 @ 1.0` без единого `AuditViolation`.

- [ ] **Step 3: Прогнать тесты `rudis-headless` (с `LIBGL_ALWAYS_SOFTWARE=1`), снять PNG и закоммитить**
  - Run: `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env LIBGL_ALWAYS_SOFTWARE=1 CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo test -p rudis-headless -- --test-threads=4`
  - Expected: все тесты `rudis-headless`, включая `layout_audit_all_screens_no_text_overflow`, PASS.
  - Commit: `git add crates/rudis-headless/ && git commit -m "feat(headless): add UPDATE_SCENES and layout audit coverage"`

---

### Task 10: Packaging scripts (`build_windows.py`, `build_linux.py`, `build_macos.py`)

**Files:**
- Modify: `scripts/build_windows.py` (карта: `.superpowers/auto-update/facts/build-windows-map.md`, диапазоны `208-282`, `728-827`, `857-1005`), `scripts/build_macos.py`
- Create: `scripts/build_linux.py`

**Interfaces:**
- Consumes: `scripts/build_common.py`, `[workspace.package] version` из `Cargo.toml`.
- Produces:
  - `scripts/build_windows.py`: обновлённый `.iss` (`DefaultDirName={autopf}\Rudis`, `PrivilegesRequiredOverridesAllowed=dialog commandline`, `Root: HKA`), `os.chmod(..., 0o644)` на portable `.zip` (на POSIX), обновлённый `--self-test`.
  - `scripts/build_linux.py`: упаковка `rudis-desktop` + `rudis-media-worker` в `dist/linux/Rudis-{version}-linux-x86_64.zip` с корневой папкой `Rudis-{version}-linux-x86_64/`, правами `0o755` в zip `external_attr`, `os.chmod(..., 0o644)` на архив, `--self-test`.
  - `scripts/build_macos.py`: `create_update_zip(...)` после `sign_bundle` и `notarize`/`stapler staple` → `dist/macos/Rudis-{version}-{architecture_label}.zip` с `Rudis.app/` без `__MACOSX/` (`ditto -c -k --keepParent --norsrc` на macOS, Python `zipfile` с `0o755` в `--self-test`), `os.chmod(..., 0o644)`, маппинг `MACOS_MANIFEST_TARGET_MAP` (`aarch64-apple-darwin -> macos-aarch64`, `x86_64-apple-darwin -> macos-x86_64`, `universal2 -> macos-universal`), обновлённый `--self-test`.

Объём: результатов 3 · тестов 3 · вход ~22k · дифф ~550 строк
Агенты: implementer ds-low-agentic · reviewer ds-low
Снимки: нет

**Review Focus:**
- В `build_windows.py` НЕ добавляются `[Code]` или `[Run] postinstall` хуки (перезапуск делает `--apply-installer`).
- В `build_macos.py` update `.zip` собирается строго ПОСЛЕ `sign_bundle` и `notarize`/`stapler staple` и НЕ содержит `__MACOSX/`.
- На POSIX все создаваемые архивы получают `0o644` (читаемость для `USER rudis` uid `10001` в Docker).

- [ ] **Step 1: Обновить `scripts/build_windows.py` и его `--self-test`**
  - Поправить `inno_setup_script`: `DefaultDirName={autopf}\Rudis`, сохранить `PrivilegesRequired=lowest`, добавить `PrivilegesRequiredOverridesAllowed=dialog commandline`, заменить `Root: HKCU` на `Root: HKA`.
  - Добавить `os.chmod(archive_path, 0o644)` в `zip_portable` (если `os.name == "posix"`).
  - Обновить `self_test()` (включая проверки в `:877`) для новых директив `.iss` и прав `0o644`.

- [ ] **Step 2: Создать `scripts/build_linux.py` с `--self-test`**
  - По образцу `build_windows.py` и `build_common.py` реализовать упаковку `rudis-desktop` и `rudis-media-worker` в `dist/linux/Rudis-{version}-linux-x86_64.zip` с папкой `Rudis-{version}-linux-x86_64/`, правами `0o755` в `ZipInfo.external_attr`, `os.chmod(..., 0o644)` и `--self-test` (проверяет структуру zip, `0o755` внутри и `0o644` снаружи).

- [ ] **Step 3: Обновить `scripts/build_macos.py` и его `--self-test`**
  - Добавить `MACOS_MANIFEST_TARGET_MAP`, поле `update_zip` в `BundleArtifacts` (`:58-61`) и `create_update_zip` в `package_bundle` после `sign_bundle` и `notarize` (включая `stapler staple`), без `__MACOSX/`, с `os.chmod(..., 0o644)`.
  - Добавить в `self_test()` проверку создания update `.zip`, отсутствия `__MACOSX/`, `0o755` на бинарях, `0o644` на архиве и маппинга архитектур.

- [ ] **Step 4: Прогнать все 3 `--self-test` и закоммитить**
  - Run: `python3 scripts/build_windows.py --self-test && python3 scripts/build_linux.py --self-test && python3 scripts/build_macos.py --self-test`
  - Expected: все 3 скрипта завершаются с кодом `0`.
  - Commit: `git add scripts/build_windows.py scripts/build_linux.py scripts/build_macos.py && git commit -m "feat(scripts): update Windows/macOS packaging and add Linux packager"`

---

### Task 11: Release manifest generator script (`scripts/build_manifest.py`)

**Files:**
- Create: `scripts/build_manifest.py`

**Interfaces:**
- Consumes: формат `UpdateManifestDto` и инварианты валидации из §3.3–3.4 спеки.
- Produces: CLI `scripts/build_manifest.py` (`--version`, `--min-supported-version`, `--release-notes`, `--release-notes-file`, `--base-url`, `--target <key>=<zip_path>`, `--windows-installer <key>=<exe_path>`, `--output <path>`, `--self-test`).

Объём: результатов 1 · тестов 6 · вход ~12k · дифф ~350 строк
Агенты: implementer ds-low-agentic · reviewer ds-low
Снимки: нет

**Review Focus:**
- Полное совпадение всех правил валидации с `rudis-proto` §3.4 (`AppVersion`, `min_supported_version <= version`, `release_notes` нормализация `\r\n`/`\r` → `\n` и лимит 4096 байт + запрет control chars, допустимые ключи `targets`, `<valid_filename>`, `.exe` для `--windows-installer`, отсутствие коллизий локальных имён с разными `(sha256, size_bytes)`).
- Атомарная запись: временный файл в той же директории → `os.chmod(tmp_path, 0o644)` ДО `os.replace(tmp_path, output_path)`.
- Эталон JSON-выхода совпадает с §3.3 спеки (и парсится `UpdateManifestDto`).

- [ ] **Step 1: Реализовать `scripts/build_manifest.py` с `--self-test`**
  - Реализовать парсинг CLI, расчёт lowercase SHA-256 и `size_bytes`, валидацию всех инвариантов §3.4, нормализацию `release_notes`, запись через sibling temp file + `os.chmod(tmp_path, 0o644)` + `os.replace`.
  - В `--self-test` покрыть 6 проверок: (1) генерация валидного манифеста с linux/windows+installer/macos таргетами; (2) права `0o644` на выходном файле; (3) нормализация `\r\n`/`\r` → `\n` и отклонение control-символов / `> 4096` байт; (4) отклонение `min_supported_version > version` и неверной версии; (5) отклонение не-`.exe` для `--windows-installer` и невалидного имени файла / `manifest.json`; (6) отклонение коллизии локального имени с разными файлами.

- [ ] **Step 2: Прогнать `--self-test` и закоммитить**
  - Run: `python3 scripts/build_manifest.py --self-test`
  - Expected: exit code `0`, все 6 проверок PASS.
  - Commit: `git add scripts/build_manifest.py && git commit -m "feat(scripts): add release manifest generator with validation and 0644 atomic write"`

---

## Final Verification Gate (after all Tasks 1–11)

1. `make fmt-check` (при необходимости `make -f /home/reyan/projects/rudis/Makefile fmt DIR=/home/reyan/projects/rudis/.worktrees/auto-update`).
2. `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3 env LIBGL_ALWAYS_SOFTWARE=1 CARGO_TARGET_DIR=/home/reyan/projects/rudis/target CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=line-tables-only CARGO_PROFILE_TEST_DEBUG=line-tables-only RUSTFLAGS="-C link-arg=-fuse-ld=mold" cargo check --workspace --all-targets`.
3. `... cargo clippy --workspace --all-targets`.
4. `... cargo test --workspace -- --test-threads=4`.
5. Если `DATABASE_URL` доступен: `make test-server-db`.
6. Выгрузка 6 PNG (`update-optional`, `update-mandatory`, `update-downloading`, `update-error`, `update-manual-action`, `02-auth-login`) при `2560x1440` scale `1.333` через `rudis-headless` в `/tmp/rudis-auto-update-ui/` и визуальная проверка каждого PNG глазами через `read_file`.
7. Финальное перекрёстное ревью всей ветки (`ds-high` + `final-reviewer` при доступности) и закрытие всех `[ ]` в `Goal-Anchor`.
