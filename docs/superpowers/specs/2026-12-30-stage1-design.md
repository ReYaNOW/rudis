# Rudis — спецификация Этапа 1 (сервер, LiveKit и десктоп-клиент)

**Статус:** готова к утверждению (Design Gate; `rev2`, `APPROVE` `ds-high` круг 3, учтены 2 круга `consultant`)
**Дата:** 2026-12-30
**Охват:** домашний Rust-сервер (`rudis-server`) + PostgreSQL + автономный LiveKit (`homesrv` Incus/Docker + HAProxy SNI) + нативный десктоп-клиент Windows/Linux/macOS (`rudis-core`, `rudis-ui`, `rudis-rtc`, `rudis-desktop`, `rudis-headless`, расширения `rudis-gl`/`rudis-draw`/`rudis-text`/`rudis-media`/`rudis-platform`) + упаковка macOS/Windows + GitHub Actions CI + правила параллельной разработки в `AGENTS.md`/`CLAUDE.md`. Всё, кроме демонстрации экрана (Этап 2) и Android-приложения (Этап 3, при этом `rudis-proto` и `rudis-core` не зависят от десктопных крейтов и напрямую переиспользуются в Android).

---

## 1. Принятые решения

| # | Вопрос | Решение |
|---|---|---|
| Q0 | Приоритет параллелизма и скорости разработки | Максимальный параллелизм по сабагентам и минимум полных сборок/прогонов workspace; архитектура строится вокруг замороженного слоя контрактов и изоляции тяжёлого WebRTC; дисциплина узких сборок фиксируется в `AGENTS.md`/`CLAUDE.md`. |
| Q1 | Охват спеки Этапа 1 (одна спека или деление на 1A/1B) | Одна спека на весь Этап 1 с нарезкой на 4 независимых параллельных крейт-трека и ранней пробой LiveKit в начале плана. |
| Q2 | Сеть домашнего сервера | Настраиваемый HTTPS/WSS URL сервера в клиенте; шаблон деплоя под `homesrv`: новый Incus-контейнер (`10.10.10.16`) с Docker Compose (`openresty` + `rudis-server` + `postgres` + `livekit`), хостовый HAProxy маршрутизирует TCP `80`/`443` по SNI. |
| Q3 | Аккаунты, вход и мультиустройство | Два режима входа: (1) обычный `username + password` (Argon2id), (2) быстрый временный вход «чисто по нику»; в обоих режимах сессия сохраняется в системном хранилище секретов и переживает перезапуск; поддерживается мультиустройство и конвертация гостя в постоянный аккаунт. |
| Q4 | Объём текстового чата и вложений | DM и групповые чаты (создание, участники, название), текст, редактирование и удаление своих сообщений, ответы (reply), реакции, базовый серверный поиск по чату с переходом к сообщению, кликабельные `http`/`https`-ссылки и базовое форматирование (`**`, `` ` ``, блоки кода), картинки с превью и файлы до 100 МБ, непрочитанные, системные и звуковые уведомления, онлайн-статус (presence), пагинация истории. Отложены: E2EE (достаточно TLS в транзите и прав на сервере), превью ссылок (unfurl), треды. |
| Q5 | UX звонков (голос и вебкам) | В DM — вызов со звонком (ringing, принять/отклонить/отмена/таймаут 45 с); в группах — подключаемая комната (баннер «идёт звонок, N участников» + «Присоединиться» + опциональный вызов участников). В обоих режимах: mute, deafen, локальная громкость каждого собеседника (0–200%), выбор микрофона/вывода/камеры, адаптивная сетка вебкамер. |
| Q6 | База данных на сервере | PostgreSQL 17 (контейнер в Docker Compose внутри Incus-контейнера `rudis`), миграции и драйвер `sqlx 0.8.6`. |
| Q7 | Проверка Windows/macOS и ранняя проба LiveKit | Первым шагом плана — короткая ранняя проба `livekit 0.15.0` Rust SDK (сборка, линковка, idle/post-call RSS, аудио/громкость/VAD, камера, кодеки); кроссплатформенная проверка Win/macOS — через GitHub Actions CI-матрицу. |
| Q8 | Защита временного входа по нику | Обязательный инвайт-код (статический многоразовый код + опциональные одноразовые коды, управляемые админом) для регистрации и первого временного входа; флаг конфига/БД позволяет отключать инвайт для закрытой локалки/тестов; rate-limit на auth/ws-ticket/attachments. |
| Q9 | Сжатие фото и хранение вложений | Отправка картинки (PNG/JPEG/WebP/JXL) сжимается на сервере в WebP (чистый Rust `image-webp >= 0.2.5`, lossy q=82, длинная сторона ≤ 2560 px, EXIF auto-orient и очистка EXIF + ThumbHash; для изображений с альфа-каналом — проверенный fallback на lossless WebP, если lossy VP8 не поддерживает альфу); отправка «как файл» хранит оригинал байт-в-байт до 100 МБ. Хранение на диске в Docker-volume, отдача строго авторизованным участникам чата. |
| Q10 | Системный трей и фоновая работа | Базовый системный трей в Этапе 1 (`tray-icon 0.29`, Linux через `ksni`/D-Bus без GTK3): сворачивание в трей по крестику (настройка), меню «Открыть / Выйти», штатная деградация при отсутствии трея в окружении. |
| Q11 | VAD и Push-to-Talk | Активация по голосу (VAD) с ползунком порога и шумоподавлением обязательна и включена по умолчанию; в Этапе 1 также доступен PTT в фокусе окна и горячая клавиша Mute; глобальный PTT поверх игр вынесен в Этап 2. |
| Q12 | Эмодзи в сообщениях и реакциях | Подключается рендер эмодзи через `rudis-text::EmojiRaster` (встроенные детерминированные спрайты базового набора пикера + системный цветной шрифт через `swash`) и компактный пикер (~64 базовых эмодзи), а также fallback-шрифт для кириллицы/символов. |
| Q13 | Размещение UDP-медиа LiveKit | Всё на домашнем `homesrv` в Incus-контейнере `rudis` (`10.10.10.16`): Docker `network_mode: host`, проброс `7882/udp` (single-port mux) и `7881/tcp` с домашнего роутера (`<PUBLIC_STATIC_IP>`) через DNAT в Incus, резервный TURN/TLS на порту `443` через хостовый HAProxy SNI → `5349 send-proxy-v2`. |
| Q14 | Админка | Компактная вкладка «Админ» внутри настроек нативного приложения (видна только при `is_admin == true`) + CLI-команда `rudis-server admin ...` для первичного бутстрапа первого админа. Без отдельной веб-морды. |
| Q15 | Архитектурный подход (O1 vs O2 vs O3) | Выбран **O1**: 5 новых крейтов в одном workspace вокруг замороженного контракта + ленивый in-process LiveKit в `rudis-rtc` (с запасным планом O2 `rudis-media-worker` через `ManagedChild` + shared-memory видео IPC, только если ранняя проба покажет невозврат RSS после звонка). |
| Q16 | Визуальный макет и стиль UI | Утверждены 3 референс-макета в `docs/superpowers/specs/mockups/` (`01-main-chat-call.png`, `02-auth-login.png`, `03-settings-admin.png`): монохромные векторные stroke-иконки набора `rriter` (`24×24`, контур `1.6px`), без эмодзи в хроме UI (эмодзи только в тексте/реакциях), спокойные плоские кнопки без неоновых обводок и градиентов, нейтральные бордеры у карточек/полей/модалок. Макеты служат ориентиром по композиции, зонам и стилю **без пикселевымерятельства**. |

---

## 2. Жёсткие требования и бюджеты (инварианты)

Все 4 требования из `docs/superpowers/specs/stage1-brief.md` и `AGENTS.md` являются обязательными критериями приёмки:

1. **Минимальная задержка аудио:** тракт аудио без лишних копий/перекодирований, без блокировок UI-потока; mouth-to-ear p95 на локальной сети измеряется в ранней пробе и не деградирует при интеграции.
2. **Минимальный расход ресурсов:**
   - В простое (до входа в звонок): медиа-движок (`LkRuntime`, `PlatformAudio`, захват камеры) **не инициализируется**, idle CPU ~0% (event loop в `ControlFlow::Wait` при отсутствии активного видео/мигания курсора/таймера, без фонового поллинга), целевой idle RSS release-бинаря контролируется `scripts/measure_rss.py` (с изолированным `RUDIS_APP_ROOT`; базовый бюджет Этапа 1: **≤ 80 МиБ** на Linux без активного звонка; после выхода из серии звонков и `trim_allocator()` + сжатия буферов `DrawList` RSS возвращается в пределы **idle + 25 МиБ** в течение 30 секунд).
   - В звонке: аппаратное кодирование/декодирование видео используется там, где подтверждено платформой (macOS VideoToolbox, Linux NVENC/NVDEC и VA-API H.264 encode), с обязательным автоматическим программным fallback без крашей (включая Windows и Linux VA-API decode).
   - Бюджет UI: 240 FPS (`4.17 ms` p99 на кадр), интерактивное действие (клик, переключение чата, ввод символа, скролл) `≤ 70 ms` input-to-frame; ноль дискового/сетевого I/O и блокирующих вызовов на UI-потоке; обновление видеотекстур в `rudis-gl` выполняется через `glTexSubImage2D` без `glGetError()` на горячем пути.
3. **100% нативные сборки:** Windows, Linux, macOS (без Electron/WebView/браузера); общий чистый Rust-слой `rudis-proto` + `rudis-core` **без зависимости от `rudis-platform`, `winit`, `glow` и `livekit`** для прямого переиспользования в Android (Этап 3). MSRV workspace для Этапа 1 фиксируется `>= 1.92` (`tray-icon 0.29.0`).
4. **Устойчивость на плохих сетях:** LiveKit (`libwebrtc` NetEQ, Opus FEC/DTX, AEC3/NS/AGC, GCC, симулькаст/адаптивный битрейт, ICE/TCP `7881` + TURN/TLS `443`), экспоненциальный reconnect WebSocket с джиттером и MVCC-безопасной догрузкой пропущенных событий по чатам, grace-окно 30 с при ротации refresh-токена (чтобы обрыв сети не уничтожал гостевые сессии), идемпотентная повторная отправка сообщений по `client_msg_id`.

---

## 3. Архитектура крейтов и стратегия максимального параллелизма

### 3.1. Граф крейтов (один Cargo workspace)

К существующим 7 крейтам Этапа 0 (`rudis-draw`, `rudis-gl`, `rudis-text`, `rudis-media`, `rudis-platform`, `rudis-desktop`, `rudis-headless`) добавляются **5 новых крейтов**:

```text
                ┌──────────────┐
                │ rudis-proto  │  (HTTP/WS DTO, error codes, limits, validation, emoji check — pure Rust)
                └──────┬───────┘
       ┌───────────────┼───────────────────┐
       ▼               ▼                   ▼
┌──────────────┐ ┌──────────────┐   (без livekit, без winit, БЕЗ rudis-platform!)
│ rudis-server │ │  rudis-core  │   (HTTP/WS sync, state store, LRU cache, call FSM,
│ (+rudis-media│ │              │    трейты MediaEngine / StateStorage / SecretStore / NotificationSink)
└──────────────┘ └──────┬───────┘
                        │
         ┌──────────────┴──────────────┐
         ▼                             ▼
┌──────────────────┐          ┌──────────────────┐
│     rudis-ui     │          │    rudis-rtc     │  (livekit 0.15 + nokhwa — ЕДИНСТВЕННЫЙ крейт с libwebrtc!)
│ (draw+text+media │          │ (impl MediaEngine│
│  +core, NO rtc!) │          │  + lazy runtime) │
└────┬────────┬────┘          └────────┬─────────┘
     │        │                        │
     ▼        ▼                        │
┌──────────┐  ┌────────────────────────┴───┐
│  rudis-  │  │       rudis-desktop        │  (default feature `rtc` включает rudis-rtc;
│ headless │  │  (winit + gl + platform +  │   `--no-default-features` собирает UI без WebRTC;
│(NO rtc!) │  │   core + ui + [rtc])       │   склеивает StateStorage/SecretStore поверх rudis-platform)
└──────────┘  └────────────────────────────┘
```

**Ключевые свойства для скорости разработки и параллелизма:**
1. **`rudis-ui` и `rudis-headless` никогда не зависят от `livekit`/`libwebrtc`.** Вся вёрстка экранов, ввод текста, виджеты, headless-тесты и рендер PNG `2560x1440@1.333` компилируются за секунды против mock `Core` и `MockMediaEngine`.
2. **`rudis-core` полностью независим от `rudis-platform`:** файловое хранение, секреты и уведомления инжектируются через трейты в `rudis-desktop` (Волна 2). Это сохраняет 100% совместимость с Android Stage 3 и убирает конфликты между Треком B и Треком D.
3. **`rudis-desktop` выносит `rudis-rtc` за default-фичу `rtc`:** при UI-итерации доступна быстрая проверка `cargo check -p rudis-desktop --no-default-features`, а релизная сборка и полные гейты всегда включают `rtc`.
4. **Единый код рендера:** приветственная карточка и все экраны переносятся в `rudis-ui`, так что `rudis-desktop` и `rudis-headless` рисуют один и тот же UI без рассинхронизации.

### 3.2. Волны исполнения и гигиена сборок (для плана и `AGENTS.md`/`CLAUDE.md`)

- **Волна 0 (последовательный фундамент и снятие рисков):**
  1. Обновление `AGENTS.md` и `CLAUDE.md` разделом про параллельные треки, единого владельца `Cargo.toml`/`Cargo.lock`/миграций и узкие проверки (проходит обязательное ревью правил).
  2. **Ранняя проба `livekit 0.15`** (раздел 8) — до написания полного медиа-кода подтверждает сборку/линковку, idle/post-call RSS, аудио-маршрут для громкости/VAD, камеру и кодеки.
  3. **Заморозка контрактов и общих фиксов Stage 0:**
     - каркас 5 новых крейтов и замороженные зависимости в workspace `Cargo.toml`/`Cargo.lock`;
     - полный `rudis-proto` (все DTO, enum, валидация, `is_single_emoji_cluster`);
     - все трейты `rudis-core` (`MediaEngine`, `MediaEvent`, `FrameSink`, `StateStorage`, `SecretStore`, `NotificationSink`);
     - начальная SQL-миграция `rudis-server/migrations/0001_initial.sql`;
     - добавление декодеров PNG/JPEG/WebP + EXIF auto-orient в `rudis-media` (чтобы Трек A и Трек C не конфликтовали на `rudis-media` в Волне 1), а также вендоринг ~64 Apache-2.0 Noto Emoji PNG-спрайтов в `rudis-text`;
     - фикс горячего пути `rudis-gl` (`tex_sub_image_2d` без `glGetError()`) + `DrawList::shrink_transient_buffers()`;
     - закрытие `rudis-headless/src/egl.rs` и EGL-рендер тестов (`smoke_render_png` и новых headless-сценариев) за `#[cfg(target_os = "linux")]` со stub-ошибкой на Windows/macOS и заменой `/tmp/...` на `std::env::temp_dir()`, чтобы `cargo check`/`clippy`/`test --workspace` проходили на всех 3 ОС.
- **Волна 1 (4 полностью независимых параллельных трека по сабагентам):**
  - **Трек A (`rudis-server` + `deploy/homesrv/`):** REST/WS обработчики, PostgreSQL-репозитории, потоковая WebP-конвертация и файловое хранилище, LiveKit token/Twirp/webhook + reconciler, CLI `admin`, Docker Compose + OpenResty + HAProxy/Incus конфиги.
  - **Трек B (`rudis-core`):** HTTP/WS клиент, reconnect/per-chat sync, `refresh`-mutex + grace-поддержка, локальное хранилище состояния и LRU-кэш через `StateStorage`/`SecretStore`, in-memory `outbox` с дедупликацией по `client_msg_id`, unread/notification model, клиентская FSM звонков.
  - **Трек C (`rudis-text` подмодули `hit_test`/`emoji`/`fallback` + `rudis-ui` + `rudis-headless`):** хит-тест текста, встроенные спрайты эмодзи + `swash` fallback, недостающие векторные иконки `rriter` в `icons.txt`, текстовое поле/скролл/модалки, все экраны по утверждённым макетам, полный набор headless PNG-сцен `2560x1440@1.333`.
  - **Трек D (`rudis-rtc` + новые подмодули `rudis-platform` `tray`/`notify`/`sound`):** реализация `MediaEngine` на `livekit 0.15` + `nokhwa`, аудио-пайплайн (устройства, VAD, PTT, per-user volume), видео-пайплайн (камера I420 + удалённый видеопоток → двойной RGBA-буфер), `tray-icon` (`ksni` на Linux), `notify-rust`, короткие звуки уведомлений/рингтона на `rodio`.
- **Волна 2 (интеграция, упаковка и гейты):**
  - Склейка `rudis-desktop` (event loop с `ControlFlow::Wait` в простое, события мыши/клавиатуры/IME/трея, мост `tokio` ↔ `winit::EventLoopProxy`, реализации `StateStorage`/`SecretStore` поверх `rudis-platform`), обновление `scripts/build_macos.py` (`Info.plist` + TCC entitlements), сквозные интеграционные тесты (`rudis-core` ↔ `rudis-server` ↔ Postgres), визуальная проверка всех PNG глазами, замер RSS и frame-time, GitHub Actions CI, финальные 4 гейта + `make test-server-db`.
- **Правила быстрых проверок (фиксируются в `AGENTS.md`/`CLAUDE.md`):**
  - Во время параллельной волны правящие агенты работают на непересекающихся файлах и **не запускают** `cargo test --workspace` или `cargo build --workspace`.
  - Единый владелец `Cargo.toml`, `Cargo.lock` и `migrations/` на волну.
  - Узкие проверки во время разработки: `cargo check -p <crate>` и `cargo test -p <crate>`.
  - Полные 4 гейта workspace запускаются только на границе волны и перед коммитом в `main`. Все новые исходники держатся строго `< 1500` строк (новые функции `rudis-text` и `rudis-platform` выносятся в отдельные подмодули, не раздувая `layout.rs` и `lib.rs`).

---

## 4. Серверная часть (`rudis-server`), база данных и безопасность

### 4.1. Стек, криптография и конфигурация `rudis-server`

- HTTP + WebSocket: `axum 0.8`, `tokio` (`rt-multi-thread` на сервере; в `rudis-core` — выделенный лёгкий runtime без периодических тиков в простое), `tower-http` (лимиты тела, tracing, request-id). Дефолтный лимит тела для JSON-маршрутов — **1 МиБ**; на маршруте `POST /chats/{id}/attachments` статический `DefaultBodyLimit` отключается (или выставляется в верхний предел `1 GiB`), а актуальный `server_settings.max_attachment_bytes` проверяется динамически при потоковой записи multipart прямо во временный файл на том же volume.
- PostgreSQL: `sqlx 0.8.6` (`runtime-tokio`, `tls-rustls-ring-webpki`, `postgres`, `migrate`, `uuid`, `chrono`, `json`) с runtime-запросами (без `.sqlx` offline-кэша, чтобы параллельные агенты не конфликтовали на JSON-файлах) и `rudis-server/build.rs` с `cargo:rerun-if-changed=migrations`. Интеграционные DB-тесты помечаются `#[ignore = "requires DATABASE_URL"]` (изолированная БД на тест через `#[sqlx::test]`) и запускаются отдельным обязательным таргетом `make test-server-db` (падает, если `DATABASE_URL` не задан), чтобы базовый `make test` работал на всех ОС без Docker.
- Пароли: `argon2` (Argon2id, OWASP параметры). Длина пароля проверяется **до** хеширования (`8..=128` байт UTF-8); хеширование и проверка выполняются строго в `tokio::task::spawn_blocking` **до** открытия DB-транзакции.
- **Криптография и секреты сервера:** один обязательный env-секрет `RUDIS_MASTER_SECRET` (ровно 32 случайных байта в hex/base64; при отсутствии или неверной длине сервер завершается fail-closed на старте). Через HKDF-SHA256 из него выводятся два независимых ключа:
  - `jwt-hs256`: подпись access JWT (алгоритм **HS256**, TTL 15 минут, claims: `sub = user_id`, `sid = session_id`, `gen = session.token_gen`, `iat`, `exp`);
  - `invite-chacha20poly1305`: AEAD ChaCha20-Poly1305 (случайный 12-байтный nonce на каждое сохранение) для хранения `static_invite_code_encrypted`, чтобы админ мог просмотреть текущий статический код во вкладке «Админ».
- **Bootstrap пустой БД:** после прогона миграций на старте сервер идемпотентно гарантирует наличие `server_settings (id = 1)` (`INSERT ... ON CONFLICT DO NOTHING`) с криптостойким случайным статическим инвайт-кодом (≥ 128 бит энтропии в читаемом base32-формате), который можно прочитать через `rudis-server admin show-invite`.
- LiveKit: генерация Room JWT (HS256 с `LIVEKIT_API_KEY`/`LIVEKIT_API_SECRET`), grant строго на уникальную комнату **`call:{call_id}`** (не `chat_id`!), `identity = user_id.to_string()`, `canPublish`, `canSubscribe`, `canPublishData: false`, TTL 10 минут; публичный URL сигналинга задаётся конфигом `LIVEKIT_PUBLIC_URL` (канонически `wss://<chat-domain>/livekit`); HTTP Twirp-клиент (`RemoveParticipant`, `DeleteRoom`, `ListParticipants`) обращается к `LIVEKIT_INTERNAL_URL` (`http://host.docker.internal:7880`); внутренний webhook `POST /internal/livekit/webhook` (проверка подписи LiveKit JWT) слушается на отдельном внутреннем порту/маршруте, недоступном из публичного прокси.
- Изображения: `image 0.25.10` + `image-webp 0.2.5` (чистый Rust lossy WebP, `lossy_quality = 82`, `use_lossy = true`) + `rudis-media` (декод JXL + `encode_thumbhash`). Обработка выполняется в `spawn_blocking` под семафором `max_concurrent_image_jobs = 2`.

### 4.2. Схема PostgreSQL и миграции (`0001_initial.sql`)

Начало миграции: `CREATE EXTENSION IF NOT EXISTS pg_trgm;`. Все PK — `UUID`, время — `TIMESTAMPTZ NOT NULL DEFAULT now()`. Запрещено `ON DELETE CASCADE` на пользователях/чатах/сообщениях — используются мягкие удаления (`deleted_at`) и `ON DELETE RESTRICT`.

1. **`users`**:
   - `id UUID PRIMARY KEY`
   - `username TEXT NULL` (канонизация: lowercase ASCII `[a-z0-9_.-]{3,32}`, уникальный частичный индекс `UNIQUE (lower(username)) WHERE username IS NOT NULL AND deleted_at IS NULL`)
   - `display_name TEXT NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 48)`
   - `password_hash TEXT NULL`, `kind TEXT NOT NULL CHECK (kind IN ('registered', 'guest'))`, `is_admin BOOLEAN NOT NULL DEFAULT FALSE`
   - Строгий инвариант CHECK:
     `CHECK ((kind = 'guest' AND username IS NULL AND password_hash IS NULL AND is_admin = FALSE) OR (kind = 'registered' AND username IS NOT NULL AND username ~ '^[a-z0-9_.-]{3,32}$' AND password_hash IS NOT NULL))`
   - `disabled_at TIMESTAMPTZ NULL`, `deleted_at TIMESTAMPTZ NULL`, `created_at TIMESTAMPTZ NOT NULL`, `last_seen_at TIMESTAMPTZ NULL`.
2. **`sessions`** (стабильный `id` на время жизни устройства + ротация refresh-токена с grace-окном 30 с):
   - `id UUID PRIMARY KEY`, `user_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT`
   - `device_label TEXT NOT NULL CHECK (char_length(device_label) <= 64)`
   - `refresh_token_hash BYTEA NOT NULL UNIQUE`
   - `prev_refresh_token_hash BYTEA NULL UNIQUE`, `rotated_at TIMESTAMPTZ NULL`, `token_gen BIGINT NOT NULL DEFAULT 1`, `new_token_used BOOLEAN NOT NULL DEFAULT FALSE`
   - `revoked_at TIMESTAMPTZ NULL`, `expires_at TIMESTAMPTZ NOT NULL`, `created_at TIMESTAMPTZ NOT NULL`, `last_used_at TIMESTAMPTZ NOT NULL`
   - Индекс `(user_id, revoked_at)`.
3. **`server_settings`** (`id SMALLINT PRIMARY KEY CHECK (id = 1)`):
   - `static_invite_code_hash BYTEA NOT NULL`, `static_invite_code_encrypted BYTEA NOT NULL`, `static_invite_nonce BYTEA NOT NULL`
   - `require_invite_code BOOLEAN NOT NULL DEFAULT TRUE`, `allow_guest_join BOOLEAN NOT NULL DEFAULT TRUE`
   - `max_attachment_bytes BIGINT NOT NULL DEFAULT 104857600 CHECK (max_attachment_bytes BETWEEN 1048576 AND 1073741824)`
   - `updated_at TIMESTAMPTZ NOT NULL`.
4. **`invites`** (одноразовые / ограниченные коды):
   - `id UUID PRIMARY KEY`, `code_hash BYTEA NOT NULL UNIQUE`, `code_preview TEXT NOT NULL`
   - `created_by UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT`
   - `max_uses INT NULL CHECK (max_uses IS NULL OR max_uses > 0)`, `uses_count INT NOT NULL DEFAULT 0 CHECK (uses_count >= 0)`
   - `expires_at TIMESTAMPTZ NULL`, `revoked_at TIMESTAMPTZ NULL`, `created_at TIMESTAMPTZ NOT NULL`.
5. **`chats`**:
   - `id UUID PRIMARY KEY`, `kind TEXT NOT NULL CHECK (kind IN ('dm', 'group'))`
   - `title TEXT NULL CHECK (kind = 'dm' OR (title IS NOT NULL AND char_length(title) BETWEEN 1 AND 80))`
   - `dm_user_low UUID NULL REFERENCES users(id) ON DELETE RESTRICT`, `dm_user_high UUID NULL REFERENCES users(id) ON DELETE RESTRICT`
   - `CHECK ((kind = 'dm' AND dm_user_low IS NOT NULL AND dm_user_high IS NOT NULL AND dm_user_low < dm_user_high) OR (kind = 'group' AND dm_user_low IS NULL AND dm_user_high IS NULL))`
   - `UNIQUE (dm_user_low, dm_user_high) WHERE kind = 'dm'`
   - `created_by UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT`, `created_at TIMESTAMPTZ NOT NULL`, `archived_at TIMESTAMPTZ NULL`.
6. **`chat_members`**:
   - `chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE RESTRICT`, `user_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT`
   - `role TEXT NOT NULL CHECK (role IN ('owner', 'member'))`
   - `joined_at TIMESTAMPTZ NOT NULL`, `joined_event_seq BIGINT NOT NULL DEFAULT 0`, `left_at TIMESTAMPTZ NULL`
   - `last_read_seq BIGINT NOT NULL DEFAULT 0 CHECK (last_read_seq >= 0)`, `muted_until TIMESTAMPTZ NULL`
   - `PRIMARY KEY (chat_id, user_id)` (активный участник: `left_at IS NULL`).
7. **`chat_sequences`** (строковая блокировка `UPDATE chat_sequences` сериализует все мутации внутри одного чата и исключает MVCC-дыры):
   - `chat_id UUID PRIMARY KEY REFERENCES chats(id) ON DELETE RESTRICT`
   - `last_msg_seq BIGINT NOT NULL DEFAULT 0` (номер сообщения)
   - `last_event_seq BIGINT NOT NULL DEFAULT 0` (номер дельта-события чата).
8. **`messages`**:
   - `id UUID PRIMARY KEY`, `chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE RESTRICT`
   - `seq BIGINT NOT NULL CHECK (seq > 0)`, `UNIQUE (chat_id, seq)`, `UNIQUE (chat_id, id)`
   - `sender_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT`
   - `client_msg_id UUID NOT NULL`, `UNIQUE (chat_id, sender_id, client_msg_id)`
   - `reply_to_id UUID NULL`, составной FK `FOREIGN KEY (chat_id, reply_to_id) REFERENCES messages(chat_id, id) ON DELETE RESTRICT`
   - `body TEXT NOT NULL CHECK (char_length(body) <= 4000)`
   - `search_tsv TSVECTOR GENERATED ALWAYS AS (to_tsvector('simple', body)) STORED` + GIN-индекс + `pg_trgm` GIN-индекс на `body` (`WHERE deleted_at IS NULL`).
   - `created_at TIMESTAMPTZ NOT NULL`, `edited_at TIMESTAMPTZ NULL`, `deleted_at TIMESTAMPTZ NULL`.
9. **`attachments`**:
   - `id UUID PRIMARY KEY`, `chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE RESTRICT`
   - `uploader_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT`
   - `message_id UUID NULL REFERENCES messages(id) ON DELETE RESTRICT`
   - `kind TEXT NOT NULL CHECK (kind IN ('image', 'file'))`, `original_filename TEXT NOT NULL CHECK (char_length(original_filename) BETWEEN 1 AND 255)`
   - `mime_type TEXT NOT NULL`, `size_bytes BIGINT NOT NULL CHECK (size_bytes > 0)`
   - `storage_rel_path TEXT NOT NULL UNIQUE` (`{aa}/{bb}/{uuid}.webp` или `.bin`)
   - `width INT NULL CHECK (width IS NULL OR width > 0)`, `height INT NULL CHECK (height IS NULL OR height > 0)`, `thumbhash BYTEA NULL`
   - `sha256 BYTEA NOT NULL`, `created_at TIMESTAMPTZ NOT NULL`, `orphan_since TIMESTAMPTZ NULL` (выставляется в `now()` при загрузке и при мягком удалении сообщения; сбрасывается в `NULL` при привязке к сообщению).
10. **`message_reactions`**:
    - `message_id UUID NOT NULL REFERENCES messages(id) ON DELETE RESTRICT`, `user_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT`
    - `emoji TEXT NOT NULL CHECK (char_length(emoji) BETWEEN 1 AND 32)` (валидируется общей функцией `rudis_proto::is_single_emoji_cluster`)
    - `created_at TIMESTAMPTZ NOT NULL`, `PRIMARY KEY (message_id, user_id, emoji)`.
11. **`calls`** и **`call_participants`**:
    - `calls`: `id UUID PRIMARY KEY`, `chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE RESTRICT`, `kind TEXT NOT NULL CHECK (kind IN ('dm', 'group'))`, `status TEXT NOT NULL CHECK (status IN ('ringing', 'active', 'ended'))`, `livekit_room TEXT NOT NULL UNIQUE` (`call:{id}`), `started_by UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT`, `started_at TIMESTAMPTZ NOT NULL`, `activated_at TIMESTAMPTZ NULL`, `ended_at TIMESTAMPTZ NULL`, `end_reason TEXT NULL`.
    - Частичный индекс `UNIQUE (chat_id) WHERE status IN ('ringing', 'active')`.
    - `call_participants`: `call_id UUID NOT NULL REFERENCES calls(id) ON DELETE RESTRICT`, `user_id UUID NOT NULL REFERENCES users(id) ON DELETE RESTRICT`, `session_id UUID NULL REFERENCES sessions(id) ON DELETE RESTRICT` (`NULL` в состоянии `ringing`, заполняется при `accept`/`join`), `state TEXT NOT NULL CHECK (state IN ('ringing', 'joined', 'declined', 'left'))`, `muted BOOLEAN NOT NULL DEFAULT FALSE`, `deafened BOOLEAN NOT NULL DEFAULT FALSE`, `camera_on BOOLEAN NOT NULL DEFAULT FALSE`, `joined_at TIMESTAMPTZ NULL`, `left_at TIMESTAMPTZ NULL`, `PRIMARY KEY (call_id, user_id)`.
12. **`chat_events`** (per-chat монотонный журнал персистентных дельт):
    - `chat_id UUID NOT NULL REFERENCES chats(id) ON DELETE RESTRICT`, `event_seq BIGINT NOT NULL CHECK (event_seq > 0)`
    - `event_type TEXT NOT NULL`, `payload JSONB NOT NULL`, `created_at TIMESTAMPTZ NOT NULL`
    - `PRIMARY KEY (chat_id, event_seq)` (инкремент `event_seq` выполняется под строковой блокировкой `UPDATE chat_sequences WHERE chat_id = $1`, что гарантирует отсутствие MVCC-дыр внутри чата; скользящее окно хранения 7 дней).

### 4.3. Модель угроз, матрица прав (RBAC) и граничные контрпримеры

Каждый API-эндпоинт проектируется как открытый внешнему враждебному клиенту:

- **Изоляция и rate-limit:**
  - *Публичные* (`/healthz`, `/readyz`, `/api/v1/server/info`, `/api/v1/auth/{register,guest,login,refresh}`): per-IP token bucket в ограниченной LRU/TTL-карте (например, max 10 000 записей, 10 req/min на auth-мутации; IP берётся из `X-Forwarded-For` только при подключении из настроенного `TRUSTED_PROXY_CIDRS` внутренней сети Docker); `server/info` возвращает только `server_name`, `require_invite_code`, `allow_guest_join`, `max_attachment_bytes`, `proto_version`.
  - *Авторизованные*: обязательный `Authorization: Bearer <access_jwt>`, проверка что `user.disabled_at IS NULL AND user.deleted_at IS NULL` и `session.revoked_at IS NULL` (кэш отозванных сессий в памяти с мгновенной инвалидацией при logout/ban). Дополнительные per-user rate-limits на `POST /ws-ticket` (30 req/min) и `POST /chats/{id}/attachments` (20 req/min).
  - *Админские* (`/api/v1/admin/*`): проверка `user.is_admin == true` в БД на каждый запрос.
  - *Внутренние* (`/internal/livekit/webhook`): только на внутреннем адресе (не проксируется наружу OpenResty) + обязательная проверка JWT-подписи заголовка `Authorization` ключами LiveKit.
- **Матрица прав для чатов, сообщений, вложений и звонков:**

| Операция | Допустимая роль / условие | Ошибка при нарушении |
|---|---|---|
| `GET /chats/{id}/*`, `POST /messages`, `PUT/DELETE /reactions`, `POST /read`, `PATCH /mute`, `GET /search`, `POST /attachments` | Активный участник `chat_members(left_at IS NULL)`; для DM дополнительно второй участник не `disabled`/`deleted` для отправки/звонка | `403 Forbidden` |
| `PATCH /chats/{id}` (переименование), `POST /chats/{id}/members` | Только `kind = 'group'` и `role = 'owner'` | `400` (DM) / `403` |
| `DELETE /chats/{id}/members/{uid}` | Только `kind = 'group'`; либо `uid == me` (выход), либо `role = 'owner'` (кик другого) | `400` (DM) / `403` |
| `PATCH /chats/{id}/messages/{mid}` | Активный участник, `sender_id == me` и `deleted_at IS NULL` | `403` / `409` |
| `DELETE /chats/{id}/messages/{mid}` | Активный участник, `deleted_at IS NULL`, и `(sender_id == me OR group.role == 'owner' OR me.is_admin)` | `403` / `409` |
| `GET /attachments/{att_id}` | Активный участник `att.chat_id`; если `message_id IS NULL` — только `uploader_id == me`; если привязанное сообщение удалено (`deleted_at IS NOT NULL`) — закрыто всем | `404 Not Found` |
| `POST /calls/{id}/accept`, `POST /calls/{id}/decline` | Только DM (`kind = 'dm'`), `status = 'ringing'`, активный участник `user_id != started_by` | `403` / `409` |
| `POST /calls/{id}/join` | Только группа (`kind = 'group'`), `status = 'active'`, активный участник чата | `403` / `409` |
| `POST /calls/{id}/token`, `POST /calls/{id}/state` | Активный участник чата с `call_participants.state = 'joined'`, `call_participants.session_id == current_session_id` и `calls.status IN ('ringing', 'active')` | `403` / `409` |
| `POST /calls/{id}/leave` | Участник `call_participants` в состоянии `joined` с `session_id == current_session_id` или инициатор DM в `ringing` (отмена вызова) | `403` / `409` |

- **Канонизация входов и верхние лимиты:** UUID парсятся в `uuid::Uuid` до проверок; `username` — `.trim().to_ascii_lowercase()`; `invite_code` — `.trim().to_ascii_uppercase()`; имена файлов очищаются от `/`, `\`, `..`, NUL (≤ 255 символов); лимиты: ≤ 10 вложений на сообщение, ≤ 20 уникальных эмодзи-реакций на сообщение, ≤ 64 участников в группе; self-DM (`peer_user_id == me`) запрещён (`400`); DM/группа с `disabled`/`deleted`/несуществующим пользователем → `400`/`404`.
- **WebSocket-аутентификация:** `POST /api/v1/ws-ticket` выдаёт одноразовый тикет (TTL 30 с), клиент передаёт его в первом фрейме `Hello { ticket, cursors: Map<ChatId, i64> }` после `Upgrade` (таймаут 5 с). Долгоживущие токены никогда не попадают в URL/логи.
- **Контрпримеры мутаций (обязательные инварианты):**
  1. *Ротация refresh-токена с grace-окном:* `POST /auth/refresh` берёт `SELECT ... FROM sessions WHERE refresh_token_hash = $h OR prev_refresh_token_hash = $h FOR UPDATE` и проверяет `revoked_at IS NULL AND expires_at > now()` и `user.disabled_at IS NULL AND user.deleted_at IS NULL` (иначе `401`). Если совпал `refresh_token_hash` — сдвигает его в `prev_refresh_token_hash`, записывает новый хэш, `rotated_at = now()`, `token_gen = token_gen + 1`, `new_token_used = FALSE` (выставляется в `TRUE` строго при запросе с `access_jwt`, где `claims.gen == session.token_gen`, либо при следующем успешном `refresh` новым токеном — параллельный in-flight запрос со старым `access_jwt` не ломает grace-окно). Если совпал `prev_refresh_token_hash`: при `now() - rotated_at <= 30s AND NOT new_token_used` выдаёт новую пару без отзыва, обновляя **только** `refresh_token_hash = hash(R_new)` и `token_gen = token_gen + 1`, **не** меняя `prev_refresh_token_hash` и `rotated_at` (жёсткий потолок 30 с от исходной ротации, переживает повторный обрыв); иначе немедленно отзывает всю `sessions` (`revoked_at = now()`) и возвращает `401`.
  2. *Анонимный/гостевой поток:* `POST /auth/guest` всегда создаёт новую запись `users(kind='guest')`; `POST /me/upgrade` доступен только авторизованному `kind = 'guest'`, атомарно задаёт уникальный `username` и `password_hash`.
  3. *Транзакция инвайта:* Argon2id выполняется до DB-транзакции; в одной транзакции идут атомарное списание инвайта (`UPDATE invites SET uses_count = uses_count + 1 WHERE ... RETURNING id` или проверка статического кода), `INSERT INTO users` и `INSERT INTO sessions` — конфликт `username` (`409`) откатывает списание одноразового инвайта.
  4. *Бан/удаление пользователя в звонке или группе:* выставляет `disabled_at`/`deleted_at`, отзывает все `sessions`, закрывает WS, вызывает LiveKit `RemoveParticipant` для всех активных звонков и передаёт `owner` групп, где он был владельцем (как при выходе).
  5. *Последний админ:* запрещено снимать `is_admin`, отключать или удалять последнего активного администратора (`409 LAST_ADMIN`). Ротация статического кода не разрывает существующие сессии.
  6. *Повторное добавление участника в группу и DM-идемпотентность:* `POST /chats/dm` при уже существующем DM (в том числе при конкурентном `23505`) идемпотентно возвращает `200 OK` с существующим чатом. `POST /chats/{id}/members` делает `INSERT ... ON CONFLICT (chat_id, user_id) DO UPDATE SET left_at = NULL, joined_at = now(), joined_event_seq = $cur_event_seq, role = 'member', last_read_seq = $cur_msg_seq WHERE chat_members.left_at IS NOT NULL` (0 затронутых строк — пользователь уже активный участник → `409 ALREADY_MEMBER`, что исключает разжалование `owner` и сброс `last_read_seq`). При выходе владельца `owner` переходит к самому раннему активному участнику (`ORDER BY joined_at ASC LIMIT 1`); если 0 участников — `archived_at = now()`.
  7. *Идемпотентный `POST /messages` с вложениями:* транзакция захватывает строковую блокировку `SELECT ... FROM chat_sequences WHERE chat_id = $1 FOR UPDATE` и **сразу после неё** проверяет существующий `(chat_id, sender_id, client_msg_id)` (либо перехватывает `23505` на вставке) — если найден, возвращает `200 OK` с существующим `MessageDto` (без инкремента `chat_sequences`, без повторного WS и без провала на `attachment.message_id IS NULL`). Только для нового сообщения проверяет, что все `attachment_ids` принадлежат `(sender_id, chat_id)`, имеют `message_id IS NULL` и не превышают лимит (≤ 10), связывает их и сбрасывает `orphan_since = NULL`. Пустой `body.trim()` без вложений → `400`.
  8. *Мягкое удаление сообщения и GC вложений:* `DELETE /messages/{id}` ставит `deleted_at = now()`, очищает `body = ''`, выставляет `orphan_since = now()` связанным вложениям; DTO для удалённого сообщения всегда скрывает `body`/`attachments`/`reactions`, `/search` фильтрует `deleted_at IS NULL`, ответы на удалённое сообщение показывают «Сообщение удалено» (новые ответы/реакции на удалённое → `409`). Фоновый GC вложений удаляет запись атомарным `DELETE FROM attachments WHERE id = $1 AND orphan_since IS NOT NULL AND orphan_since < now() - interval '1 hour' RETURNING storage_rel_path` **до** `unlink` файла на диске.
  9. *`POST /chats/{id}/read`:* монотонно зажимает `last_read_seq = GREATEST(last_read_seq, LEAST($req, chat_sequences.last_msg_seq))`; собственные сообщения отправителя не учитываются в `unread_count`.
  10. *Загрузка и сжатие картинок:* до полного декодирования проверяются magic bytes, лимит `mode=image` ≤ 32 МБ, `MAX_UPLOAD_IMAGE_DIM = 12000` и `MAX_UPLOAD_IMAGE_PIXELS = 50_000_000` (не режет обычные фото со смартфонов, защищает от image bomb); применяется явный EXIF `orientation()` + `apply_orientation()`, ресайз длинной стороны ≤ 2560 px, кодирование в lossy WebP (`image-webp 0.2.5`, q=82; для изображений с `has_alpha` — проверенный fallback на lossless WebP, если lossy VP8 не поддерживает альфу) + ThumbHash. Для `mode=file` — потоковая запись во временный файл на том же volume до `max_attachment_bytes` с подсчётом SHA-256 на лету.
  11. *FSM звонков, гонки и reconciler:*
      - Все переходы `calls.status` выполняются через `UPDATE calls SET status = ... WHERE id = $1 AND status = $expected RETURNING *`; при переходе `ringing → active` (и при `join` в группу) выставляется `activated_at = now()`.
      - Условие завершения `active`-звонка при `/leave` или подтверждённом `participant_left`: в **DM** звонок завершается (`active → ended`) при `< 2` оставшихся `joined`-участников (выход любого из двух; в `ringing` — выход инициатора), в **группе** — строго при `0` оставшихся `joined`-участников.
      - При `POST /chats/{id}/calls`: в группе, если звонок уже `active`, идемпотентно присоединяет участника (UPSERT `call_participants`); в DM при встречном вызове (glare) возвращает `409 CALL_ALREADY_EXISTS` с `active_call_id`.
      - При `/decline` или переходе звонка в `ended` сервер вызывает LiveKit `DeleteRoom`.
      - При удалении участника из группы во время звонка сервер помечает его `left` и вызывает LiveKit `RemoveParticipant`.
      - **LiveKit webhook (`participant_left`):** перед переводом участника в `left` сверяет актуальный состав комнаты через `ListParticipants` (или сравнивает `participant.sid`), чтобы `DUPLICATE_IDENTITY` / быстрый реконнект не закрывали активную сессию.
      - **Серверный reconciler (каждые 30 с + при старте сервера):** автоматически завершает `ringing` старше 45 с (`end_reason = 'timeout'` + `DeleteRoom` + `CallEnded`) и сверяет `active`-звонки с LiveKit `ListParticipants` с grace-окном 30 с от `COALESCE(activated_at, started_at)`; ответ LiveKit Twirp `404 not_found` после grace-окна трактуется как `0` участников (завершение звонка), а не как недоступность LiveKit.
      - На клиенте разрешён строго один активный звонок: вход в новый звонок сначала завершает текущий (`leave`).
  12. *Отказ зависимостей:* недоступность PostgreSQL → fail-closed `503` везде и на `/readyz`. Недоступность LiveKit → `/readyz` возвращает **`200`** с `{ "postgres": "ok", "livekit": "degraded" }`, чат и вложения продолжают работать (`200`), операции `/calls/*` возвращают `503 LIVEKIT_UNAVAILABLE`.

### 4.4. HTTP REST API и WebSocket-протокол (`rudis-proto`)

Формат сериализации: **JSON** поверх HTTPS и WSS; вложения — бинарный поток. Единый конверт ошибок `ApiError { code: ErrorCode, message: String }`.

**REST-эндпоинты (`/api/v1`):**
- `GET /healthz`, `GET /readyz` (`200` при живом Postgres + поле `livekit: "ok"|"degraded"`), `GET /server/info`
- Auth & Profile: `POST /auth/register`, `POST /auth/guest`, `POST /auth/login`, `POST /auth/refresh`, `POST /auth/logout`, `POST /ws-ticket`, `GET /me`, `PATCH /me`, `POST /me/upgrade`, `GET /users` (минимальный DTO `id, username, display_name, kind, online, last_seen_at`, фильтр `disabled_at IS NULL AND deleted_at IS NULL`).
- Чаты и сообщения:
  - `GET /chats`, `POST /chats/dm`, `POST /chats/group`, `PATCH /chats/{chat_id}`, `POST /chats/{chat_id}/members`, `DELETE /chats/{chat_id}/members/{user_id}`
  - `GET /chats/{chat_id}/messages` с взаимоисключающими параметрами пагинации `before_seq` / `after_seq` / `around_seq` и `limit` (default 50, max 100) — обеспечивает скролл вверх, догрузку вниз и переход к результату поиска.
  - `POST /chats/{chat_id}/messages`, `PATCH /chats/{chat_id}/messages/{msg_id}`, `DELETE /chats/{chat_id}/messages/{msg_id}`
  - `PUT /chats/{chat_id}/messages/{msg_id}/reactions/{emoji}`, `DELETE /chats/{chat_id}/messages/{msg_id}/reactions/{emoji}`
  - `POST /chats/{chat_id}/read`, `PATCH /chats/{chat_id}/mute`, `GET /chats/{chat_id}/search?q=&limit=30`
- Вложения: `POST /chats/{chat_id}/attachments?mode=image|file` (streaming multipart → `AttachmentDto`), `GET /attachments/{attachment_id}` (авторизованный `ReaderStream`, `ETag`, `Cache-Control: private, max-age=604800`, `X-Content-Type-Options: nosniff`, `Content-Disposition: attachment` для `kind=file`).
- Звонки: `POST /chats/{chat_id}/calls`, `POST /calls/{call_id}/accept`, `POST /calls/{call_id}/decline`, `POST /calls/{call_id}/join`, `POST /calls/{call_id}/leave`, `POST /calls/{call_id}/token`, `POST /calls/{call_id}/state`.
- Админка (`/api/v1/admin/*`, только `is_admin == true`): `GET /admin/overview`, `POST /admin/invite/rotate`, `GET /admin/invites`, `POST /admin/invites` (возвращает plaintext-код однократно в ответе), `DELETE /admin/invites/{id}`, `PATCH /admin/settings` (`require_invite_code`, `allow_guest_join`, `max_attachment_bytes`), `GET /admin/users`, `PATCH /admin/users/{id}`, `POST /admin/users/{id}/revoke-sessions`, `DELETE /admin/users/{id}`.
- CLI-бутстрап: `rudis-server admin create --username <u> --password-stdin` (или `--generate-password`), `rudis-server admin show-invite`, `rudis-server admin rotate-invite`.

**WebSocket (`/api/v1/ws`) и MVCC-безопасная синхронизация:**
- Keep-alive: сервер шлёт WS Ping каждые **20 с**, закрывает при отсутствии Pong за **45 с**.
- При `Hello { ticket, cursors: Map<ChatId, i64> }`:
  - **Строгий порядок на сервере (без гонки `subscribe/snapshot`):** сначала подписка на live-fanout с временным буфером, затем чтение DB-снимка чатов и catch-up из `chat_events`, затем отправка `HelloAck` + replay, затем сброс буферизованных live-событий с `event_seq > snapshot_last_event_seq`.
  - Сервер отвечает `HelloAck { chats: Vec<ChatSyncSummary>, online_user_ids, active_calls }`, где `ChatSyncSummary` содержит `chat_id`, `last_event_seq`, `last_msg_seq`, `unread_count` и флаг `resync_required` для каждого актуального чата пользователя.
  - Любой чат, которого нет в `HelloAck.chats`, клиент немедленно удаляет из локального списка (решает офлайн-кик без утечек).
  - Условие `resync_required = true` для чата: чат новый для клиента, **или** `last_event_seq - client_cursor > 500`, **или** `client_cursor < member.joined_event_seq` (решает офлайн-кик + повторное добавление), **или** среди выбранных `chat_events` есть дыра из-за 7-дневного прунинга (`first_seq != client_cursor + 1` или `rows.len() != last_event_seq - client_cursor`). В остальных случаях при `0 < last_event_seq - client_cursor <= 500` сервер досылает пропущенные персистентные события из `chat_events`.
  - При новом `chat_id` или `resync_required = true` клиент обновляет метаданные чатов через `GET /chats` и подгружает свежий срез сообщений через `GET /chats/{id}/messages`.
  - **Политика пре-истории групп:** активные участники группы видят всю историю группы через REST (`GET /chats/{id}/messages`, `/search`, `/attachments`); `joined_event_seq` ограничивает WS-дельту и гарантирует чистый `resync_required` при повторном добавлении.
- **Персистентные события** (пишутся в `chat_events` с `event_seq`): `MessageCreated`, `MessageEdited`, `MessageDeleted`, `ReactionAdded`, `ReactionRemoved`, `ChatUpdated`, `ChatMemberChanged`.
- **Эфемеральные события** (НЕ пишутся в `chat_events`, доставляются только онлайн; звонки при reconnect восстанавливаются исключительно из `HelloAck.active_calls`): `ChatCreated`, `ReadReceipt` (только другим устройствам того же пользователя), `PresenceChanged` (refcount WS-соединений на пользователя: `0→1` online, `1→0` с задержкой 5 с → offline + `last_seen_at`), `Typing`, `CallRinging`, `CallUpdated` (включает `accepted_session_id` для остановки рингтона на остальных устройствах), `CallEnded`, `SessionRevoked`.

---

## 5. Клиентское ядро (`rudis-core`)

`rudis-core` — 100% чистый Rust без зависимостей от `rudis-platform`, `winit`, `glow` и `livekit`, готовый для прямого переиспользования в Android (Этап 3).

- **Замораживаемые трейты (Волна 0):**
  - `MediaEngine` (все сетевые/комната-вызовы — async, опрос кадров — неблокирующий sync для UI-потока):
    - `list_audio_inputs() -> Vec<MediaDevice>`, `list_audio_outputs() -> Vec<MediaDevice>`, `list_cameras() -> Vec<MediaDevice>` (без инициализации `LkRuntime`!)
    - `set_audio_input(DeviceId)`, `set_audio_output(DeviceId)`
    - `start_mic_test(DeviceId)` / `stop_mic_test()`, `start_camera_preview(DeviceId)` / `stop_camera_preview()`
    - `async join_room(JoinParams { url, token, local_user_id, with_video, audio_in, audio_out, camera }) -> Result<()>`
    - `async refresh_token(new_token: String) -> Result<()>`
    - `async leave_room() -> Result<()>`
    - `set_mic_muted(bool)`, `set_deafened(bool)`, `set_voice_mode(VoiceMode)` (`Vad { threshold_db: f32 }` / `PushToTalk { active: bool }`)
    - `set_peer_volume(user_id: Uuid, gain: f32)` (`0.0..=2.0`)
    - `set_camera_enabled(bool, Option<DeviceId>)`
    - `subscribe_events() -> Receiver<MediaEvent>` (`Connected`, `Reconnecting`, `Disconnected { reason }`, `SpeakingChanged { user_id, speaking }`, `LocalMicLevel(f32)`, `ConnectionQualityChanged { rtt_ms, loss_pct, transport }`, `Error(String)`)
    - `poll_video_frames(&mut dyn FrameSink)` с различением `VideoSlot::LocalPreview` и `VideoSlot::Remote(Uuid)` (передаёт premultiplied RGBA8 слайс без аллокаций на UI-потоке).
  - `StateStorage` (реализуется поверх `rudis-platform::atomic_write` и `cache_dir` в `rudis-desktop`, in-memory в тестах): `read_file`, `write_atomic`, `remove_file`, `cache_root`.
  - `SecretStore` (реализуется поверх `rudis-platform::{seal_user_secret, open_user_secret, delete_system_user_secret}`): `save_secret(key, bytes)`, `load_secret(key)`, `delete_secret(key)`.
  - `NotificationSink`: `notify_message`, `start_ringtone`, `stop_ringtone`, `play_message_sound`, `set_unread_badge(u32)`.
- **Сетевой контур, хранилище и деградация:**
  - Фоновый `tokio`-поток общается с UI через неблокирующие каналы и будит UI через платформенно-независимый трейт `UiWaker` (в `rudis-desktop` склеивается с `winit::EventLoopProxy`) только при изменении состояния или новом кадре видео.
  - Reconnect WebSocket: backoff `0.5s → 1s → 2s → 4s → 8s → max 15s` + ±20% jitter; обновление токенов через `POST /auth/refresh` сериализуется под одним `tokio::sync::Mutex` (исключает параллельные refresh-запросы).
  - **Отказ системного хранилища секретов** (например, минимальный Linux Wayland без `secret-tool`/keyring): вход разрешается в in-memory режиме с неблокирующим баннером «Системное хранилище секретов недоступно — сессия не сохранится после перезапуска», без падения и без записи секрета в plaintext.
  - **Выход (`logout`) и смена аккаунта/сервера:** вызывает `POST /auth/logout`, `SecretStore::delete_secret`, очищает in-memory `outbox` и изолирует/очищает дисковый LRU-кэш вложений (кэш привязан к хэшу `(server_url, user_id)` и удаляется при logout, лимит 256 МиБ, эвикция в фоне).
  - **`outbox`:** хранится в памяти на время сессии; при приходе WS `MessageCreated` с совпадающим `client_msg_id` раньше HTTP-ответа `POST /messages` оптимистичная запись дедуплицируется без дубля в ленте.

---

## 6. Медиа-движок (`rudis-rtc`) и интеграция с LiveKit

### 6.1. Спящий жизненный цикл (Dormant by default)

- При старте `rudis-desktop` объект `LiveKitMediaEngine` не создаёт `LkRuntime`, не открывает аудиоустройства и не трогает камеру.
- Перечисление устройств в «Настройки → Аудио и видео» не запускает `PeerConnectionFactory`; тест микрофона/камеры активируется только по явной кнопке и останавливается при закрытии вкладки.
- При `leave_room()` гарантированно: останавливается захват камеры, отключаются локальные треки, вызывается `room.close().await`, завершаются все фоновые задачи комнаты, освобождаются все `Arc` на `PlatformAudio` / `Room` (обнуляя `Weak` в `LkRuntime`), а `rudis-desktop` вызывает `DrawList::shrink_transient_buffers()` и `rudis_platform::trim_allocator()`.

### 6.2. Аудио, VAD, PTT и громкость собеседников

- Базовая библиотека: `livekit 0.15.0` (`features = ["rustls-tls-webpki-roots"]`).
- Основной путь — `PlatformAudio` (WebRTC ADM: PulseAudio/ALSA, WASAPI, CoreAudio) со встроенными AEC3, NS и AGC.
- В ранней пробе (раздел 8) проверяется наличие per-track gain `0.0..=2.0` (с soft-clip выше 1.0) и съёма уровня микрофона для порога VAD (RMS + hold-time 250 мс) в `PlatformAudio`/`libwebrtc 0.5.2`. Если чего-то из этого нет — фиксируется fallback-ветка на `cpal` + `NativeAudioSource`/`NativeAudioStream` + `livekit::webrtc::native::apm::AudioProcessingModule` (строго один APM, единый аудио-бэкенд для capture и playout с подачей микса в `process_reverse_stream` и `set_stream_delay_ms`, плюс учёт минимальной версии macOS для выбранной версии `cpal`) **до старта Трека D**.
- `Mute` отключает микрофон, `Deafen` включает `Mute` и обнуляет удалённый звук; `VAD` включён по умолчанию; `PTT` (в фокусе окна в Этапе 1) снимает mute при удержании клавиши (hold-time 150 мс).

### 6.3. Вебкамера и рендер видео в OpenGL UI

- Захват камеры: `nokhwa 0.10.11` (`features = ["input-native"]`: V4L2, Media Foundation, AVFoundation) на выделенном потоке; профиль по умолчанию **720p @ 30 FPS**, конвертация в `I420Buffer` → `NativeVideoSource::capture_frame` (симулькаст при >2 участниках).
- Приём удалённого видео: `NativeVideoStream` с ограниченной очередью (drop-oldest, размер 2 кадра), конвертация `I420` → premultiplied RGBA8 на рабочем потоке в переиспользуемый двойной буфер с версией `u64`.
- Рендер: `rudis-gl::GlExecutor` хранит `(glow::Texture, u32, u32)` и при совпадении размера обновляет текстуру через `gl.tex_sub_image_2d` **без `gl.get_error()`** (проверка ошибок GL только при первичной аллокации/ресайзе); при выходе из звонка вызывается `DrawList::free_texture` и `DrawList::shrink_transient_buffers()`.
- Аппаратные кодеки используются автоматически там, где доступны `webrtc-sys` (macOS VideoToolbox, Linux NVENC/NVDEC, Linux VA-API H.264 encode), с обязательным программным fallback.

---

## 7. Нативный UI (`rudis-ui`), ввод, системная обвязка и визуальная приёмка

### 7.1. Расширения Stage 0 (строго в отдельных подмодулях, файлы < 1500 строк)

- **`rudis-text`:**
  - `crates/rudis-text/src/text/hit_test.rs`: `Paragraph::hit_test(x_px, y_px) -> usize` поверх `lines()` и `clusters()`.
  - `crates/rudis-text/src/text/fallback_sys.rs`: `SystemFallbackFonts` (системные шрифты с кириллицей/символами + детерминированный режим для headless).
  - `crates/rudis-text/src/text/emoji_raster.rs`: `BitmapEmojiRaster` (реализация `EmojiRaster` со **встроенным компактным растровым спрайт-листом ~64 базовых эмодзи пикера**, вендорированных из Apache-2.0 Noto Emoji PNG в Волне 0, для 100% детерминизма на всех ОС и в Linux headless CI + кросс-тест, что все ~64 эмодзи пикера проходят одновременно `rudis_proto::is_single_emoji_cluster` и `rudis_text::emoji::cluster_len`, + fallback на системный цветной шрифт через `swash`).
  - Дополнить `icons.txt` недостающими векторными stroke-иконками `rriter` (`24×24`, контур `1.6px`): `phone`, `phone_off`, `headphones`, `headphones_off`, `mic_off`, `video_off`, `users`, `volume`, `smile`, `edit`, `reply`, `refresh` (`plus`, `shield`, `close`, `check`, `trash` уже присутствуют).
- **`rudis-media` (Волна 0):** декодирование **PNG, JPEG, WebP** (через `image 0.25.10` / `image-webp 0.2.5`) и EXIF auto-orient в `DecodedRgba` (premultiplied alpha, лимит клиента `MAX_IMAGE_DIM = 4096`).
- **`rudis-platform` (новые подмодули, не дописывая в `lib.rs`):**
  - `tray.rs`: `tray-icon 0.29.0` (Linux `default-features = false, features = ["ksni"]` без GTK3; Windows/macOS нативно), создание после старта event loop, меню «Открыть Rudis / Выйти», штатная деградация при отсутствии трея.
  - `notify.rs`: `notify-rust 4.19.1` с перехватом в headless-режиме (как `ExternalRequestLog`).
  - `sound.rs`: воспроизведение коротких встроенных WAV/PCM клипов уведомлений и зацикленного рингтона через `rodio = { version = "0.20", default-features = false, features = ["wav"] }` (или `SamplesBuffer`, без лишних кодеков `symphonia`; совместим с macOS 12+, Linux `libasound2`, Windows WASAPI) на короткоживущем фоновом потоке с флагом отмены `Arc<AtomicBool>` и немедленным закрытием аудиопотока после проигрывания (ноль открытых аудио-хендлов в простое; перехват no-op в `is_headless()` и штатная деградация при отсутствии аудиоустройства; при активации `cpal 0.18.2` в Волне 0 проверяется отсутствие конфликта `links = "alsa"`).
  - Усиление `open_url`: жёсткий allowlist схем `http://` и `https://` (отклонять `file://`, `smb://`, `ms-*:` и прочие схемы).

### 7.2. Компоненты, стиль и экраны `rudis-ui`

**Визуальный ориентир (утверждённые макеты):**
- `docs/superpowers/specs/mockups/01-main-chat-call.png` — главный экран (левая панель, активный звонок с сеткой вебкамер и локальной громкостью, лента чата, сворачиваемая правая панель участников, всплывающий входящий DM-звонок).
- `docs/superpowers/specs/mockups/02-auth-login.png` — экран входа (быстрый вход по нику и логин/пароль).
- `docs/superpowers/specs/mockups/03-settings-admin.png` — модальное окно настроек (Аудио/Видео и вкладка Админ).

**Правила стиля UI:**
- Иконки интерфейса — исключительно монохромные векторные stroke-иконки набора `rriter` (`rudis-text`, сетка `24×24`, контур `1.6px`); эмодзи в кнопках/панелях интерфейса запрещены (эмодзи только в тексте сообщений и пилюлях реакций).
- Карточки, поля ввода, модальные окна и разделители используют спокойный нейтральный бордер (`palette::BORDER`); кнопки плоские без цветных неоновых обводок и градиентов (спокойные приглушённые зелёный/красный только на смысловых действиях «Принять» / «Выйти» / «Удалить»).
- Все координаты и бейзлайны текста округляются до целых пикселей (`AGENTS.md`); одно вычисление baseline для текста, выделения и курсора. В `rudis-desktop` цикл окна держит `ControlFlow::WaitUntil` только при активном видео/мигании курсора/таймере и возвращается в `ControlFlow::Wait` в простое.
- **Без пикселевымерятельства:** макеты задают композицию, иерархию, пропорции зон и визуальный язык; при реализации и ревью не тратить итерации на подгонку отдельных пикселей, если экран читаемый, выровненный, без обрезаний и наложений.

**Экраны:**
1. **Вход / Регистрация / Быстрый вход по нику:** URL сервера (живая проверка `GET /server/info`), 3 вкладки, инвайт-код, ник/логин/пароль, понятные ошибки.
2. **Основная раскладка:** левая колонка (~290 dp: поиск чатов, кнопки новый DM / группа, разделы Группы / Личные сообщения, бейджи непрочитанных и активного звонка, мини-бар активного голоса, профиль пользователя снизу с Mute/Deafen/Настройки); центр (шапка чата, сворачиваемая верхняя зона звонка или баннер группового звонка, лента сообщений с виртуализацией, reply-цитатами, `http`/`https`-ссылками, базовым форматированием `**` / `` ` `` / блоки кода, WebP-превью с ThumbHash и просмотром по клику, карточками файлов, реакциями и ховер-действиями строго по матрице прав 4.3, многострочное поле ввода с прикреплением файлов «Фото (WebP) / Как файл» и пикером эмодзи); сворачиваемая правая панель участников (~240 dp).
3. **Оверлеи и модалки:** входящий DM-звонок (`Принять`, `С камерой`, `Отклонить`), поиск по чату с переходом к сообщению (`around_seq`), создание DM/группы и управление участниками, окно **Настройки** (вкладки: *Профиль* с апгрейдом гостя в постоянный аккаунт, *Аудио и видео* с выбором устройств, VAD/PTT, ползунком порога и тестами, *Уведомления и трей*, и вкладка *Админ* строго при `me.is_admin == true`).

### 7.3. Обязательная визуальная и headless-приёмка

Все экраны и состояния покрываются автотестами в `rudis-headless` и рендерятся в PNG в **`2560x1440` при масштабе `1.333`** для визуальной проверки глазами (сравнение с макетами по композиции, стилю, читаемости и отсутствию сдвигов/обрезаний/наложений без пикселевымерятельства):
1. Экран входа (по нику, логин/пароль, ошибка).
2. Основное окно: пустой чат и заполненный чат (кириллица/латиница, код-блок, reply, реакции с эмодзи, WebP-превью, файл, непрочитанные, правая панель участников).
3. Активный звонок (сетка вебкамер/аватаров, рамка говорящего, поповер громкости) + баннер группового звонка + входящий DM-звонок.
4. Модалки: Настройки (Аудио/Видео + Админ), Поиск по чату, Пикер эмодзи.

---

## 8. Ранняя проба LiveKit (Risk-Retiring Probe — первый шаг плана)

Выполняется в Волне 0 до старта Трека D и закрывает 4 риска с жёсткими порогами:

- **Гипотеза:** `livekit 0.15.0` (`rustls-tls-webpki-roots`) + `nokhwa 0.10.11` собираются в workspace Rudis на Linux (и проходят CI check на Windows/macOS), держат idle RSS ≤ 80 МиБ, возвращают память после серии звонков + `trim_allocator()` в пределы `idle + 25 МиБ`, и обеспечивают громкость собеседников 0–200% + VAD-порог.
- **Замеры на локальном `livekit-server` (Docker) с 2 участниками:**
  1. Сборка и размер stripped release-бинаря с `rtc` vs `--no-default-features`; время инкрементальной пересборки `rudis-ui` (цель: 0 с линковки WebRTC).
  2. RSS/CPU (`measure_rss.py` с чистым `RUDIS_APP_ROOT`): до звонка, во время аудио+видео звонка, и через 30 с после 3 циклов вход→выход + `trim_allocator()` + `DrawList::shrink_transient_buffers()`.
  3. Проверка `PlatformAudio` в `livekit 0.15`: per-track gain `0..=2.0` (с soft-clip >1.0) и уровень микрофона для VAD. Если требуется откат на `cpal` + `AudioProcessingModule` — до старта Трека D фиксируется полный объём аудиомикшера (ресемплинг 48 кГц, soft-clip, reverse-stream AEC3 + `set_stream_delay_ms`, `libasound2-dev` и macOS deployment target).
  4. Проверка захвата вебкамеры (или синтетического I420 в headless-среде) → `NativeVideoSource` → LiveKit → `NativeVideoStream` → `tex_sub_image_2d` RGBA; фиксация выбранного видеокодека (HW vs SW fallback) и p95 задержки аудио в локальной сети.
- **Порог Go / Fallback:**
  - Если post-call RSS ≤ `idle + 25 МиБ` и CPU ~0% → **O1** (in-process `rudis-rtc`).
  - Если `libwebrtc` удерживает > `+25 МиБ` или фоновые потоки CPU после выхода → активируем **O2** (`rudis-media-worker` через `rudis-platform::ManagedChild`: control IPC по stdio/socket + видеокадры через shared-memory ring-buffer, НЕ pipe + упаковка второго бинаря в `build_windows.py`/`build_macos.py`, при сохранении неизменных `rudis-core`, `rudis-ui` и `rudis-server`).

---

## 9. Развёртывание на `homesrv`, упаковка и CI

### 9.1. Шаблон развёртывания `deploy/homesrv/`

Готовые шаблоны (без секретов в git) под Incus-контейнер `rudis` (`10.10.10.16`, Docker nesting — по единому стандарту `homesrv`):

- **`deploy/homesrv/docker-compose.yml`:** фиксированная bridge-сеть Compose `172.28.0.0/24` (шлюз `172.28.0.1`):
  - `postgres` (`postgres:17-alpine`, bridge-сеть `172.28.0.0/24`, volume `pgdata`, healthcheck, без публикации портов наружу).
  - `rudis-server` (bridge-сеть `172.28.0.0/24`, слушает `0.0.0.0:3000` только внутри сети, внутренний webhook-порт `127.0.0.1:3001:3001` только на loopback Incus, `extra_hosts: ["host.docker.internal:host-gateway"]` для доступа к `LIVEKIT_INTERNAL_URL=http://host.docker.internal:7880`, volume `attachments`, env `RUDIS_MASTER_SECRET`, `TRUSTED_PROXY_CIDRS=172.28.0.0/24`, `LIVEKIT_PUBLIC_URL=wss://<chat-domain>/livekit`).
  - `openresty` (bridge-сеть `172.28.0.0/24`, публикует порты строго на `10.10.10.16:8080:8080` и `10.10.10.16:8443:8443`, `extra_hosts: ["host.docker.internal:host-gateway"]`; нативная поддержка `listen 8443 ssl proxy_protocol;` и `listen 8080 proxy_protocol;` с **`set_real_ip_from 172.28.0.0/24; set_real_ip_from 10.10.10.1/32; real_ip_header proxy_protocol;`**; отдача ACME HTTP-01 из общего webroot-volume для `<chat-domain>` и `turn.<domain>`; проксирует `/api/v1/*` → `http://rudis-server:3000` с `client_max_body_size 1g; proxy_request_buffering off;` и повышенными таймаутами на `/api/v1/chats/*/attachments`, WS-апгрейд на `/api/v1/ws`, и `/livekit/*` со стрипом префикса `/livekit/` → `http://host.docker.internal:7880/`; **`/var/run/docker.sock` в `openresty` строго не монтируется**).
  - `livekit` (`livekit/livekit-server:v1.14.1`, **`network_mode: host`** внутри Incus `10.10.10.16`, `port: 7880` привязан к шлюзу Compose-сети `172.28.0.1:7880` либо `0.0.0.0:7880` с закрытием `7880` фаерволом Incus для всего, кроме `172.28.0.0/24` и `127.0.0.1`, общий read-only volume для сертификата `turn.<domain>`).
- **`deploy/homesrv/livekit.yaml.example`:**
  - `port: 7880`, `webhook: { urls: ["http://127.0.0.1:3001/internal/livekit/webhook"], api_key: ... }` (проброс внутреннего порта `127.0.0.1:3001:3001` на `rudis-server` только на loopback Incus).
  - `rtc`: `udp_port: 7882`, `tcp_port: 7881`, `use_external_ip: false`, `node_ip: "<публичный статический IP>"`, **без** `port_range_start`/`port_range_end`.
  - `turn`: `enabled: true`, `domain: "turn.<домен>"`, `tls_port: 5349`, `external_tls: false`, `proxy_protocol: true`, `proxy_protocol_trusted_cidrs: ["10.10.10.1/32"]`, `cert_file: /etc/livekit/turn.crt`, `key_file: /etc/livekit/turn.key`.
- **ACME и обновление сертификата TURN (на хосте Incus `10.10.10.16`, без `docker.sock` в прокси):** выпуск и продление сертификатов `<chat-domain>` и `turn.<domain>` выполняет хостовый `certbot`/`acme.sh` (webroot-режим через общий volume с `openresty:8080`); deploy-hook **`deploy/homesrv/sync-turn-cert.sh`** запускается на хосте Incus (через `certbot` deploy-hook / systemd path/timer), атомарно обновляет сертификаты и перезапускает `openresty` / `livekit` при смене хэша файла. Первый выпуск сертификатов до старта `openresty:8443` и `livekit` описывается пошагово в `deploy/homesrv/README.md`.
- **`deploy/homesrv/haproxy-snippet.cfg`:**
  - HTTP `:80`: `Host` `<chat-domain>` и `turn.<domain>` → `10.10.10.16:8080 send-proxy-v2` (ACME HTTP-01 для обоих доменов).
  - HTTPS `:443` (`mode tcp`): SNI `<chat-domain>` → `10.10.10.16:8443 send-proxy-v2`; SNI `turn.<domain>` → `10.10.10.16:5349 send-proxy-v2` (LiveKit объявляет клиентам `turns:turn.<домен>:443?transport=tcp`).
  - Таймауты для `mode tcp`: `timeout server 1h` на бэкендах `rudis_https` и `rudis_turn` + явное повышение `timeout client 1h` на TCP-фронтенде `:443` `homesrv` (в `mode tcp` директива `timeout tunnel` не действует; совместимость с соседними SNI-сервисами фиксируется в `deploy/homesrv/README.md`), чтобы тихие TURN/TLS-соединения и долгие загрузки 100 МБ не рвались по 60-секундному таймауту HAProxy.
- **Памятка (`deploy/homesrv/README.md`):** проброс на домашнем роутере (`7882/udp`, `7881/tcp` → `homesrv`) + Incus `proxy` (`nat=true`) в `10.10.10.16` с сохранением номеров портов + проверка hairpin NAT из домашней сети.

### 9.2. Упаковка macOS/Windows и GitHub Actions CI (`.github/workflows/ci.yml`)

- **`scripts/build_macos.py`:** добавить `NSMicrophoneUsageDescription` и `NSCameraUsageDescription` в `Info.plist`, а также entitlements `com.apple.security.device.audio-input` и `com.apple.security.device.camera` (иначе macOS TCC немедленно завершает процесс `SIGABRT` при первом звонке), и покрыть проверкой в `--self-test`.
- **`.github/workflows/ci.yml`** (матрица `ubuntu-24.04`, `windows-latest`, `macos-latest`, Rust `>= 1.92`, кэш Cargo + кэш prebuilt `webrtc-sys-build`):
  - **Linux (`ubuntu-24.04`):** подключение репозитория `apt.llvm.org` (или `llvm.sh 21`) для установки `clang-21` / `libclang-21-dev` с `CC=clang-21 CXX=clang++-21` для `webrtc-sys` + системные пакеты (`libglib2.0-dev`, `libjpeg-turbo8-dev`, `pkg-config`, `libasound2-dev`, `libegl1`, `libgl1-mesa-dri`), сервис-контейнер `postgres:17`; прогон `make fmt-check`, `make check`, `make clippy`, `make test`, `make test-server-db`, `LIBGL_ALWAYS_SOFTWARE=1 make headless-smoke`.
  - **Windows (`windows-latest`):** `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets`, `cargo test --workspace` (после `cfg(target_os = "linux")` в `rudis-headless/src/egl.rs` и на EGL-рендер тестах + `std::env::temp_dir()`), `python3 scripts/build_windows.py --self-test`.
  - **macOS (`macos-latest`):** `cargo check --workspace --all-targets`, `cargo clippy --workspace --all-targets`, `cargo test --workspace` (после `cfg(target_os = "linux")` на EGL-тестах `rudis-headless`), `python3 scripts/build_macos.py --self-test`.

---

## 10. Тестирование и критерии готовности (DoD Этапа 1)

1. **Контрактные и юнит-тесты:** `rudis-proto` (сериализация, канонизация, `is_single_emoji_cluster`, граничные ошибки), `rudis-core` (reconnect/backoff, per-chat sync, `outbox` дедупликация, `refresh`-mutex, unread, call FSM, logout cleanup), `rudis-text` (hit-test, встроенные спрайты эмодзи, fallback), `rudis-media` (PNG/JPEG/WebP/JXL decode + EXIF + ThumbHash).
2. **Интеграционные тесты сервера (`make test-server-db` + Docker Postgres):** полный цикл auth (register, guest, upgrade, refresh grace 30s и отзыв при повторном использовании, инвайт-транзакция, rate-limit, RBAC-матрица, last-admin guardrail), DM/group/re-add/messages/idempotent retry с вложениями/replies/reactions/search/`around_seq`, потоковое WebP-сжатие (включая прозрачный PNG и EXIF) + raw file + проверка прав и GC сирот, call FSM (ringing race, glare, accept/decline/timeout reconciler, webhook, group join/leave, kick), WebSocket per-chat sync без MVCC-дыр и офлайн-кик.
3. **Headless UI и визуальная приёмка:** автотесты сценариев в `rudis-headless` + визуальный просмотр всех PNG (`2560x1440` при `1.333`) глазами против утверждённых макетов (композиция, стиль `rriter`-иконок, читаемость, отсутствие сдвигов/обрезаний/наложений).
4. **Живая проверка звонка и деградации сети:** два клиента в локальном `rudis-server` + `livekit-server` (аудио + видео + mute/deafen/громкость/VAD/PTT + переподключение и принудительный TURN/TLS).
5. **Бюджеты и жёсткие гейты:** `make fmt-check`, `make check`, `make clippy`, `make test`, `make test-server-db` зелёные; `make rss` (с чистым `RUDIS_APP_ROOT`) и post-call RSS в бюджете; `ci.yml` и `--self-test` скриптов упаковки валидны.

---

## 11. Сверх просьбы (опционально — на решение пользователя на Design Gate)

Элементы ниже **не включены** в обязательное ядро спеки и выносятся на выбор пользователя на Design Gate (их отсутствие не несёт риска для безопасности, прав или целостности данных):

1. **PipeWire XDG Camera Portal backend на Linux** (`pipewire 0.10` + Camera Portal в дополнение к `nokhwa` V4L2 — нужен для песочниц Flatpak или окружений без прямого `/dev/video*`).
2. **Поддержка HTTP `Range` (докачка) в `GET /attachments/{id}`** (удобно для докачки файлов ~100 МБ при обрыве мобильной сети).
3. **Скрипт резервного копирования Postgres и вложений `rudis`** для подключения к существующему `pg-backup` на `homesrv`.
4. **Автотест сетевой деградации через `tc netem`** (автоматический прогон аудио/видео под синтетическими 5% потерь и 80 мс джиттера на локальном loopback).
5. **Поддержка домашней локалки без hairpin NAT (`advertise_internal_ip` / split-horizon DNS)** — проверяется при реальном деплое на домашний роутер и включается флагом конфига `livekit.yaml` без правок кода.
