# Rudis — Спека Этапа 2 (Трек 1): Демонстрация экрана со звуком приложений и глобальные хоткеи

**Дата:** 2026-12-31 (`rev3` — финальная после 3 кругов ревью `ds-high`, `consultant` и `consultant-astra`)
**Ветка / worktree:** `feat/stage2-screenshare-hotkeys` (`.worktrees/stage2-screenshare-hotkeys`)
**Охват:** `rudis-platform`, `rudis-rtc`, `rudis-core`, `rudis-ui`, `rudis-desktop`, `rudis-text`, `rudis-headless`, `Cargo.toml`, `.github/workflows/{ci,release}.yml`, `scripts/build_macos.py`. Без миграций БД и без изменений `rudis-server`.

---

## 1. Цель и инварианты

Добавить в Rudis два блока Этапа 2 для Windows, Linux (Wayland + X11) и macOS:
1. **Демонстрация экрана и окон со звуком приложения/игры** поверх существующих комнат LiveKit 0.15, с режимами качества `720p / 1080p` и `30 / 60 FPS`, приоритетом стабильной плавности и чёткости на плохих сетях, пикером в стиле Vesktop и раскладкой звонка в стиле Discord (перетаскиваемая шторка, отдельные плитки демок, фокус-режим, полноэкранный просмотр).
2. **Глобальные хоткеи поверх игр** для 3 действий (**Push-to-Talk**, **Mute**, **Deafen**), синхронизированные с кнопками панели звонка, со всеми модификаторами (`Ctrl`/`Alt`/`Shift`/`Super`) и боковыми кнопками мыши (`Mouse4`/`Mouse5` там, где позволяет ОС).

**Обязательные инварианты:**
- **Dormant media engine до звонка:** захват экрана, захват звука демки и LiveKit/PipeWire/WGC/SCStream не запускаются до входа в звонок и полностью освобождаются при остановке демки или выходе из звонка. `rudis-server` и `rudis-desktop --no-default-features` не линкуются с захватными/десктопными системными библиотеками.
- **Нет `.unwrap()` / `.expect()` в продакшен-коде**; все ошибки захвата, аудио, прав доступа и хоткеев обрабатываются явно без паник и циклов перезапуска.
- **Граница платформы (`rudis-platform`) и граф зависимостей:** `rudis-core` не зависит от `rudis-platform`, `winit`, `glow` или `livekit`, а `rudis-platform` не зависит от `rudis-core`. Все сериализуемые POD-типы (настройки, `VideoSlot`, `ScreenShare*`, `Hotkey*`, `GlobalHotkeyBackendStatus`) определены в `rudis-core::traits`; в `rudis-platform::hotkeys` живут самодостаточные зеркальные типы (`PlatformHotkey*`) и все OS-таблицы маппинга; `rudis-desktop/src/hotkeys_bridge.rs` выполняет `1:1` трансляцию `PlatformHotkey*` ↔ `rudis-core` и `winit::keyboard::PhysicalKey` ↔ `HotkeyKey`.
- **Пиксельная стабильность, 240 FPS и лимит 1500 строк на файл:** нет блокирующих вызовов и дискового I/O на render-потоке; буферы переиспользуются; новый функционал выносится в выделенные модули (`screen_share_picker.rs`, `settings_hotkeys_tab.rs`, `media_worker/screen_share.rs`, `screen_capture/`, `hotkeys/`, `hotkeys_bridge.rs`).
- **Защита от эха и приватность звука:** при отказе изоляции звука приложения система **никогда** не переключается молча на общий системный микс; в режиме `System` собственный вывод Rudis исключается, где это поддерживает ОС, а где ОС не позволяет исключить процесс (legacy PulseAudio / старая Windows), режим не выбирается по умолчанию и явно предупреждает о риске эха.
- **Безопасный failsafe PTT:** аварийный сброс PTT не трогает `VoiceMode::Vad`, обходит 150 мс hold-таймер `VoiceGate` и мгновенно закрывает микрофон.

---

## 2. Принятые решения

| # | Вопрос | Решение |
|---|---|---|
| Q1 | Режимы звука демки и защита от эха | Три режима: `None` («Без звука»), `Application` («Звук приложения», по умолчанию для окна), `System` («Весь звук системы», по умолчанию для экрана на Win10 20348+/Win11 и macOS 13+, где возможно исключение процесса Rudis; на Linux и старой Windows дефолт для экрана — `None`, а выбор `System` показывает предупреждение об эхе). При сбое изоляции приложения останавливать только аудио-трек демки, сохранять видео и показывать баннер с кнопкой «Включить общий звук» (без молчаливого фолбэка). |
| Q2 | Раскладка звонка, шторка, сетка и фокус | Перетаскиваемая горизонтальная шторка между панелью звонка и чатом (высота сохраняется в `settings.json`). В сетке звонка отдельные плитки для участников (аватар/вебка) и отдельные плитки для каждой активной демки (бейджи `720p 60 FPS` + `В ЭФИРЕ`, масштабирование `contain` без обрезки). Клик по любой плитке открывает фокус-режим с лентой миниатюр снизу, переключением между плитками, кнопкой «На весь экран» и отдельным ползунком громкости именно звука демки. |
| Q3 | Набор глобальных хоткеев поверх игр | Ровно 3 действия во вкладке Настроек «Горячие клавиши»: (1) Push-to-Talk (удержание), (2) Вкл/выкл микрофона (Mute), (3) Вкл/выкл звука (Deafen). Синхронизация с кнопками панели звонка. Поддержка всех модификаторов (`Ctrl`/`Alt`/`Shift`/`Super`) и `Mouse4`/`Mouse5` (где поддерживает ОС). |
| Q4 | Пикер демки и смена качества на лету | Модалка в стиле Vesktop при клике на «Экран»: выбор источника (вкладки «Окна» / «Экраны»; на Wayland — системный диалог портала), Разрешение (`720p` \| `1080p`), Частота кадров (`30 FPS` \| `60 FPS`), Тип контента (`Плавность (игры)` по умолчанию \| `Чёткость (текст)`), выпадающий список «Источник звука» + «Обновить», кнопка «Начать эфир». Смена параметров и звука на лету без потери источника и повторного открытия диалога Wayland. |
| Q5 | Приоритет качества демки на плохом интернете | Плавность и чёткость без рассыпания важнее сверхнизкой задержки: однослойная публикация (`simulcast: false`) + `FlexFEC` (`Adaptive` на аплинке и даунлинке) + аппаратный `H264` при наличии (иначе `VP8`, без CPU-перегруза программным `VP9` на 60 FPS) + `DegradationPreference` по типу контента. |
| Q6 | Синхронизация статуса демки без правок `rudis-server` | Статус активных демок (кто шарит, номинальный профиль из имени трека LiveKit, актуальное разрешение и наличие аудио) выводится напрямую из публикаций LiveKit `TrackSource::Screenshare` / `TrackSource::ScreenshareAudio`, без миграций БД и правок `rudis-server`. |
| Q7 | Поддержка X11 на Linux в релизной сборке | Включить X11 (`x11` feature `winit`/`glutin`) в дефолтные фичи Linux для `rudis-platform` и `rudis-desktop`, чтобы релизные сборки работали и на Wayland, и на X11 (CI уже ставит все X11 dev-пакеты). |
| Q8 | Итог Design Gate (опции §7 и форма поставки) | Утверждено ядро + **Опция 2** (бейдж `LIVE` / иконка монитора напротив участника с активной демкой в `sidebar_voice.rs`) + **Опция 3** (кодек/HW/битрейт демки в HUD качества связи + `NSScreenCaptureUsageDescription` в macOS `Info.plist`). Опция 1 (стерео-микшер) отложена. Поставка — 1 ветка `feat/stage2-screenshare-hotkeys`. |

