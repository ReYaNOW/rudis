# Rudis — Спека Этапа 2 (Трек 1): Демонстрация экрана со звуком приложений и глобальные хоткеи

**Дата:** 2026-12-31
**Ветка / worktree:** `feat/stage2-screenshare-hotkeys` (`.worktrees/stage2-screenshare-hotkeys`)
**Охват:** `rudis-platform`, `rudis-rtc`, `rudis-core`, `rudis-ui`, `rudis-desktop`, `rudis-headless`, `Cargo.toml`, `.github/workflows/{ci,release}.yml`. Без миграций БД и без изменений `rudis-server`.

---

## 1. Цель и инварианты

Добавить в Rudis два ключевых блока Этапа 2 для Windows, Linux (Wayland + X11) и macOS:
1. **Демонстрация экрана и окон со звуком приложения/игры** поверх существующих комнат LiveKit 0.15, с режимами качества `720p / 1080p` и `30 / 60 FPS`, приоритетом стабильной плавности и чёткости на плохих сетях (без провалов в слайдшоу и рассыпания в пиксели), пикером в стиле Vesktop и раскладкой звонка в стиле Discord (перетаскиваемая шторка, отдельные плитки демок, фокус-режим, полноэкранный просмотр).
2. **Глобальные хоткеи поверх игр** для 3 действий (**Push-to-Talk**, **Mute**, **Deafen**), полностью синхронизированные с кнопками панели звонка, со всеми модификаторами (`Ctrl`/`Alt`/`Shift`/`Super`) и боковыми кнопками мыши (`Mouse4`/`Mouse5` там, где позволяет ОС).

**Обязательные инварианты:**
- **Dormant media engine до звонка:** ни захват экрана, ни захват звука демки, ни LiveKit/PipeWire/WGC/SCStream не запускаются до входа в звонок и полностью освобождаются при остановке демки или выходе из звонка.
- **Нет `.unwrap()` / `.expect()` в продакшен-коде**; все ошибки захвата, аудио, прав доступа и хоткеев обрабатываются с явным статусом для пользователя, без крашей и бесконечных циклов перезапуска.
- **Граница платформы (`rudis-platform`):** системные API хоткеев, перечисление окон/экранов (где требуется на стороне UI), управление окном (fullscreen) и OS-специфичный FFI изолированы за `#[cfg]`-модулями `rudis-platform` и `rudis-rtc`; запрет `std::process::Command` / `std::env::{set_var,remove_var}` вне `rudis-platform` соблюдается строго.
- **Пиксельная стабильность UI и 240 FPS:** нет блокирующих вызовов и дискового I/O на render-потоке; буферы кадров переиспользуются; шторка и плитки используют округлённые координаты.
- **Изоляция звука и защита от эха:** при отказе изоляции звука конкретного приложения система **никогда** не переключается молча на общий системный микс (чтобы не пустить эхо голосов звонка и посторонние звуки).
- **Безопасный failsafe PTT:** при любой потере связи с бэкендом хоткеев, входе в режим переназначения клавиши, выходе из звонка или потере события отпускания микрофон PTT принудительно закрывается (`SetPttActive(false)`).

---

## 2. Принятые решения

| # | Вопрос | Решение |
|---|---|---|
| Q1 | Режимы звука демки и защита от эха | Три режима: `None` («Без звука»), `Application` («Звук приложения», по умолчанию для окна), `System` («Весь звук системы», по умолчанию для экрана). При сбое изоляции приложения останавливать только аудио-трек демки, сохранять видео и показывать пользователю неблокирующий баннер с явной кнопкой «Включить общий звук» (без молчаливого фолбэка). |
| Q2 | Раскладка звонка, шторка, сетка и фокус | Перетаскиваемая горизонтальная шторка между панелью звонка и чатом (высота сохраняется в `settings.json`). В сетке звонка отдельные плитки для участников (аватар/вебка) и отдельные плитки для каждой активной демки (бейджи `720p 60 FPS` + `В ЭФИРЕ`, масштабирование `contain` без обрезки краёв). Клик по любой плитке открывает крупный фокус-режим с лентой миниатюр снизу, переключением между плитками, кнопкой «На весь экран» и отдельным ползунком громкости именно звука демки. |
| Q3 | Набор глобальных хоткеев поверх игр | Ровно 3 действия во вкладке Настроек «Горячие клавиши»: (1) Push-to-Talk (удержание), (2) Вкл/выкл микрофона (Mute), (3) Вкл/выкл звука (Deafen). Полная синхронизация с кнопками панели звонка. Поддержка всех модификаторов (`Ctrl`/`Alt`/`Shift`/`Super`) и `Mouse4`/`Mouse5` (где поддерживает ОС). |
| Q4 | Пикер демки и смена качества на лету | Модалка в стиле Vesktop при клике на «Экран»: выбор источника (вкладки «Окна» / «Экраны»; на Wayland — системный диалог портала), кнопки Разрешение (`720p` \| `1080p`), Частота кадров (`30 FPS` \| `60 FPS`), Тип контента (`Плавность (игры)` по умолчанию \| `Чёткость (текст)`), выпадающий список «Источник звука» + «Обновить», кнопка «Начать эфир». Смена разрешения, FPS, типа контента и режима звука на лету без остановки демки. |
| Q5 | Приоритет качества демки на плохом интернете | Стабильная плавность (без провалов FPS) и чёткость без рассыпания в пиксели важнее сверхнизкой задержки. В LiveKit 0.15 используется однослойная публикация (`simulcast: false`) + проактивная защита `FlexFEC` + выбор `DegradationPreference` по типу контента + адекватные битрейты. |
| Q6 | Синхронизация статуса демки без правок `rudis-server` | Статус активных демок в звонке (кто шарит, разрешение/FPS, наличие звука демки) выводится напрямую из LiveKit-публикаций `TrackSource::Screenshare` / `TrackSource::ScreenshareAudio` через `MediaEvent`, без добавления миграций БД и правок `rudis-server` (исключает рассинхрон и конфликты с другими треками). |

---

## 3. Архитектура демонстрации экрана (`rudis-rtc` + `rudis-core`)

### 3.1 Контракт видео-слотов и SHM-кольца

Расширяем `rudis_core::traits::VideoSlot`:
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VideoSlot {
    LocalPreview,
    Remote(Uuid),
    LocalScreen,
    RemoteScreen(Uuid),
}
```

В `crates/rudis-rtc/src/ipc.rs`:
- Добавляем константы `SLOT_KIND_LOCAL_SCREEN: u32 = 2` и `SLOT_KIND_REMOTE_SCREEN: u32 = 3` (сохраняя `SLOT_KIND_LOCAL = 0`, `SLOT_KIND_REMOTE = 1`).
- Увеличиваем дефолтные параметры `ShmVideoRing` при создании в `join_room_locked`:
  - `DEFAULT_SHM_SLOT_COUNT: u32 = 6` (до 6 одновременных кадров без взаимной перезаписи в поллинге; в пределах `MAX_SHM_SLOT_COUNT = 16`);
  - `DEFAULT_SHM_SLOT_CAPACITY: usize = 1920 * 1080 * 4` (1080p RGBA8 = `8_294_400` байт, в пределах `MAX_SHM_SLOT_CAPACITY` 4K).
  - Память выделяется только после `join_room` (dormant idle RSS = 0); страницы `mmap` не затрагиваются физически, пока не приходят видеокадры.
- **Защита от переполнения слота:** если входящий удалённый или локальный экранный кадр превышает `1920x1080` (например, внешний клиент отправил 1440p/4K), `media_worker` масштабирует его с сохранением пропорций в `<= 1920x1080` (чётные размеры) до записи в SHM, чтобы `write_frame` никогда не возвращал `FrameTooLarge`.

### 3.2 Параметры качества и LiveKit 0.15 кодирование

Новые типы в `rudis_core::traits` (сериализуемые, используемые в `CoreCommand`, `ClientSettingsView`, `WorkerCommand`):
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenResolution {
    P720,  // 1280x720 max bounding box (aspect-preserving, even dims)
    P1080, // 1920x1080 max bounding box (aspect-preserving, even dims)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenFrameRate {
    Fps30,
    Fps60,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenContentType {
    Smoothness, // по умолчанию: игры / динамика
    Clarity,    // текст / код / презентации
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ScreenAudioMode {
    None,
    /// Захват аудио конкретного приложения (по PID окна или выбранному потоку на Linux).
    Application {
        #[serde(default)]
        pid: Option<u32>,
        #[serde(default)]
        stream_id: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    /// Захват всего системного выхода (loopback).
    System,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShareConfig {
    pub source_id: String,
    pub source_kind: ScreenSourceKind, // Monitor | Window | WaylandPortal | Synthetic
    pub resolution: ScreenResolution,
    pub fps: ScreenFrameRate,
    pub content_type: ScreenContentType,
    pub audio_mode: ScreenAudioMode,
}
```

**Профиль публикации в LiveKit 0.15 (`media_worker.rs`):**
Проверено по исходникам `livekit-0.15.0/src/room/options.rs` и `libwebrtc-0.5.2/src/video_source.rs`:
- `NativeVideoSource::new(VideoResolution { width, height }, is_screencast)`:
  - `is_screencast = matches!(cfg.content_type, ScreenContentType::Clarity)`. Для `Smoothness` (игры) `is_screencast = false`, чтобы WebRTC не включал агрессивный троттлинг FPS под статичные слайды.
- `LocalVideoTrack::create_video_track("screen", RtcVideoSource::Native(video_source))`
- `TrackPublishOptions`:
  - `source: TrackSource::Screenshare`
  - `simulcast: false` — отключение simulcast обязательно для (а) активации `FlexFEC` (`livekit-0.15.0/src/room/options.rs:173-177`: libwebrtc не шлёт FlexFEC при simulcast), (б) отсутствия растраты 35–50% слабого исходящего канала на дублирующие слои.
  - `fec: FecProtection::minimum(FecProtectionLevel::Low)` — гарантирует ~15% ремонтных пакетов даже на внезапных всплесках потерь и адаптивно поднимает защиту при деградации канала, предотвращая макроблоки и зависания картинки.
  - `video_codec: VideoCodec::VP9` (на 30–35% эффективнее VP8 по битрейту — меньше пикселизации на плохом канале; если кодек/бэкенд недоступен на устройстве, автоматический откат на `VideoCodec::VP8`).
  - `video_encoder: VideoEncoderBackend::Auto`
  - `degradation_preference`:
    - `ScreenContentType::Smoothness` → `Some(DegradationPreference::MaintainFramerate)` (держит плавность FPS на плохом инете вместо провала в слайдшоу);
    - `ScreenContentType::Clarity` → `Some(DegradationPreference::MaintainResolution)` (держит чёткость шрифтов/интерфейса).
  - `video_encoding`:
    - `P720` + `Fps30`: `max_bitrate: 2_500_000`, `max_framerate: 30.0`
    - `P720` + `Fps60`: `max_bitrate: 4_000_000`, `max_framerate: 60.0`
    - `P1080` + `Fps30`: `max_bitrate: 4_500_000`, `max_framerate: 30.0`
    - `P1080` + `Fps60`: `max_bitrate: 7_500_000`, `max_framerate: 60.0`