---

## 3. Архитектура демонстрации экрана (`rudis-rtc` + `rudis-core`)

### 3.1 Контракт видео-слотов и `ShmVideoRing`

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
- Добавляем `SLOT_KIND_LOCAL_SCREEN: u32 = 2` и `SLOT_KIND_REMOTE_SCREEN: u32 = 3` (сохраняя `SLOT_KIND_LOCAL = 0`, `SLOT_KIND_REMOTE = 1`).
- Параметры `ShmVideoRing` при создании в `join_room_locked`:
  - `DEFAULT_SHM_SLOT_COUNT: u32 = 12` (в пределах `MAX_SHM_SLOT_COUNT = 16`, исключает вытеснение камер при 2+ демках 60 FPS);
  - `DEFAULT_SHM_SLOT_CAPACITY: usize = 1920 * 1080 * 4` (`8_294_400` байт sparse mmap; 0 физических страниц до появления видеокадров, idle RSS до звонка не меняется).
- **Устранение инверсии порядка и лишнего копирования в `read_new_frames`:**
  - Проход 1: прочитать только заголовки всех слотов `0..slot_count`, отсеять torn/невалидные и выбрать **строго максимальный `seq` для каждого уникального `VideoSlot`**. Для пропущенных устаревших слотов `last_read_seq[idx]` обновляется только при валидном заголовке (не на torn-слотах).
  - Проход 2: скопировать payload только для победивших слотов (по одному свежему кадру на `VideoSlot`, в порядке возрастания `seq`), обновляя `last_read_seq[idx]` победившего слота строго после успешной финальной проверки seqlock.
  - Копирование payload перевести исключительно на `AtomicU64` (8-байтовое выравнивание, вдвое меньше атомарных операций; при `payload_len % 8 != 0` последнее 8-байтовое слово дополняется нулями при записи и обрезается до `payload_len` при чтении — без смешивания `AtomicU64` и `AtomicU32` по одному адресу).
- **Защита от переполнения и бюджет CPU/памяти:**
  - Если входящий удалённый кадр превышает `1920x1080`, `media_worker` масштабирует его с сохранением пропорций в `<= 1920x1080` (чётные размеры) до записи в SHM.
  - Локальное превью `VideoSlot::LocalScreen` пишется в SHM с ограничением **`<= 1280x720 @ 30 FPS`** (независимо от того, что в LiveKit идёт 1080p60) — снижает трафик SHM и GL-аплоада в ~4.5 раза без потери качества для зрителей.
  - Конвертация цветов на обоих концах (`pump_remote_video_stream` и `screen_share.rs`) использует SIMD `libwebrtc::native::yuv_helper` (`argb_to_i420` / `abgr_to_i420` на отправке, `i420_to_abgr` на приёме; optional `libwebrtc = "0.5.2"` под `feature = "worker"`) с обязательным юнит-тестом порядка каналов R/G/B/A.
  - Интервал опроса `SHM_POLL_INTERVAL` в `rudis-rtc/src/lib.rs`: `4 ms` при активной демке 60 FPS (иначе `8 ms`).
  - В `rudis-desktop/src/main.rs`: `active_video_streaming()` включает `active_call.local_screen_share.is_some()` и любое `p.screen_sharing`; в `rudis-ui/src/lib.rs`: `active_video_slots()` включает `VideoSlot::LocalScreen` и `VideoSlot::RemoteScreen(p.user_id)`, вычищая неактивные слоты из `video_frames` и `VideoTexturePool`.

### 3.2 Параметры качества и профиль LiveKit 0.15