- **Пайплайн кадров:**
  - Масштабирование к целевому bounding box (`<= 1280x720` или `<= 1920x1080`, с сохранением пропорций и чётными размерами) выполняется один раз на стороне захватчика перед конвертацией в I420.
  - Конвертация BGRA/RGBA → I420 через `livekit::webrtc::native::yuv_helper` (SIMD libyuv) без промежуточного буфера RGB24.
  - Очередь захвата глубиной 2 кадра с политикой вытеснения старого (`DropOldest`) и монотонным пейсером под целевой FPS — задержка не накапливается при перегрузке кодировщика.
  - Локальное превью пишется в SHM `VideoSlot::LocalScreen` с ограничением частоты обновления превью (до 30 FPS или целевой FPS, не блокируя отправку в WebRTC).

**Профиль аудио-трека демки:**
- `NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100)` (48 кГц, моно `i16`, кадры по 10 мс = 480 сэмплов — совместимо с текущим микшером без ломки голосовой подсистемы).
- `LocalAudioTrack::create_audio_track("screen-audio", RtcAudioSource::Native(audio_source))`
- `TrackPublishOptions`:
  - `source: TrackSource::ScreenshareAudio`
  - `dtx: false` (тихая игровая музыка/атмосфера не обрывается паузами DTX)
  - `red: true` (резервирование аудиопакетов на плохом инете)
  - `audio_encoding: Some(AudioEncoding { max_bitrate: 96_000 })`
- Аудио демки **не проходит** через микрофонный `VoiceGate` и не проходит через микрофонный APM (AEC/NS/AGC), чтобы не искажать игровой звук.

### 3.3 Подписка, разделение треков и громкость демки в `media_worker.rs`

Исправляется существующий баг `media_worker.rs:944-977` (где все треки пира складывались по `peer_id`, а отписка от видео очищала аудио-очереди):
- Все удалённые потоки и их `JoinHandle` хранятся в таблицах по ключу `TrackSid` (с сохранением `(peer_id, TrackSource)`).
- В `RoomEvent::TrackSubscribed { track, publication, participant }`:
  - `(TrackSource::Camera, RemoteTrack::Video(v))` → помпа в `VideoSlot::Remote(peer_id)`.
  - `(TrackSource::Screenshare, RemoteTrack::Video(v))` → помпа в `VideoSlot::RemoteScreen(peer_id)` + событие `WorkerEvent::RemoteScreenShareChanged { user_id: peer_id, active: true, width, height, fps }` (обновляется при смене разрешения кадра).
  - `(TrackSource::Microphone, RemoteTrack::Audio(a))` → очередь `voice_queues[(peer_id, sid)]`, усиление `peer_volumes[peer_id]`, обновляет `RemoteAudioLevel` / `SpeakingChanged`.
  - `(TrackSource::ScreenshareAudio, RemoteTrack::Audio(a))` → отдельная очередь `screen_audio_queues[(peer_id, sid)]`, отдельное усиление `screen_volumes[peer_id]` (по умолчанию `1.0`, диапазон `0.0..=2.0`), **не** обновляет `RemoteAudioLevel` / `SpeakingChanged` (зелёная рамка речи не горит от звука игры!), эмитит `WorkerEvent::RemoteScreenAudioChanged { user_id: peer_id, active: true }`.
  - `TrackSource::Unknown` → видео трактуется как `Camera` только если нет активного трека `Camera`, аудио — как `Microphone` (обратная совместимость), никогда не маскируется под `Screenshare`.
- В `RoomEvent::TrackUnsubscribed { publication, participant, .. }`:
  - Останавливается и удаляется **только** задача/очередь конкретного `publication.sid()`.
  - При отписке от `TrackSource::Screenshare` эмитится `RemoteScreenShareChanged { user_id, active: false, .. }`.
  - При отписке от `TrackSource::ScreenshareAudio` эмитится `RemoteScreenAudioChanged { user_id, active: false }`.
- В `audio_io.rs` (микшер рендера):
  - Сначала суммируются потоки `voice_queues` с `peer_volumes`, затем добавляются потоки `screen_audio_queues` с `screen_volumes`, затем общий `soft_clip` и `apm.process_reverse_stream` (чтобы AEC знал о звуке чужой демки в колонках и гасил эхо!).
  - Глобальный `deafened` заглушает и голос, и звук демки.

### 3.4 Новые команды/события IPC и смена качества на лету

В `WorkerCommand` (`crates/rudis-rtc/src/ipc.rs`):
- `StartScreenShare { config: ScreenShareConfig }`
- `UpdateScreenShare { resolution: ScreenResolution, fps: ScreenFrameRate, content_type: ScreenContentType, audio_mode: ScreenAudioMode }` — применяет изменения на лету без потери источника (для Wayland-портала удерживает открытую PipeWire-сессию и FD, меняя только параметры скейла/пейсера/публикации и аудио-захвата!).
- `StopScreenShare`
- `SetScreenShareVolume { user_id: Uuid, gain: f32 }`

В `WorkerEvent` (`crates/rudis-rtc/src/ipc.rs`) и `MediaEvent` (`crates/rudis-core/src/traits.rs`):
- `ScreenShareStarted { width: u32, height: u32, fps: u32, audio_active: bool }`
- `ScreenShareUpdated { width: u32, height: u32, fps: u32, audio_active: bool }`
- `ScreenShareStopped { reason: Option<String> }` (например, «Окно закрыто» или «Отменено пользователем» — UI сбрасывает локальный `screen_on` и при необходимости показывает toast)
- `ScreenAudioUnavailable { reason: String }` (видео продолжает идти, UI показывает баннер с кнопкой «Включить общий звук»)
- `RemoteScreenShareChanged { user_id: Uuid, active: bool, width: u32, height: u32, fps: u32 }`
- `RemoteScreenAudioChanged { user_id: Uuid, active: bool }`

**Генерационные токены и отмена гонок:**
- Каждому `StartScreenShare` / `UpdateScreenShare` присваивается монотонный `screen_gen: u64` и `CancellationToken`.
- Если пришёл `StopScreenShare`, `Leave` или новый `StartScreenShare` пока открыт системный диалог Wayland-портала или идёт активация WASAPI, старый токен отменяется, а поздний результат немедленно закрывает ресурсы (FD/COM/SCStream) и не публикует трек.

---

## 4. Платформенные бэкенды захвата экрана и звука

### 4.1 Общий интерфейс перечисления источников (`rudis-platform` / `rudis-rtc`)

```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenSourceKind {
    Monitor,
    Window,
    WaylandPortal,
    Synthetic,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenSourceInfo {
    pub id: String,
    pub kind: ScreenSourceKind,
    pub title: String,
    pub app_name: Option<String>,
    pub width: u32,
    pub height: u32,
    pub pid: Option<u32>,
    pub is_primary: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioAppSourceInfo {
    pub id: String,       // sink_input index или pid
    pub label: String,    // название приложения/игры
    pub pid: Option<u32>,
}
```
- Листинг источников (`list_screen_sources()`, `list_screen_audio_sources()`) выполняется **без спавна `media_worker`** (по аналогии с `list_cameras()`), асинхронно по команде `CoreCommand::RefreshScreenSources`, чтобы никогда не блокировать UI-поток.
- В headless / тестовой среде (`RUDIS_SYNTHETIC_MEDIA=1` или тест-конструктор) доступен источник `rudis:synthetic:screen` (`ScreenSourceKind::Synthetic`), выдающий детерминированный тестовый кадр с счётчиком и опциональный 440 Гц тон для `ScreenshareAudio`.

### 4.2 Windows (`#[cfg(windows)]`)
- **Захват видео:** `windows-capture = "=2.0.1"` (WGC, `IGraphicsCaptureItemInterop` для `HWND` и `HMONITOR`, `start_free_threaded`, корректный `Recreate` при resize, остановка и `Closed` при закрытии окна/потере устройства).
  - Перечисление мониторов (`EnumDisplayMonitors`) и видимых окон (`EnumWindows`, исключая свёрнутые/служебные/cloaked DWM-окна и оверлеи, с получением `pid` через `GetWindowThreadProcessId` и имени exe).
  - Если выбранное окно закрылось → поток захвата завершается и шлёт `ScreenShareStopped { reason: Some("Окно закрыто") }`.
- **Захват звука:** `wasapi = "0.29.0"` на выделенном COM-потоке (`MTA`):
  - `ScreenAudioMode::Application { pid: Some(pid), .. }`: `AudioClient::new_application_loopback_client(pid, true)` (захват дерева процессов цели — поддерживает лаунчер+игру в одном дереве), явный PCM-формат (48 кГц / float32 или s16 с даунмиксом в моно `i16`), учёт тишины и разрывов. При отказе активации/инициализации (например, Windows < 10 2004/20348 или защищённый процесс) — **без фолбэка на систему**, эмитится `ScreenAudioUnavailable`.
  - `ScreenAudioMode::System`: loopback выбранного (или дефолтного) render-устройства (`AUDCLNT_STREAMFLAGS_LOOPBACK`), с переоткрытием при смене устройства.

### 4.3 Linux (`#[cfg(target_os = "linux")]`)
- **Определение среды:** runtime-проверка `WAYLAND_DISPLAY` / `XDG_SESSION_TYPE == "wayland"` → Wayland-бэкенд; иначе при наличии `DISPLAY` → X11-бэкенд; иначе только синтетический/недоступно с понятным сообщением.
- **Wayland видео:** `ashpd = "0.14"` (features `screencast`, `global_shortcuts`, `tokio`) + `pipewire = "0.10"`:
  - В списке источников `list_screen_sources()` возвращает один элемент `ScreenSourceKind::WaylandPortal` («Выбор экрана или окна (Wayland)»), так как список окон на Wayland закрыт порталом.
  - При `StartScreenShare`: `Screencast::new()` → `create_session` → `select_sources(Monitor | Window, cursor_mode: Embedded)` → `start` (системный диалог композитора) → `open_pipe_wire_remote` → передаём FD в `pipewire::context::Context::connect_fd` и подключаемся к `stream.pipe_wire_node_id()` (или `target.object` serial).
  - Используем CPU-буферы (`MemFd`/`MemPtr`, формат `BGRx`/`BGRA`/`RGBx`/`RGBA`), без хрупкого DMA-BUF.
  - При `UpdateScreenShare` (смена 720p/1080p, 30/60 FPS, `Smoothness`/`Clarity`) открытая PipeWire-сессия сохраняется (пользователю не приходится заново проходить системный диалог!), обновляется только скейлинг/пейсинг и параметры публикации!
  - Обрабатываем отмену диалога (`ResponseError::Cancelled` → `ScreenShareStopped { reason: None }`) и сигнал `Closed` от портала.
  - В `.github/workflows/ci.yml` и `.github/workflows/release.yml` добавляются `libpipewire-0.3-dev libspa-0.2-dev`.
- **X11 видео:** `x11rb = "0.13"` (`shm`, `composite`, `randr`, `xinput`):
  - Мониторы через RandR CRTC; окна через `_NET_CLIENT_LIST` + `_NET_WM_PID` + `_NET_WM_NAME`/`WM_NAME`.
  - Монитор захватывается через MIT-SHM `GetImage` по региону root-окна; окно — через `Composite::name_window_pixmap` (с проверкой редиректа и обработкой `ConfigureNotify`/unmap/destroy) + MIT-SHM `GetImage`.