Типы в `rudis_core::traits`:
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScreenResolution {
    P720,  // bounding box <= 1280x720, aspect-preserving, even dims
    P1080, // bounding box <= 1920x1080, aspect-preserving, even dims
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
    Application {
        #[serde(default)]
        pid: Option<u32>,
        #[serde(default)]
        stream_id: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    System,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenShareConfig {
    pub source_id: String,
    pub source_kind: ScreenSourceKind,
    pub resolution: ScreenResolution,
    pub fps: ScreenFrameRate,
    pub content_type: ScreenContentType,
    pub audio_mode: ScreenAudioMode,
}
```

**Профиль публикации в LiveKit 0.15 (`media_worker/screen_share.rs`):**
- **Имя трека (контракт Q6 для номинального бейджа):** `"screen:720p30"`, `"screen:720p60"`, `"screen:1080p30"`, `"screen:1080p60"`. Приёмник парсит имя в `TrackSubscribed` и сразу знает номинальный `fps` и целевую высоту до прихода статистики, с fallback на сглаженное измерение фактического FPS (бакеты `15/30/60`, не чаще 1 раза в 2 с).
- **`NativeVideoSource::new(VideoResolution { width, height }, is_screencast)`:**
  - `is_screencast = matches!(cfg.content_type, ScreenContentType::Clarity)`.
- **Кодек (`C2` / `RTC-01`):**
  - Детерминированное правило: проверяем наличие аппаратного H264 через `PeerConnectionFactory::video_encoder_codecs(VideoEncoderBackend::Hardware)` (прямой `libwebrtc = "0.5.2"` под `feature = "worker"`). Если список содержит `H264` — публикуем `VideoCodec::H264` + `VideoEncoderBackend::Hardware` (LiveKit трактует `Hardware` как предпочтение с возможным внутренним откатом SDK; при явной ошибке публикации — откат на `VideoCodec::VP8` + `VideoEncoderBackend::Auto`); если аппаратный `H264` отсутствует — сразу выбираем `VideoCodec::VP8` + `VideoEncoderBackend::Auto` (программный `VP9` не форсируется на 60 FPS, чтобы не перегружать CPU поверх игр).
- **`TrackPublishOptions`:**
  - `source: TrackSource::Screenshare`
  - `simulcast: false` — сохраняет весь исходящий канал на основной поток и **разрешает FlexFEC** (`livekit-0.15.0/src/room/options.rs:173-177`).
  - `fec: FecProtection::adaptive()` — минимизирует оверхед на чистом канале и включает проактивную защиту FlexFEC при появлении потерь пакетов. На приёмной стороне для `TrackSource::Screenshare` также вызывается `publication.set_fec_protection(FecProtection::adaptive())` (требует включённого downstream FlexFEC на LiveKit SFU `homesrv` — проверяется при деплое).
  - `degradation_preference`:
    - `Smoothness` → `Some(DegradationPreference::MaintainFramerate)` (держит плавность FPS на плохом интернете; при сильной просадке канала допускает временное снижение разрешения вместо слайдшоу);
    - `Clarity` → `Some(DegradationPreference::MaintainResolution)` (держит чёткость шрифтов; при просадке канала допускает снижение FPS).
  - `video_encoding`:
    - `P720` + `Fps30`: `max_bitrate: 2_500_000`, `max_framerate: 30.0`
    - `P720` + `Fps60`: `max_bitrate: 4_000_000`, `max_framerate: 60.0`
    - `P1080` + `Fps30`: `max_bitrate: 4_500_000`, `max_framerate: 30.0`
    - `P1080` + `Fps60`: `max_bitrate: 7_500_000`, `max_framerate: 60.0`
- **Пайплайн кадров:** масштабирование в целевой bounding box (чётные размеры) → SIMD `yuv_helper` → `I420Buffer` → очередь `DropOldest` глубиной 2 кадра + монотонный пейсер под целевой FPS (проверяет `bool`-возврат `capture_frame`).

**Профиль аудио-трека демки (`ScreenshareAudio`):**
- `NativeAudioSource::new(AudioSourceOptions::default(), 48_000, 1, 100)` (48 кГц, моно `i16`, 480 сэмплов / 10 мс; стерео-источники во всех OS-бэкендах даунмиксятся как `0.5 * (L + R)`, правый канал не отбрасывается).
- `LocalAudioTrack::create_audio_track("screen-audio", RtcAudioSource::Native(audio_source))`
- `TrackPublishOptions { source: TrackSource::ScreenshareAudio, dtx: false, red: true, audio_encoding: Some(AudioEncoding { max_bitrate: 96_000 }), ..Default::default() }`.
- Аудио демки **не проходит** через микрофонный `VoiceGate` и микрофонный APM.

### 3.3 Разделение `CaptureSession` и `ScreenVideoPublisher` (`UpdateScreenShare` на лету, асинхронный запуск, реконнект)

1. **Асинхронный запуск без блокировки `select!` (`C5`):**
   - `StartScreenShare` и `UpdateScreenShare` запускаются в отдельной отменяемой tokio-задаче (по образцу `AudioSwitchTracker` в `media_worker.rs:186-235`), возвращая `ScreenShareOutcome` в главный `tokio::select!` по каналу с проверкой монотонного `screen_gen: u64`.
   - Пока открыт диалог Wayland-портала или идёт активация WASAPI, воркер продолжает обрабатывать `StopScreenShare`, `Leave`, `SetMicMuted`, `SetDeafened`, `RefreshToken` и `RoomEvent`. Если `screen_gen` устарел или пришёл `Leave`/`StopScreenShare`, поздний результат немедленно освобождает ресурсы и не публикует трек.
2. **Обновление параметров на лету без потери источника (`R1 / C1 / RTC-02`):**
   - `CaptureSession` владеет источником захвата (WGC / Wayland portal `Session` + живой PipeWire `Core`+`Stream`, т.к. `connect_fd` потребляет FD / X11 / SCStream) и потокобезопасными параметрами скейлера/пейсера + `Arc<Mutex<Option<NativeVideoSource>>>` (текущий приёмник кадров).
   - `ScreenVideoPublisher` владеет `NativeVideoSource`, `LocalVideoTrack` и `TrackSid`.
   - При `UpdateScreenShare`:
     - Если изменился только `audio_mode` → `ScreenVideoPublisher` и `CaptureSession` видео не трогаются; пересоздаётся только аудио-захват и `ScreenshareAudio`-публикация.
     - Если изменились `resolution`, `fps` или `content_type` → `CaptureSession` **не останавливается** (Wayland-портал повторно не открывается!); сбрасываем текущий приёмник кадров (`*sink = None`) **до** `unpublish_track(old_sid)`, обновляем параметры скейла/пейсера, создаём новый `NativeVideoSource` + `LocalVideoTrack`, публикуем с новыми `TrackPublishOptions`, атомарно подставляем новый `NativeVideoSource` в `CaptureSession` и сохраняем новый `TrackSid`. При ошибке `publish_track` останавливаем `CaptureSession` (не оставляя зомби-захват) и эмитим `ScreenShareStopped { reason: Some(...) }`.
3. **Реконнект и `LocalTrackRepublished` (`I2` / `RTC-02`):**
   - В `RoomEvent::LocalTrackRepublished { publication, previous_sid, .. }` сверяем `previous_sid` с актуальным `screen_video_sid` (для видео) или `screen_audio_sid` (для аудио) независимо друг от друга (чтобы audio-only `UpdateScreenShare` не инвалидировал видео-публикацию): при совпадении обновляем соответствующий сохранённый `TrackSid`; если перепубликован устаревший `previous_sid` (поздний реконнект после новой публикации или остановки демки), немедленно снимаем лишнюю публикацию (`unpublish_track(&publication.sid())`).
   - При `teardown_room_streams` / `worker_exited` / `Disconnected`: локальная демка и все удалённые демки корректно останавливаются, ресурсы освобождаются, в `CoreRuntime` приходят `ScreenShareStopped { reason: Some("Соединение прервано") }` и сброс `remote_screens`.

### 3.4 Подписка, `TrackSid`-таблицы и `CallFsm`

- Все удалённые задачи/очереди в `media_worker.rs` индексируются по `TrackSid` (с сохранением `(peer_id, TrackSource)`):
  - `(TrackSource::Camera, RemoteTrack::Video)` → `VideoSlot::Remote(peer_id)`.
  - `(TrackSource::Screenshare, RemoteTrack::Video)` → `VideoSlot::RemoteScreen(peer_id)` + `publication.set_fec_protection(FecProtection::adaptive())` + `WorkerEvent::RemoteScreenShareChanged { user_id, active: true, width, height, fps }` (при `TrackSubscribed` номинальный `fps` из имени трека, далее обновление при смене `(width, height)` или бакета FPS не чаще раза в 2 с).
  - `(TrackSource::Microphone, RemoteTrack::Audio)` → `voice_queues[(peer_id, sid)]`, громкость `peer_volumes[peer_id]`, обновляет `RemoteAudioLevel` / `SpeakingChanged`.
  - `(TrackSource::ScreenshareAudio, RemoteTrack::Audio)` → `screen_audio_queues[(peer_id, sid)]`, отдельная громкость `screen_volumes[peer_id]` (`0.0..=2.0`, по умолчанию `1.0`), **не** обновляет `SpeakingChanged`/`RemoteAudioLevel`, эмитит `WorkerEvent::RemoteScreenAudioChanged { user_id, active: true }`.
  - `(TrackSource::Unknown, RemoteTrack::Video)` → принимается как `Camera` только если у `peer_id` нет активного трека `Camera`, иначе игнорируется без спавна потока; `(TrackSource::Unknown, RemoteTrack::Audio)` → `Microphone`.
  - Невалидный UUID в `participant.identity()` пропускается с `tracing::warn!` (не схлопывается в `Uuid::nil()`).
- В `RoomEvent::TrackUnsubscribed` (и `RoomEvent::TrackUnpublished`): останавливается и удаляется **только** задача/очередь конкретного `publication.sid()`; отписка от видео никогда не удаляет голосовые очереди. После удаления проверяется, остались ли у `peer_id` активные треки того же `TrackSource`: если не осталось ни одного `TrackSource::Screenshare` — эмитится `WorkerEvent::RemoteScreenShareChanged { user_id: peer_id, active: false, width: 0, height: 0, fps: 0 }`; если не осталось ни одного `TrackSource::ScreenshareAudio` — эмитится `WorkerEvent::RemoteScreenAudioChanged { user_id: peer_id, active: false }`.
- В `RoomEvent::ParticipantDisconnected`: абортятся все задачи `TrackSid` этого `peer_id`, чистятся `voice_queues` и `screen_audio_queues`, эмитятся `RemoteScreenShareChanged { active: false }` и `RemoteScreenAudioChanged { active: false }`.
- В `audio_io.rs` (включая ветку `SYNTHETIC_AUDIO_OUTPUT_ID`!): дренируются и `voice_queues` (с `peer_volumes`), и `screen_audio_queues` (с `screen_volumes`), суммируются до `soft_clip` и передаются в `apm.process_reverse_stream` (AEC знает о звуке чужой демки в колонках); `deafened` глушит оба.
- В `LiveKitMediaEngine`: `screen_volumes: HashMap<Uuid, f32>` кэшируется в `config` и пересылается воркеру в `join_room_locked` / `reconnect` по образцу `peer_volumes`.
- В `AppState`/`CallFsm`: состояние удалённых демок хранится в отдельной карте `remote_screens: HashMap<Uuid, RemoteScreenState>` и мержится в `build_participant_views`, поэтому WS `CallUpdated` не затирает чужие демки, а ранний `TrackSubscribed` (до `CallUpdated`) не теряется.

### 3.5 Сводная таблица контрактов (`rudis-core`, `rudis-rtc`, `rudis-ui`)

| Слой | Новые методы / варианты / поля |
|---|---|
| `WorkerCommand` (`rudis-rtc/src/ipc.rs`) | `ListScreenSources`, `StartScreenShare { config }`, `UpdateScreenShare { resolution, fps, content_type, audio_mode }`, `StopScreenShare`, `SetScreenShareVolume { user_id, gain }`, `ForcePttRelease` |
| `WorkerEvent` & `MediaEvent` | `ScreenSourcesUpdated { video, audio }`, `ScreenShareStarted { width, height, fps, audio_active }`, `ScreenShareUpdated { width, height, fps, audio_active }`, `ScreenShareStopped { reason }`, `ScreenAudioUnavailable { reason }`, `RemoteScreenShareChanged { user_id, active, width, height, fps }`, `RemoteScreenAudioChanged { user_id, active }` |
| `trait MediaEngine` (`rudis-core/src/traits.rs`) | `refresh_screen_sources()`, `start_screen_share(config)`, `update_screen_share(resolution, fps, content_type, audio_mode)`, `stop_screen_share()`, `set_screen_share_volume(user_id, gain)`, `force_ptt_release()` (с дефолтными no-op реализациями для моков) |
| `CoreCommand` (`rudis-core/src/ui_contract.rs`) | `RefreshScreenSources`, `StartScreenShare(ScreenShareConfig)`, `UpdateScreenShare { resolution, fps, content_type, audio_mode }`, `StopScreenShare`, `DismissScreenAudioWarning`, `SetScreenShareVolume { user_id, gain }`, `ForcePttRelease`, `UpdateGlobalHotkeyStatus(GlobalHotkeyBackendStatus)` |
| `UiInputEvent` & `UiAction` (`rudis-ui/src/lib.rs`) | `UiInputEvent::KeyDown` / `KeyUp` расширены полем `physical_key: Option<HotkeyKey>`, `MouseButtonKind` расширен `Back`/`Forward`; `UiAction::{SetWindowFullscreen(bool), ConfigureSystemHotkeys, RequestHotkeyPermission}` |
| `AppStateSnapshot` (`rudis-core/src/ui_contract.rs`) | `screen_sources: Vec<ScreenSourceInfo>`, `screen_audio_sources: Vec<AudioAppSourceInfo>`, `global_hotkey_status: GlobalHotkeyBackendStatus`; в `ActiveCallState`: `local_screen_share: Option<LocalScreenShareState>`; в `CallParticipantView`: `screen_sharing`, `screen_width`, `screen_height`, `screen_fps`, `screen_audio_active`, `screen_local_volume` |
| `ClientSettingsView` (все новые поля + `ptt_key` с `#[serde(default)]`!) | `ptt_key` (`#[serde(default = "default_ptt_key")]`), `hotkeys: Option<GlobalHotkeysConfig>`, `call_panel_height_dp: Option<f32>`, `screen_volumes: HashMap<Uuid, f32>`, `screen_share_defaults: ScreenShareDefaults` |

---

## 4. Платформенные бэкенды захвата экрана, звука и feature-гейты

### 4.1 Feature-гейты и сборка CI (`C8` / `R5` / `I9` / `F1` / `F2`)

- **`crates/rudis-rtc/Cargo.toml`:**
  - `rudis-platform = { path = "../rudis-platform", default-features = false }` (исключает транзитивное включение `window`/`winit`/`ashpd`/`x11rb` в `rudis-rtc` и `rudis-server`).
  - Все захватные и WebRTC-зависимости (`libwebrtc = "0.5.2"`, `windows-capture = "=2.0.1"`, `wasapi = "0.29.0"`, `ashpd = "0.14"` с `screencast`+`tokio`, `pipewire = "0.10"`, `x11rb = "0.13"` с `shm`+`composite`+`randr`, `objc2-screen-capture-kit = "0.3"`) строго optional и включены **только под `feature = "worker"`**. `rudis-desktop` (который подключает `rudis-rtc` с `default-features = false`), `rudis-server` и `rudis-desktop --no-default-features` их **не компилируют и не линкуют**.
- **`crates/rudis-platform/Cargo.toml`:** `ashpd` (`global_shortcuts`+`tokio`) и `x11rb` (`xinput`) строго optional под `feature = "window"`; на Linux `winit` включает `["rwh_06", "wayland", "x11"]`. В `crates/rudis-server/Cargo.toml` (`[dependencies]` и `[dev-dependencies]`) зависимость `rudis-platform` подключается с `default-features = false`.
- **`crates/rudis-desktop/Cargo.toml`:** на Linux в дефолтные фичи включена вся существующая связка `linux-x11` (`glutin/glx`, `glutin/x11`, `glutin-winit/glx`, `glutin-winit/x11`, `winit/x11`) поверх `wayland`, а фича `linux-x11 = []` сохраняется как no-op алиас для обратной совместимости (Q7).
- **`.github/workflows/ci.yml` и `release.yml`:** на `ubuntu-24.04` добавить `libpipewire-0.3-dev libspa-0.2-dev`. Для Linux-десктопа `libpipewire-0.3` фиксируется как минимальная рантайм-зависимость `rudis-media-worker` (установлена по умолчанию во всех современных дистрибутивах; `rudis-server` и `rudis-desktop` не зависят от неё).
- **Листинг источников через IPC (`F1` / `R2-C1`):** пикер демки открывается только внутри активного звонка, когда `rudis-media-worker` уже запущен. `MediaEngine::refresh_screen_sources()` отправляет `WorkerCommand::ListScreenSources` в живой воркер (воркер асинхронно в `spawn_blocking` перечисляет видео- и аудио-источники без блокировки `select!` и возвращает `WorkerEvent::ScreenSourcesUpdated { video, audio }`). Вне звонка `refresh_screen_sources()` не спавнит воркер (dormant media engine сохранён) и возвращает пустой список; в headless/CI (`RUDIS_SYNTHETIC_MEDIA=1`) синхронно отдаётся `rudis:synthetic:screen` (видео + опциональный 440 Гц аудио-тест).

### 4.2 Windows (`#[cfg(windows)]`)
- **Видео:** `windows-capture = "=2.0.1"` (WGC — сам управляет WinRT-потоком; не смешивать `windows-core` разных генераций). Перечисление мониторов (`EnumDisplayMonitors`) и видимых не-cloaked окон (`EnumWindows` + `GetWindowThreadProcessId`) выполняется в `rudis-media-worker`. Закрытие окна → `ScreenShareStopped { reason: Some("Окно закрыто") }`.
- **Звук:** `wasapi = "0.29.0"` на выделенном MTA COM-потоке (`PendingActivation::join()?`), режим `Direction::Capture` + `ShareMode::Shared`, явный `WaveFormat` (48 кГц, f32/s16) + `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY` (не вызывать `get_mixformat()` / `get_buffer_size()`!) для **обоих** process-loopback режимов (`Application` и `System` exclude-PID):
  - `Application { pid: Some(pid), .. }`: `AudioClient::new_application_loopback_client(pid, true)` (минимум Windows 10 build `20348+` / Windows 11). При ошибке активации/инициализации (ОС < build `20348` или защищённый процесс) — **без фолбэка на `System`**, эмитится `ScreenAudioUnavailable`.
  - `System`: сначала `AudioClient::new_application_loopback_client(std::process::id(), false)` (`PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE`, те же `Direction::Capture`, `ShareMode::Shared`, явный `WaveFormat` + `AUTOCONVERTPCM | SRC_DEFAULT_QUALITY` — исключает дерево `rudis-media-worker`, предотвращая эхо голосов звонка!). Если ОС < build `20348` — предупреждение об эхе; при явном выборе `System` используется render-device loopback с переоткрытием при смене устройства.

### 4.3 Linux (`#[cfg(target_os = "linux")]`)
- **Определение среды:** `WAYLAND_DISPLAY` / `XDG_SESSION_TYPE == "wayland"` → Wayland; иначе `DISPLAY` → X11; иначе только синтетический/недоступно.
- **Wayland видео:** `ashpd` (`screencast`) + `pipewire`:
  - Проверяем `available_source_types` и `available_cursor_modes` до `select_sources` (используем `Embedded` только если поддерживается, иначе `Metadata`/`Hidden` — не даём порталу закрыть сессию!).
  - `create_session` → `select_sources` → `start` → `open_pipe_wire_remote` → `Context::connect_fd` (сохраняя `Session` + `Core` + `Stream` в `CaptureSession`), используем `pipewire-serial` / `target.object` при portal v6, CPU-буферы `MemFd`/`MemPtr`.
  - Отмена диалога (`ResponseError::Cancelled`) → `ScreenShareStopped { reason: None }`; сигнал `Closed` → остановка и очистка.
- **X11 видео:** `x11rb` (`shm`, `composite`, `randr`):
  - Мониторы по RandR, окна по `_NET_CLIENT_LIST` + `_NET_WM_PID` + `_NET_WM_NAME`.
  - Захват через MIT-SHM `GetImage` (с fallback на обычный `GetImage` при отказе `shmget`/`shmat`), для окон — `Composite::name_window_pixmap` с обработкой resize/unmap/destroy.
- **Linux звук (`crates/rudis-rtc/src/pulse_linux/`):**
  - Фильтр микрофонов (`build_source_devices` / `PulseRecordStream::start`) не ослабляется.
  - Новые символы `libpulse.so.0` (`pa_context_get_sink_input_info_list`, `pa_proplist_gets`, `pa_stream_set_monitor_stream`, `pa_context_subscribe`, `pa_context_set_subscribe_callback`) загружаются как `Option<fn>` (отсутствие на старой `libpulse` не ломает голосовые звонки!), с юнит-тестом ABI-раскладки `PaSinkInputInfo`.
  - `Application`: `pa_stream_set_monitor_stream(stream, sink_input_index)` строго **до** `pa_stream_connect_record` с флагом `PA_STREAM_DONT_MOVE` и проверкой кода возврата `== 0`; подписка на `PA_SUBSCRIPTION_EVENT_SINK_INPUT` (исчезновение потока → `ScreenAudioUnavailable`, без фолбэка на общий микс).
  - `System`: запись с `.monitor` активного sink. Так как `.monitor` на PulseAudio включает вывод `rudis-media-worker`, на Linux дефолт для экрана — `None`, а выбор `System` в пикере показывает явное предупреждение об эхе (Q1).

### 4.4 macOS (`#[cfg(target_os = "macos")]`)
- **Видео и звук:** `objc2-screen-capture-kit = "0.3"` (без Swift-моста), линкуется **только** в `rudis-media-worker` (`feature = "worker"`).
- **Минимальная версия ОС и проверка Mach-O (`MAC-01 / I10 / R2-I1`):** поднимаем дефолтный `--minimum-system` (`MACOSX_DEPLOYMENT_TARGET`) в `scripts/build_macos.py` с `"12.0"` до `"12.3"` (где `ScreenCaptureKit` присутствует системно, что исключает падение `dyld` без хрупкого переопределения сильного линка `objc2-screen-capture-kit`). Все вызовы аудио-селекторов (`capturesAudio` / `excludesCurrentProcessAudio`) защищены проверкой `NSProcessInfo.operatingSystemVersion >= 13.0` и `respondsToSelector:`. В darwin-шаге упаковки `scripts/build_macos.py` (после сборки бинарников) выполняется реальная проверка `otool -L`/`otool -l`: `rudis-desktop` **не** линкует `ScreenCaptureKit`, а `rudis-media-worker` собран с `minos >= 12.3`; в `scripts/build_macos.py --self-test` (Linux CI) проверяется парсер этой проверки на синтетических фикстурах.
- **Захват окна vs монитора и изоляция звука (`C6 / F3 / R2-C3`):**
  - **Окно (`ScreenSourceKind::Window`):**
    - `None`: один видео-`SCStream` с `SCContentFilter(desktopIndependentWindow: target_window)` и `capturesAudio = false`.
    - `Application` (macOS 13+): два `SCStream` — видео-`SCStream` с `SCContentFilter(desktopIndependentWindow: target_window)` (`capturesAudio = false`, чистый захват одного окна без утечки соседних окон приложения) + лёгкий аудио-`SCStream` с `SCContentFilter(display:includingApplications:[target_app] exceptingWindows:[])`, `capturesAudio = true`, `excludesCurrentProcessAudio = true` и минимальной видеоконфигурацией (`width = 2`, `height = 2`, редкий `minimumFrameInterval`, видео-сэмплы отбрасываются).
    - `System` (macOS 13+): видео-`SCStream` с `desktopIndependentWindow: target_window` (`capturesAudio = false`) + лёгкий аудио-`SCStream` с `SCContentFilter(display:excludingApplications:[rudis_app] exceptingWindows:[])` (`capturesAudio = true`, `excludesCurrentProcessAudio = true`).
  - **Монитор (`ScreenSourceKind::Monitor`):**
    - `None`: один `SCStream` с `display:excludingApplications:[rudis_app] exceptingWindows:[]` (`capturesAudio = false`).
    - `System` (macOS 13+): один `SCStream` с `display:excludingApplications:[rudis_app] exceptingWindows:[]` (`capturesAudio = true`, `excludesCurrentProcessAudio = true`).
    - `Application` (macOS 13+): видео-`SCStream` с `display:excludingApplications:[rudis_app] exceptingWindows:[]` (`capturesAudio = false`) + лёгкий аудио-`SCStream` с `display:includingApplications:[target_app] exceptingWindows:[]` (`capturesAudio = true`, `excludesCurrentProcessAudio = true`).
- При отказе разрешения Screen Recording (TCC) — понятное сообщение с подсказкой в UI без цикла перезапуска; на macOS 12.3–12.7 при запросе звука видео работает, а аудио возвращает `ScreenAudioUnavailable`.

---

## 5. Глобальные хоткеи поверх игр (`rudis-platform` + `rudis-core` + `rudis-desktop` + `rudis-ui`)

### 5.1 Каноническая модель клавиш и обратная совместимость (`C7 / R6 / R12`)

Все типы определены в `rudis_core::traits`:
```rust
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GlobalHotkeyAction {
    PushToTalk,
    ToggleMute,
    ToggleDeafen,
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HotkeyKey {
    // Физические W3C-клавиши: KeyA..KeyZ, Digit0..Digit9, F1..F24,
    // Space, Tab, Backquote, Minus, Equal, BracketLeft, BracketRight,
    // Backslash, Semicolon, Quote, Comma, Period, Slash,
    // ArrowUp, ArrowDown, ArrowLeft, ArrowRight,
    // Insert, Delete, Home, End, PageUp, PageDown,
    // Numpad0..Numpad9, CapsLock, Pause,
    // Mouse4, Mouse5
    KeyA, /* ... полный закрытый enum ... */ Mouse4, Mouse5,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HotkeyBinding {
    pub key: HotkeyKey,
    #[serde(default)]
    pub modifiers: ModifierSet,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GlobalHotkeysConfig {
    #[serde(default)]
    pub push_to_talk: Option<HotkeyBinding>,
    #[serde(default)]
    pub toggle_mute: Option<HotkeyBinding>,
    #[serde(default)]
    pub toggle_deafen: Option<HotkeyBinding>,
}
```

- **Миграция `settings.json` (`R12` / `R2-C2`):** в `ClientSettingsView` у старого поля `ptt_key: String` добавляется `#[serde(default = "default_ptt_key")]` (чтобы конфиг с `hotkeys` без `ptt_key` корректно десериализовался), а новое поле объявляется как `#[serde(default)] pub hotkeys: Option<GlobalHotkeysConfig>`.
  - При загрузке старого `settings.json` (`hotkeys == None`): однократно мигрируем `ptt_key` → `push_to_talk = parse_legacy_ptt_key(&ptt_key)` (по умолчанию `KeyV`), `toggle_mute = None`, `toggle_deafen = None`.
  - При `hotkeys == Some(cfg)`: уважаем даже явное `push_to_talk: None`.
  - `sanitize_settings` валидирует и дедуплицирует биндинги, клампит `screen_volumes` (`0.0..=2.0`), отбрасывает non-finite/`<= 0` `call_panel_height_dp` и держит legacy `ptt_key` синхронизированным с `hotkeys.push_to_talk`.
- **Единые коды и владение типами (`C7` / `R2-C2` / `F4`):**
  - В `rudis-platform/src/hotkeys/` живут самодостаточные зеркальные типы (`PlatformHotkeyKey`, `PlatformModifierSet`, `PlatformHotkeyAction`, `PlatformHotkeyBinding`, `PlatformHotkeyBackendStatus`), **все OS-таблицы маппинга** (Win32 VK+scancode, Linux X11 physical `evdev` keycode `detail - 8` независимо от раскладки, macOS `CGKeyCode`, Wayland trigger) и логика subset/exact-матчинга — поэтому `rudis-platform` и его юнит-тесты компилируются полностью автономно без зависимости от `rudis-core`.
  - `rudis-desktop/src/hotkeys_bridge.rs` выполняет тонкую `1:1` конвертацию `PlatformHotkey*` ↔ `rudis_core::traits::Hotkey*` и `winit::keyboard::PhysicalKey` ↔ `HotkeyKey`.
  - В `crates/rudis-ui/src/lib.rs`: `UiInputEvent::KeyDown` и `UiInputEvent::KeyUp` расширяются полем `physical_key: Option<HotkeyKey>` (заполняется в `rudis-desktop/src/main.rs` через `hotkeys_bridge`), а `MouseButtonKind` — вариантами `Back` (`Mouse4`) и `Forward` (`Mouse5`); `rudis-desktop/src/main.rs` перестаёт отбрасывать `winit::event::MouseButton::Back`/`Forward`. `SettingsTab::Hotkeys` и `UiApp::handle_in_focus_hotkeys` используют `physical_key` и `MouseButtonKind::{Back, Forward}`; сырые дискриминанты `winit` (`Other(u32)`) в `settings.json` больше не пишутся.

### 5.2 Семантика срабатывания, failsafe и анти-дубль (`R3 / R10 / I4 / HK-01`)

- **Где работают действия:**
  - `PushToTalk`: активно только во время звонка в режиме `VoiceMode::PushToTalk`.
  - `ToggleMute` и `ToggleDeafen`: работают и во время звонка, и до звонка, обновляя `AppStateSnapshot` и мгновенно синхронизируясь с кнопками панели звонка.
  - Звуки mute/deafen играет **только `CallFsm`** (`set_muted` / `set_deafened`) — `rudis-desktop` звуков не дублирует.
- **Матчинг модификаторов:**
  - Для `PushToTalk` (при любых `modifiers`, включая пустые): **subset-матчинг** (`binding.modifiers ⊆ pressed_mods`), чтобы в игре работали и `Shift+W+V`, и `Shift+W+Ctrl+V`. Отпускание основной клавиши или любого обязательного модификатора из `binding.modifiers` вызывает `Released(PushToTalk)`.
  - Для `ToggleMute` и `ToggleDeafen`: **точное совпадение** модификаторов (`pressed_mods == binding.modifiers`), срабатывание строго по фронту нажатия (автоповтор игнорируется).
  - Левый и правый `Ctrl`/`Alt`/`Shift`/`Super` объединяются в единый `ModifierSet` (отпускание левого `Shift` при зажатом правом не сбрасывает `shift`).
- **Подавление в текстовых полях Rudis (`F5`):** когда `window_focused && ui.is_any_text_input_focused()`, подавляются **только события `Pressed(...)`** глобальных биндингов без модификаторов на печатаемые клавиши и `Space` (например, `KeyV`), чтобы не включать микрофон при наборе текста в чат; `Released(PushToTalk)` доставляется **всегда**, исключая залипание микрофона.
- **Анти-дубль и фолбэк в фокусе:** `UiApp` получает актуальный `GlobalHotkeyBackendStatus` (и набор действий, реально привязанных на глобальном бэкенде). Если действие обслуживается глобальным бэкендом, `UiApp::handle_in_focus_hotkeys` его пропускает. Если глобальный бэкенд `Unavailable` или `PermissionRequired` (или действие не привязано на Wayland-портале), `UiApp::handle_in_focus_hotkeys` обслуживает все 3 действия (включая модификаторы и `Mouse4`/`Mouse5`) в фокусе окна, а при `toggle_mute == None` сохраняет прежний локальный `M`.
- **Режим записи хоткея и failsafe PTT:**
  - При входе в `capturing_hotkey: None -> Some(_)`: немедленно отправляется `CoreCommand::ForcePttRelease`, глобальная диспетчеризация ставится на паузу, `detect_ui_zoom_shortcut` в `main.rs` временно отключается (чтобы можно было назначить `Ctrl+0`/`Ctrl+-`/`Ctrl+=`).
  - `CallFsm::set_ptt_active(active)` и `ForcePttRelease` проверяют `matches!(voice_mode, VoiceMode::PushToTalk { .. })` — **никогда** не переключают `VoiceMode::Vad` в `PushToTalk`!
  - `ForcePttRelease` в `crates/rudis-rtc/src/audio.rs` сбрасывает `VoiceGate` мгновенно, **в обход 150 мс hold-таймера**.

### 5.3 Платформенные бэкенды хоткеев (`rudis-platform/src/hotkeys/`)

- **Windows:** выделенный поток с message loop + `WH_KEYBOARD_LL` (и `WH_MOUSE_LL` при наличии `Mouse4`/`Mouse5`), мгновенный неблокирующий push + `CallNextHookEx`. Дополнительно: пока `PushToTalk` активно удерживается, таймер каждые `100 ms` сверяет состояние основной клавиши и каждого обязательного модификатора аккорда через `GetAsyncKeyState` (watchdog на случай тихого снятия хука Windows или потери `KEYUP` на границе UAC/UIPI — при потере клавиши, модификатора или отказе бэкенда немедленно шлёт **`ForcePttRelease`** в обход 150 мс hold). Подсказка в Настройках про UIPI (игры от Администратора).
- **Linux (выбор: `WAYLAND_DISPLAY` → Portal; `DISPLAY` → X11 XI2; иначе `Unavailable`):**
  - **Wayland (`ashpd` `GlobalShortcuts`):** запускается лениво только при `WAYLAND_DISPLAY`. При старте вызывает `list_shortcuts(&session, ListShortcutsOptions::default())` — **не** открывает системный диалог на каждом запуске. Если нужные действия ещё не зарегистрированы в сессии (первый запуск или пустой список), выполняется первоначальный `bind_shortcuts` (по кнопке пользователя «Настроить в системе» или при первичной активации). Учитывает ограничение портала (`BindShortcuts` разрешён ровно один раз за сессию): для повторного изменения уже зарегистрированных биндингов на portal v2 используется `configure_shortcuts` с `WindowIdentifier`, а на portal v1 — закрытие старой сессии (`close().await`) и создание новой (`create_session` → `bind_shortcuts`). Хранит список фактически привязанных действий из ответа портала; слушает `Activated`/`Deactivated`/`ShortcutsChanged`.
  - **X11 (`x11rb` XInput2 ≥ 2.1):** пассивные `RawKeyPress`/`RawKeyRelease`/`RawButtonPress`/`RawButtonRelease` (кнопки 8/9 = `Mouse4`/`Mouse5`) на root-окне с маппингом физического `evdev` keycode (`detail - 8`) — работает поверх полноэкранных игр и на русской раскладке.
- **macOS:** `CGPreflightListenEventAccess()` → при отказе `PermissionRequired` и кнопка «Запросить доступ» (`CGRequestListenEventAccess()`); при наличии доступа — `CGEventTap` (`kCGEventTapOptionListenOnly`) для `keyDown`/`keyUp`/`flagsChanged`/`otherMouseDown`/`otherMouseUp` (кнопки 3/4), авто-перевключение при `kCGEventTapDisabledByTimeout` + `ForcePttRelease`.
- **Headless / тесты:** `HeadlessHotkeyBackend` с детерминированной инъекцией событий.

---

## 6. UI и UX (`rudis-ui` + `rudis-desktop` + `rudis-text`)

### 6.1 Перетаскиваемая горизонтальная шторка (Discord-стиль)
- Между нижней границей не-свёрнутой панели звонка и чатом — splitter высотой `6dp` с подсветкой на hover/drag и курсором `UiCursor::NsResize`.
- Безопасный кламп высоты на любом окне (включая минимальное `480×360`):
  `let min_call_h = 160.0_f32.min((center_h - 120.0).max(80.0));`
  `let max_call_h = (center_h - 120.0).max(min_call_h);`
  Высота `call_panel_height_dp` сохраняется в `ClientSettingsView` при отпускании мыши и **не стирается** при сворачивании (`collapsed = true`). Двойной клик по шторке сбрасывает высоту на дефолт.

### 6.2 Сетка звонка, фокус-режим и полноэкранный просмотр
- **Единый список плиток (`CallTile`):**
  - `CallTile::Participant(Uuid)` — для каждого участника со статусом `Joined` (вебка `cover`, либо аватар/имя/статусы).
  - `CallTile::ScreenShare { user_id: Uuid, is_local: bool }` — отдельная плитка для каждой активной демки (локальной и удалённых).
  - Плитка демки: видео строго в режиме **`contain`** (без обрезки краёв), сверху справа бейджи `720p 60 FPS` (без `XX FPS`, если `fps == 0`) + красный **`В ЭФИРЕ`**, снизу слева иконка `monitor` + имя автора.
  - Поповер громкости использует `VolumeTarget { Voice(Uuid), Screen(Uuid) }`: кнопка громкости звука демки рисуется только для удалённых демок (`!is_local && screen_audio_active`) и управляет `SetScreenShareVolume`.
- **Режимы отображения (`CallViewMode`):**
  - `Grid` (по умолчанию): адаптивная сетка всех `CallTile`.
  - `Focus(CallTile)` — по клику на любую плитку: крупная главная сцена + верхняя строка (`Экран <Имя>`, бейджи, «Сетка», «На весь экран») + сворачиваемая лента миниатюр остальных плиток снизу.
  - Debounce автовыхода из `Focus`: при `RemoteScreenShareChanged { active: false }` держим таймер `1500 ms` перед возвратом в `Grid`, чтобы смена качества на лету (перепубликация трека) не выбрасывала зрителя из фокуса.
  - **«На весь экран» (`I8`):** один канонический механизм — `UiAction::SetWindowFullscreen(bool)` → `WindowHost::set_fullscreen(bool)` (`Fullscreen::Borderless(None)` на native, флаг на `HeadlessWindow`) + скрытие сайдбара/чата/участников. Автовыход при `LeaveCall`, `MinimizeToTray` или окончательном завершении сфокусированной демки.
  - **Приоритет `Esc`:** (1) активная модалка / поповер / запись хоткея → (2) выход из `Fullscreen` в `Focus` → (3) обычный `Esc`.
- **Панель кнопок звонка (`M1`):** добавляется `CallButton::ScreenShare` (иконка `monitor` в `crates/rudis-text/src/icons/icons.txt`) с адаптивным компактным режимом (укорачивание подписей / icon-only при `snapped.w < total_w + 24.0`), чтобы 6 кнопок никогда не обрезались. При активной демке клик открывает меню («Изменить качество / звук» и «Остановить эфир», закрывается по клику вне или `Esc`).
- **Баннер `audio_warning`:** компактная янтарная полоска над кнопками звонка с причиной, кнопкой «Включить общий звук» (`UpdateScreenShare` с `ScreenAudioMode::System`) и `×`.

### 6.3 Модалка выбора демки (`crates/rudis-ui/src/screen_share_picker.rs`, Vesktop-стиль)
- Открывается по клику «Экран» (режим `Start`) или «Изменить качество / звук» (режим `Update`, без смены источника).
- Вкладки **«Окна»** | **«Экраны»** (на Wayland — информационная карточка о системном окне портала), список источников + «Обновить»; при пустом списке/невыбранном источнике кнопка «Начать эфир» неактивна (`disabled`).
- Сегментированные кнопки: **Разрешение** (`720p` \| `1080p`), **Частота кадров** (`30 FPS` \| `60 FPS`), **Тип контента** (`Плавность (игры)` \| `Чёткость (текст)` + 1-строчная подсказка).
- Выпадающий список **«Источник звука»** + «Обновить»:
  - Для окна: `Звук приложения` (по умолчанию), `Весь звук системы`, `Без звука` (+ список обнаруженных аудиопотоков приложений на Linux).
  - Для экрана: `Весь звук системы` (по умолчанию на Win 20348+/macOS 13+; на Linux/старой Win дефолт `Без звука` с предупреждением об эхе при выборе `System`), `Без звука` (пункт «Звук приложения» для целого экрана доступен только при выборе конкретного аудиопотока/приложения из списка, иначе неактивен с пояснением).
- Кнопки `Отмена` и `Начать эфир` / `Применить`.

### 6.4 Вкладка Настроек «Горячие клавиши» (`crates/rudis-ui/src/settings_hotkeys_tab.rs`)
- Новая вкладка `SettingsTab::Hotkeys` («Горячие клавиши»).
- Карточка статуса глобального бэкенда (активен / `Wayland Portal` + «Настроить в системе» / `PermissionRequired` + «Запросить доступ» / `Unavailable` + подсказка про фокус; на Windows — короткая справка про игры от Администратора).
- 3 строки: **Push-to-Talk (удержание)**, **Вкл/выкл микрофона (Mute)**, **Вкл/выкл звука (Deafen)** — кнопки назначения, «Очистить» (для Mute/Deafen и PTT), проверка дублей с предупреждением.
- Захват принимает клавишу + любые модификаторы или `Mouse4`/`Mouse5`; `Esc` отменяет.
- Строка PTT на вкладке `AudioVideo` остаётся синхронизированной с `hotkeys.push_to_talk`.

---

## 7. Опции сверх ядра (итог Design Gate — Q8)

1. **Стерео-звук для `ScreenshareAudio` — ОТЛОЖЕНО:** в этом треке остаётся моно 48 кГц (§3.2, без конфликта с соседним Треком 2 по `audio_io.rs`).
2. **Бейдж `LIVE` / иконка монитора в левом сайдбаре (`sidebar_voice.rs`) — ПРИНЯТО В СКОУП (Q8):** показывать компактную иконку `monitor` / метку `LIVE` напротив участника в списке активного звонка в левом сайдбаре (для локального пользователя при `local_screen_share.is_some()` и для удалённых при `p.screen_sharing`).
3. **Кодек/HW/битрейт демки в HUD качества связи + `NSScreenCaptureUsageDescription` в macOS `Info.plist` — ПРИНЯТО В СКОУП (Q8):**
   - В `CallStats` / `WorkerEvent::Stats` (`rudis-core/src/traits.rs`, `rudis-rtc/src/ipc.rs`, `media_worker.rs`) добавить опциональные поля активной демки (`screen_codec: Option<String>`, `screen_hw_encoder: Option<bool>`, `screen_bitrate_kbps: Option<u32>`) и отображать компактную строку в HUD качества связи (`call_panel.rs`), когда демка активна.
   - В `scripts/build_macos.py` добавить ключ `NSScreenCaptureUsageDescription` в генерируемый `Info.plist` (с проверкой в `--self-test`).

---

## 8. Стратегия тестирования и визуальной верификации

1. **Юнит- и интеграционные тесты (headless Linux CI):**
   - `rudis-rtc`: 12-слотовое 1080p `ShmVideoRing` (4 вида слотов, отсутствие инверсии `seq` при оборачивании, пропуск устаревших кадров, даунскейл >1080p); SIMD `yuv_helper` round-trip R/G/B/A; `rudis:synthetic:screen` (видео + 440 Гц аудио); `TrackPublishOptions` (`simulcast=false`, `FlexFEC Adaptive`, кодек H264/VP8, `DegradationPreference`, битрейты 720p30/60 и 1080p30/60); разделение треков по `TrackSid`/`TrackSource`, `ParticipantDisconnected`, `LocalTrackRepublished`, `screen_volumes` и дренаж `screen_audio_queues` в синтетике; отказ изоляции звука без фолбэка на `System`; ABI-тест `PaSinkInputInfo`; гонки `Start`/`Update`/`Stop`/`Leave` и `ForcePttRelease` в обход 150 мс hold.
   - `rudis-platform`: `HotkeyKey` / `ModifierSet` / `Mouse4`/`Mouse5` маппинги (включая X11 physical keycode независимый от раскладки), subset-матчинг PTT vs exact-матчинг Mute/Deafen, failsafe reset, `HeadlessHotkeyBackend`, `WindowHost::set_fullscreen`.
   - `rudis-core`: миграция `settings.json` (`hotkeys: None` из `ptt_key` vs `Some(push_to_talk: None)`), `sanitize_settings`, сохранение `remote_screens` через WS `CallUpdated`, `CallFsm::set_ptt_active` no-op на VAD, `ForcePttRelease`, синхронизация глобальных хоткеев без двойного звука.
   - `rudis-ui`: перетаскивание шторки (включая окно `480×360` и `collapsed`), сетка с отдельными плитками демки, `Grid ↔ Focus ↔ Fullscreen`, debounce автовыхода из `Focus`, `VolumeTarget::{Voice, Screen}`, `ScreenSharePickerModal` (Start/Update, disabled без источника, предупреждение эха на Linux `System`), `SettingsTab::Hotkeys` (модификаторы, `Mouse4`/`Mouse5`, `Esc`, дубли, анти-дубль при активном глобальном бэкенде, подавление в текстовых полях).
   - Проверка `cargo check -p rudis-desktop --no-default-features`, `cargo check -p rudis-server` (без `libpipewire`/`ashpd`/`x11rb`), `make rss` (dormant idle RSS не регрессирует), `scripts/build_macos.py --self-test` (юнит-тест парсера `otool -L`/`otool -l` + живая проверка Mach-O в macOS-упаковке).
2. **Визуальная проверка (`rudis-headless`, `2560x1440` scale `1.333`, осмотр PNG глазами):**
   - Сетка звонка с участниками + отдельной плиткой демки (`720p 60 FPS`, `В ЭФИРЕ`, `contain`) + шторка (обычная и перетянутая высота).
   - Фокус-режим демки с лентой миниатюр снизу, баннером предупреждения звука и открытым поповером громкости демки.
   - Полноэкранный режим демки.
   - Модалка `ScreenSharePickerModal` (Start и Update на лету).
   - Вкладка Настроек «Горячие клавиши» (заполненные биндинги с модификаторами/`Mouse4`, статус бэкенда, режим захвата).
3. **Кроссплатформенная сборка:** Linux локально + CI; Windows и macOS `#[cfg]`-ветки — чистая компиляция и strict `clippy -D clippy::all` на CI `desktop-os`.