- **Linux звук демки (Wayland и X11):** расширение существующего динамически загружаемого `libpulse.so.0` (`crates/rudis-rtc/src/pulse_linux/`):
  - Фильтр микрофонов (`build_source_devices` / `PulseRecordStream::start`) **остаётся нетронутым** (мониторы никогда не попадут в список микрофонов).
  - Добавляем отдельный API `list_audio_app_streams()` (`pa_context_get_sink_input_info_list` → `(index, application.name, application.process.id, sink_index)`) и `PulseMonitorStream::start_for_sink_input(sink_input_idx)` / `start_for_sink_monitor(sink_name)`.
  - Для `ScreenAudioMode::Application`: вызов `pa_stream_set_monitor_stream(stream, sink_input_index)` строго **до** `pa_stream_connect_record` на мониторе соответствующего sink (работает и на PulseAudio, и на `pipewire-pulse`). Если у окна нет PID (Wayland), пользователь выбирает конкретное приложение прямо из выпадающего списка «Источник звука» в пикере! При исчезновении `sink_input` поток корректно завершается с `ScreenAudioUnavailable` (без перехода на общий микс).
  - Для `ScreenAudioMode::System`: запись с `.monitor`-источника активного (или дефолтного) sink.

### 4.4 macOS (`#[cfg(target_os = "macos")]`)
- **Видео и звук:** `objc2-screen-capture-kit = "0.3"` (чистый Rust/ObjC2 без Swift-моста, совместим с текущим `scripts/build_macos.py`, weak/runtime-проверка версии ОС: видео с macOS 12.3+, звук с macOS 13.0+).
  - `SCShareableContent` для перечисления дисплеев и окон (с `owningApplication.processID` и названием).
  - `SCContentFilter` (`desktopIndependentWindow` для окна, `display` с `excludingApplications` для монитора) + `SCStreamConfiguration` (`width`, `height`, `minimumFrameInterval`, `queueDepth = 3`, `capturesAudio`, `excludesCurrentProcessAudio = true` — автоматическая защита от эха самого Rudis!).
  - В `SCStreamOutput` отдельные обработчики `.screen` (`CMSampleBuffer` → BGRA → I420) и `.audio` (`CMSampleBuffer` → f32/s16 → 48 kHz mono `i16`).
  - Проверка разрешения Screen Recording: при отказе TCC — понятная ошибка в UI с подсказкой открыть «Системные настройки → Конфиденциальность → Запись экрана», без цикла перезапуска. На macOS < 13 при выборе звука — видео работает, аудио возвращает `ScreenAudioUnavailable`.

---

## 5. Глобальные хоткеи поверх игр (`rudis-platform` + `rudis-core` + `rudis-desktop` + `rudis-ui`)

### 5.1 Модель данных и персистенция

Новые типы в `rudis_core::traits` / `rudis_platform::hotkeys`:
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlobalHotkeyAction {
    PushToTalk,
    ToggleMute,
    ToggleDeafen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyModifiers {
    // сериализуется как поля ctrl/alt/shift/super_key
}
// Фактическая структура:
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModifierSet {
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub shift: bool,
    #[serde(default)]
    pub super_key: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HotkeyBinding {
    /// Канонический код клавиши ("KeyV", "Space", "F9", "Backquote", "Mouse4", "Mouse5", "Key(<code>)").
    pub key: String,
    #[serde(default)]
    pub modifiers: ModifierSet,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalHotkeysConfig {
    pub push_to_talk: Option<HotkeyBinding>, // default: Some("KeyV", no mods)
    pub toggle_mute: Option<HotkeyBinding>,  // default: None (или локальный M если не задано глобально? Нет: default Some("KeyM") только в фокусе, глобально по умолчанию None чтобы не перехватывать букву M в играх!)
    pub toggle_deafen: Option<HotkeyBinding>, // default: None
}
```
**Критичный UX-инвариант по дефолтам:**
- `push_to_talk` мигрирует из существующего `ClientSettingsView.ptt_key` (по умолчанию `KeyV`, без модификаторов — перехватывается глобально **только** когда активен звонок в режиме `VoiceMode::PushToTalk`, чтобы не мешать печатать букву `V` вне звонка или в режиме VAD!).
- `toggle_mute` и `toggle_deafen` по умолчанию `None` (не назначены глобально, чтобы не ломать клавиши в играх без согласия пользователя; при этом в фокусе окна прежний `M` продолжает работать, если `toggle_mute` не назначен, или по назначенному биндингу).
- **Обратная совместимость `settings.json`:** старое поле `ptt_key: String` сохраняется с `#[serde(default)]` и при загрузке, если `hotkeys` отсутствует в JSON, инициализирует `hotkeys.push_to_talk = parse_legacy_binding(&ptt_key)`. При сохранении `ptt_key` синхронизируется с `hotkeys.push_to_talk`.

### 5.2 Контракт событий и защита от двойного срабатывания

В `rudis-platform::hotkeys`:
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GlobalHotkeyEvent {
    Pressed(GlobalHotkeyAction),
    Released(GlobalHotkeyAction),
    BackendStatusChanged(GlobalHotkeyBackendStatus),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum GlobalHotkeyBackendStatus {
    /// Глобальные хоткеи активны (Win hook / X11 XI2 / macOS CGEventTap / Wayland Portal).
    Active {
        backend: String,
        supports_mouse_buttons: bool,
        portal_managed: bool, // true на Wayland GlobalShortcuts (клавиши задаются в системном диалоге)
    },
    /// Требуется разрешение ОС (например, macOS Input Monitoring).
    PermissionRequired {
        backend: String,
        message: String,
    },
    /// Недоступно (headless / Wayland без GlobalShortcuts-портала) — работает только в фокусе окна.
    Unavailable {
        reason: String,
    },
}
```

**Диспетчеризация в `rudis-desktop/src/main.rs`:**
- Новый `DesktopUserEvent::GlobalHotkey(GlobalHotkeyEvent)` — пробрасывается в event loop через `EventLoopProxy` (по образцу `TrayWake`).
- При `GlobalHotkeyEvent::Pressed(action)` / `Released(action)`:
  - Если `ui.is_capturing_hotkey()` (пользователь сейчас в Настройках назначает клавишу) → **игнорируется** (и если PTT был зажат → принудительно `SetPttActive(false)`).
  - Если нет активного звонка → игнорируется (не дёргаем сервер и не меняем состояние вне звонка — кроме `ToggleMute`/`ToggleDeafen`, если пользователь в звонке; стоп: в Rudis `local_muted`/`local_deafened` существуют и до звонка, но глобальные хоткеи имеет смысл применять, когда есть активный звонок ИЛИ всегда? Для предсказуемости как в Discord: `ToggleMute` и `ToggleDeafen` работают и в звонке, и до звонка с синхронизацией кнопок/настроек, а `PushToTalk` — только при активном звонке в `VoiceMode::PushToTalk`!).
  - Диспатчится напрямую в `CoreRuntime` (в обход focus-guard `UiApp`):
    - `Pressed(PushToTalk)` → `CoreCommand::SetPttActive(true)`
    - `Released(PushToTalk)` → `CoreCommand::SetPttActive(false)`
    - `Pressed(ToggleMute)` → `CoreCommand::SetMuted(!snapshot.is_muted())` + звук mute/unmute
    - `Pressed(ToggleDeafen)` → `CoreCommand::SetDeafened(!snapshot.is_deafened())` + звук deafen/undeafen
  - **Синхронизация с панелью звонка:** `CoreRuntime` обновляет `AppState.local_muted` / `local_deafened` / `active_call.{muted,deafened}` и пушит новый `AppStateSnapshot` → кнопки на панели звонка, иконки на плитке и в сайдбаре обновляются мгновенно и идентично клику мышкой.
  - **Защита от двойного срабатывания в фокусе:** `UiApp` получает `global_hotkeys_active: bool` (для каждого назначенного действия). Если действие активно обслуживается глобальным бэкендом, `UiApp::handle_in_focus_hotkeys` пропускает его, исключая двойной toggle при фокусе окна Rudis.

### 5.3 Платформенные реализации в `rudis-platform/src/hotkeys/`

- **Windows (`windows_hotkeys.rs`):**
  - Выделенный поток с Win32 message loop, устанавливающий `SetWindowsHookExW(WH_KEYBOARD_LL)` и (при наличии `Mouse4`/`Mouse5` в биндингах) `SetWindowsHookExW(WH_MOUSE_LL)`.
  - Callback **никогда не блокируется**: сверяет `vkCode` / `mouseData` (`XBUTTON1`/`XBUTTON2`) с атомарным/быстрым снимком таблицы биндингов, обновляет битовую маску текущих модификаторов и зажатых клавиш, пушит событие в lock-free/mpsc канал и мгновенно вызывает `CallNextHookEx`.
  - PTT: срабатывает `Pressed`, когда полный аккорд (все модификаторы + основная клавиша) перешёл в нажатое состояние; `Released` — при отпускании **любого** элемента аккорда. Повтор (`auto-repeat`) отбрасывается.
  - Mute/Deafen: `Pressed` на фронте нажатия полного аккорда (без повтора).
  - При `Drop` или обновлении конфига — чистое снятие хуков (`UnhookWindowsHookEx` + `PostThreadMessageW(WM_QUIT)` + `join`), без утечки потоков.
  - UIPI: если игра запущена от Администратора, а Rudis — от обычного пользователя, Windows ограничивает доставку хуков (документируется подсказкой в Настройках; авто-повышение прав запрещено).
- **Linux X11 (`linux_x11_hotkeys.rs`):**
  - Выделенный поток с соединением `x11rb` и расширением XInput2 (`XI2 >= 2.1`): подписка на `RawKeyPress`, `RawKeyRelease`, `RawButtonPress`, `RawButtonRelease` (кнопки 8 и 9 = `Mouse4`/`Mouse5`) на root-окне.
  - Пассивное наблюдение (без `XGrabKey`), поэтому не конфликтует с играми, не крадёт клавиши у других программ и корректно видит отпускание клавиши PTT даже при активном pointer/keyboard grab игры.
  - Сопоставление keycode ↔ keysym через раскладку X11 (`GetKeyboardMapping`), отслеживание модификаторов и защита от автоповтора.
- **Linux Wayland (`linux_wayland_hotkeys.rs`):**
  - `ashpd::desktop::global_shortcuts::GlobalShortcuts`: `create_session` → `bind_shortcuts` для 3 действий (`push_to_talk`, `toggle_mute`, `toggle_deafen`) с подсказками `preferred_trigger` → подписка на потоки `receive_activated()` (`Pressed`) и `receive_deactivated()` (`Released`) + `receive_shortcuts_changed()`.
  - На Wayland итоговые комбинации и право перехвата поверх игр контролирует композитор (KDE/GNOME/Hyprland); в Настройках отображается статус `Wayland Portal` и кнопка **«Настроить в системе»** (вызывает `bind_shortcuts` заново) + актуальные триггеры, возвращённые порталом.
  - Если портал отсутствует/не поддерживается композитором → честный статус `Unavailable` и фолбэк на in-focus хоткеи.
- **macOS (`macos_hotkeys.rs`):**
  - Проверка `CGPreflightListenEventAccess()`. Если доступа нет → статус `PermissionRequired` и кнопка «Запросить доступ» в Настройках (вызывает `CGRequestListenEventAccess()` и перепроверяет).
  - При наличии доступа — выделенный поток с `CFRunLoop` и `CGEventTapCreate` (`kCGSessionEventTap`, `kCGHeadInsertEventTap`, `kCGEventTapOptionListenOnly`) для `keyDown`, `keyUp`, `flagsChanged`, `otherMouseDown`, `otherMouseUp` (кнопки 3 и 4 = `Mouse4`/`Mouse5`).
  - При `kCGEventTapDisabledByTimeout` / `DisabledByUserInput` → автоматический `CGEventTapEnable(tap, true)` + сброс зажатого PTT на всякий случай.
- **Headless / тесты:** детерминированный `HeadlessHotkeyBackend` с инъекцией событий для юнит- и интеграционных тестов `rudis-core` / `rudis-ui`.

---

## 6. UI и UX (`rudis-ui` + `rudis-desktop` + `rudis-text`)

### 6.1 Перетаскиваемая горизонтальная шторка панели звонка (Discord-стиль)
- В `ClientSettingsView` добавляется `call_panel_height_dp: Option<f32>` (с клампом в `sanitize_settings`, сохраняется в `settings.json`).
- В `UiApp` (раскладка центральной колонки при активном не-свёрнутом звонке):
  - Между нижней границей `call_panel` и верхней границей `chat_feed` располагается зона перетаскивания (splitter) высотой `6dp` (визуальная тонкая полоска + подсветка акцентом при hover/drag, курсор `NsResize`).
  - Перетаскивание плавно меняет высоту панели звонка в пределах `[200dp .. (content_h - 160dp).max(200dp)]`, отпускание мыши сохраняет значение в `ClientSettingsView`.
  - В полноэкранном режиме демки панель звонка занимает `100%` центральной области (или всего окна, скрывая сайдбар и чат; `Esc` возвращает обычный вид).

### 6.2 Сетка звонка и фокус-режим (по скриншотам Discord)
- В `ActiveCallState` (`rudis-core/src/ui_contract.rs`):
  - `local_screen_share: Option<LocalScreenShareState>` (`width`, `height`, `fps`, `content_type`, `audio_mode`, `audio_active`, `audio_warning: Option<String>`).
  - В `CallParticipantView`:
    - `screen_sharing: bool`
    - `screen_width: u32`, `screen_height: u32`, `screen_fps: u32`
    - `screen_audio_active: bool`
    - `screen_local_volume: f32` (из `settings.screen_volumes`, по умолчанию `1.0`)
- **Единый список плиток звонка (`CallTile`):**
  - `CallTile::Participant(Uuid)` — для каждого участника со статусом `Joined` (вебка с `cover`, либо аватар + имя + статусы mute/deafen/speaking).
  - `CallTile::ScreenShare { user_id: Uuid, is_local: bool }` — отдельная плитка для каждой активной демки (локальной и удалённых).
  - Оформление плитки демки:
    - Кадр рисуется в режиме **`contain`** (сохранение соотношения сторон, тёмный фон по краям — края экрана/интерфейса игры никогда не обрезаются!).
    - Сверху справа компактные бейджи: `720p 60 FPS` (или `1080p 30 FPS`) + красный бейдж **`В ЭФИРЕ`**.
    - Снизу слева: иконка монитора + имя автора (`NOOB`).
    - Для удалённой демки со звуком: снизу справа кнопка громкости звука демки (`🔊 100%`), открывающая поповер громкости именно для `SetScreenShareVolume` (отдельно от громкости голоса того же участника).
- **Режимы отображения (`CallViewMode`):**
  - `Grid` (по умолчанию): адаптивная сетка всех `CallTile` (участники + демки).
  - `Focus(CallTile)` — включается кликом по любой плитке (демке или участнику):
    - Верхняя строка: `Экран <Имя>` (или `<Имя>`) слева, `720p 60 FPS` + `В ЭФИРЕ` + кнопки «Сетка» и «На весь экран» справа.
    - Главная сцена (80–85% высоты сетки) с выбранной плиткой (`contain` для демки).
    - Горизонтальная лента миниатюр всех остальных плиток снизу (с кнопкой скрыть/показать ленту; клик по миниатюре переключает фокус на неё; повторный клик по активной миниатюре или кнопке «Сетка» возвращает в `Grid`).
    - Если сфокусированная демка завершилась → автоматический возврат в `Grid` (или переключение на другую активную демку).
  - `Fullscreen` toggle (кнопка в углу фокус-сцены / верхней шапке): разворачивает сцену на всю область окна Rudis (и при желании на полный экран окна через `WindowHost`), `Esc` выходит из полноэкранного режима обратно в `Focus`.
- **Панель кнопок звонка:**
  - Новая кнопка `CallButton::ScreenShare` с иконкой монитора (добавляется векторная иконка `monitor` в `crates/rudis-text/src/icons/icons.txt`).
  - Неактивна → подпись «Экран», клик открывает `ScreenSharePickerModal`.
  - Активна → акцентная/зелёная подсветка «Экран ●», клик открывает компактное меню управления активным эфиром (**Изменить качество / звук** → открывает пикер в режиме обновления на лету, либо **Остановить эфир**).
- **Баннер предупреждения звука демки:** если при активной демке `audio_warning.is_some()`, над панелью кнопок звонка рисуется компактная янтарная полоска с причиной и кнопкой **«Включить общий звук»** (шлёт `UpdateScreenShare` с `ScreenAudioMode::System`) + крестик скрытия.

### 6.3 Модалка выбора демки (`ScreenSharePickerModal`, в стиле Vesktop)
- Открывается по клику на кнопку «Экран» в звонке (и в режиме «Настройки эфира» при уже запущенной демке).
- Содержимое:
  1. Заголовок «Демонстрация экрана» + крестик закрытия (`Esc` закрывает модалку).
  2. Выбор источника (только при новом запуске; при изменении на лету показывает текущий источник):
     - На Windows / X11 / macOS: вкладки **«Окна»** | **«Экраны»** + прокручиваемый список источников (название + приложение/разрешение) + кнопка «Обновить».
     - На Linux Wayland: информационная карточка «После нажатия „Начать эфир“ откроется системное окно выбора экрана или окна Wayland».
  3. Секция «Параметры эфира»:
     - **Разрешение:** сегментированные кнопки `720p` | `1080p`.
     - **Частота кадров:** сегментированные кнопки `30 FPS` | `60 FPS`.
     - **Тип контента:** сегментированные кнопки `Плавность (игры)` | `Чёткость (текст)` + короткая подсказка под ними (как в Vesktop).
     - **Источник звука:** выпадающий список (`Без звука`, `Звук приложения`, `Весь звук системы`, а на Linux дополнительно список обнаруженных аудиопотоков приложений) + кнопка «Обновить».
  4. Нижний ряд кнопок: `Отмена` и акцентная **`Начать эфир`** (или **`Применить`** при смене на лету).
- Последние выбранные `resolution`, `fps`, `content_type` запоминаются в `ClientSettingsView` (`screen_share_defaults`).

### 6.4 Вкладка Настроек «Горячие клавиши» (`SettingsTab::Hotkeys`)
- Новая вкладка `SettingsTab::Hotkeys` («Горячие клавиши») в `settings_modal.rs`.
- Верхняя карточка статуса глобальных хоткеев:
  - Зелёный статус `Активны поверх игр (<backend>)` — либо янтарный статус при `PermissionRequired` (с кнопкой «Запросить доступ») / `Unavailable` («Работают только в фокусе окна»).
  - На Wayland с порталом — статус `Управляются системой (Wayland Portal)` + кнопка «Настроить в системе».
- Список из 3 действий:
  1. **Push-to-Talk (удержание)** — кнопка назначения клавиши (с показом `Ctrl + Mouse4` / `V` и т.д.).
  2. **Вкл/выкл микрофона (Mute)** — кнопка назначения + кнопка «Очистить».
  3. **Вкл/выкл звука (Deafen)** — кнопка назначения + кнопка «Очистить».
- Режим записи сочетания:
  - При клике на кнопку назначения `SettingsModal` переходит в `capturing_hotkey: Option<GlobalHotkeyAction>` (на время захвата глобальные хоткеи ставятся на паузу, чтобы не сработали в момент нажатия).
  - Принимает клавишу с любыми зажатыми модификаторами (`Ctrl`/`Alt`/`Shift`/`Super`) ИЛИ боковую кнопку мыши `Mouse4`/`Mouse5` (с модификаторами или без).
  - `Esc` отменяет запись без изменений; выбор уже занятого другим действием сочетания показывает короткое предупреждение и не сохраняет дубль.
- На вкладке `AudioVideo` строка PTT остаётся синхронизированной с `hotkeys.push_to_talk` (единый источник правды).

---

## 7. Сверх просьбы (опционально)

Сверх просьбы пользователя ничего в тело спеки не добавлено. Все пункты — строго запрошенное ядро (Q1–Q6) и обязательные инварианты безопасности/совместимости.

---

## 8. Стратегия тестирования и визуальной верификации

1. **Юнит- и интеграционные тесты (headless Linux CI):**
   - `rudis-rtc`: SHM-кольцо 1080p + 4 вида слотов (`LocalPreview`, `Remote`, `LocalScreen`, `RemoteScreen`); даунскейл >1080p до записи в SHM; генератор `rudis:synthetic:screen` (видео + аудио); профили `TrackPublishOptions` (`simulcast=false`, `FlexFEC`, `DegradationPreference`, битрейты 720p30/720p60/1080p30/1080p60); разделение удалённых треков по `TrackSid` и `TrackSource` (отписка от видео не убивает аудио; `ScreenshareAudio` не триггерит `SpeakingChanged`; независимый `screen_volume` и общий `deafened`); отказ аудио-изоляции без молчаливого фолбэка на системный микс; негативные тесты на невалидные/повреждённые IPC-команды, нулевые размеры, гонки start/stop/leave.
   - `rudis-platform`: парсинг/сериализация `HotkeyBinding` (модификаторы, `Mouse4`/`Mouse5`, миграция из legacy `ptt_key`), логика аккорда PTT (полный аккорд на нажатие, отпускание любого элемента, игнор auto-repeat, failsafe reset), headless-бэкенд хоткеев, валидация листинга источников.
   - `rudis-core`: FSM-переходы демки (start/update/stop, `ScreenAudioUnavailable`, remote screen share/audio события), глобальные хоткеи (синхронизация `Mute`/`Deafen`/`PTT` с `AppStateSnapshot`), персистенция `call_panel_height_dp` и `hotkeys`.
   - `rudis-ui`: тесты перетаскивания шторки, сетки с отдельными плитками демки, переключения `Grid ↔ Focus ↔ Fullscreen`, поповера громкости демки, модалки `ScreenSharePickerModal` (выбор 720/1080, 30/60, Smoothness/Clarity, AudioMode, смена на лету), вкладки `SettingsTab::Hotkeys` (захват модификаторов/Mouse4, отмена `Esc`, очистка, защита от дублей, защита от двойного срабатывания при активном глобальном бэкенде).
2. **Визуальная проверка (`rudis-headless`, `2560x1440` scale `1.333`, осмотр PNG глазами):**
   - Сетка звонка с участниками + отдельной плиткой демки (`720p 60 FPS`, `В ЭФИРЕ`, `contain` без обрезки) + шторкой (обычная и перетянутая высота).
   - Фокус-режим демки с лентой миниатюр снизу, баннером предупреждения звука и открытым поповером громкости демки.
   - Полноэкранный режим демки.
   - Открытая модалка `ScreenSharePickerModal` (режим выбора источника и режим смены качества на лету).
   - Вкладка Настроек «Горячие клавиши» (заполненные биндинги с модификаторами/`Mouse4`, статус бэкенда, режим захвата клавиши).
3. **Кроссплатформенная сборка:** Linux проверяется локально + в CI; Windows и macOS `#[cfg]`-ветки — чистая компиляция и strict `clippy -D clippy::all` на CI `desktop-os`.
