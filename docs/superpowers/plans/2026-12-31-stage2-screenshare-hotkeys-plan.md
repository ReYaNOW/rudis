# Rudis Stage 2 (Track 1): Screen Share with App Audio & Global Hotkeys — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Реализовать в Rudis кроссплатформенную (Windows, Linux Wayland/X11, macOS) демонстрацию экрана/окон со звуком приложений/игр (720p/1080p, 30/60 FPS, приоритет плавности и чёткости на плохих сетях, пикер Vesktop, раскладка Discord со шторкой, фокусом и фулскрином, бейджем LIVE в сайдбаре и HUD демки) и глобальные хоткеи поверх игр (Push-to-Talk, Mute, Deafen с модификаторами и Mouse4/Mouse5).

**Architecture:** `rudis-core` владеет всеми сериализуемыми POD-контрактами (настройки, `VideoSlot`, `ScreenShare*`, `Hotkey*`, `ConnectionQuality` со статой демки) и не зависит от `rudis-platform`/`winit`/`livekit`. `rudis-platform` реализует автономные зеркальные типы `PlatformHotkey*`, OS-бэкенды глобальных хоткеев (Win32 LL hooks + watchdog, Linux Wayland Portal / X11 XI2, macOS CGEventTap, Headless) и `WindowHost::set_fullscreen`. `rudis-rtc` изолирует захват экрана/звука и WebRTC/LiveKit строго под `feature = "worker"`, разделяя `CaptureSession` и `ScreenVideoPublisher` для смены параметров на лету без потери источника и 12-слотового 1080p `ShmVideoRing` с `AtomicU64`. `rudis-ui` и `rudis-desktop` добавляют шторку, сетку/фокус/фулскрин, пикер, вкладку хоткеев и мост `hotkeys_bridge.rs`.

**Tech Stack:** Rust (`edition = "2024"`), LiveKit 0.15 + `libwebrtc = "0.5.2"` (`yuv_helper`, `PeerConnectionFactory`), `windows-capture = "=2.0.1"`, `wasapi = "0.29.0"`, `ashpd = "0.14"`, `pipewire = "0.10"`, `x11rb = "0.13"`, `objc2-screen-capture-kit = "0.3"`, `winit 0.30` / `glutin 0.32`, `rudis-headless` (Mesa software EGL).

**Spec:** `/home/reyan/projects/rudis/.worktrees/stage2-screenshare-hotkeys/docs/superpowers/specs/2026-12-31-stage2-screenshare-hotkeys-design.md` (`rev3`, `73facbd`)
**SDD Workspace & Symbol Maps:** `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/`

## Global Constraints

- **Очередь сборок (мандат пользователя):** все команды `cargo` запускать строго через `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo ...` (для headless/EGL добавлять `LIBGL_ALWAYS_SOFTWARE=1`).
- **Dormant media engine:** захват экрана/звука и `rudis-media-worker` не стартуют до входа в звонок; `rudis-server` и `rudis-desktop --no-default-features` не линкуют `libpipewire`, `ashpd`, `x11rb`, `windows-capture`, `wasapi`, `objc2-screen-capture-kit`, `libwebrtc`.
- **Граница платформы:** `rudis-core` не зависит от `rudis-platform`/`winit`/`glow`/`livekit`; `rudis-platform` не зависит от `rudis-core`. Никаких `std::process::Command` или `std::env::{set_var,remove_var}` вне `rudis-platform`; персистентность настроек — только атомарно через `rudis-platform`.
- **Безопасность Rust:** ноль `.unwrap()` / `.expect()` в продакшен-коде (разрешены только в `#[cfg(test)]`); ноль `#[allow(...)]` ради обхода `clippy::all`.
- **Пиксельная стабильность и лимит файлов:** все новые/изменённые исходники строго `< 1500` строк; никаких блокирующих I/O на render-потоке; округление координат/высот и `contain` без обрезки для видео демки.
- **Приватность звука и failsafe PTT:** отказ изоляции звука приложения никогда не переключается молча на `System`; `ForcePttRelease` никогда не трогает `VoiceMode::Vad` и сбрасывает `VoiceGate` в обход 150 мс hold.
- **Ветка и поставка:** вся работа идёт в `.worktrees/stage2-screenshare-hotkeys` (ветка `feat/stage2-screenshare-hotkeys`); без мержа в `main` и без `git push`.

## Review Focus

- **F1 (Зомби-аудио при отказе `UpdateScreenShare`):** если при смене видеопараметров на лету `publish_track` нового видео вернул ошибку, локальный аудио-захват и `screen_audio_sid` тоже должны быть остановлены и сняты с публикации (тест в Task 8).
- **F2 (Устаревший `LocalTrackRepublished` vs камера/микрофон):** обработка `LocalTrackRepublished` должна фильтроваться по `TrackSource::{Screenshare, ScreenshareAudio}` и независимо сверять `previous_sid` для видео и аудио, чтобы audio-only обновление не снимало видео и не трогало камеру/микрофон (тест в Task 8).
- **F3 (Обратная совместимость `settings.json`):** конфиг без `hotkeys` мигрирует `ptt_key` однократно; конфиг с `hotkeys: Some({ push_to_talk: None })` без поля `ptt_key` десериализуется и сохраняет явное `None` без отката к `KeyV` (тест в Task 2).
- **F4 (Залипание PTT при вводе текста и смене фокуса):** в текстовом поле Rudis подавляется только `Pressed` одиночной печатаемой клавиши/`Space`, но `Released(PushToTalk)` и `ForcePttRelease` доставляются всегда; вход в запись хоткея и watchdog/CGEventTap-timeout сбрасывают `VoiceGate` мгновенно без 150 мс задержки и не трогают `VoiceMode::Vad` (тесты в Tasks 2, 5, 12, 13).
- **F5 (Шторка на минимальном окне и `Esc`-приоритет):** при окне `480x360` кламп шторки не обнуляет чат и не паникует; свёрнутая панель не стирает `call_panel_height_dp`; `Esc` снимает модалку/поповер раньше `Fullscreen`, а `Fullscreen` раньше обычного `Esc` (тесты в Tasks 9, 10).

## Shared Interfaces Summary

| Модуль / Файл | Публичный контракт | Производитель | Потребители |
|---|---|---|---|
| `crates/rudis-core/src/traits.rs` | `VideoSlot::{LocalScreen, RemoteScreen(Uuid)}`, `ScreenResolution`, `ScreenFrameRate`, `ScreenContentType`, `ScreenSourceKind`, `ScreenAudioMode`, `ScreenSourceInfo`, `AudioAppSourceInfo`, `ScreenShareConfig`, `ScreenShareDefaults`, `LocalScreenShareState`, `RemoteScreenState`, `GlobalHotkeyAction`, `ModifierSet`, `HotkeyKey`, `HotkeyBinding`, `GlobalHotkeysConfig`, `GlobalHotkeyBackendStatus`, `MediaEvent::{ScreenSourcesUpdated, ScreenShareStarted, ScreenShareUpdated, ScreenShareStopped, ScreenAudioUnavailable, RemoteScreenShareChanged, RemoteScreenAudioChanged}`, `MediaEvent::ConnectionQualityChanged { .., screen_codec, screen_hw_encoder, screen_bitrate_kbps }`, `MediaEngine::{refresh_screen_sources, start_screen_share, update_screen_share, stop_screen_share, set_screen_share_volume, force_ptt_release}` | Task 2 | Tasks 5, 6, 7, 8, 9, 10, 11, 12, 13, 14 |
| `crates/rudis-core/src/ui_contract.rs` | `CoreCommand::{RefreshScreenSources, StartScreenShare, UpdateScreenShare, StopScreenShare, DismissScreenAudioWarning, SetScreenShareVolume, ForcePttRelease, UpdateGlobalHotkeyStatus}`, `ConnectionQuality` (`screen_codec`, `screen_hw_encoder`, `screen_bitrate_kbps`), `AppStateSnapshot` (`screen_sources`, `screen_audio_sources`, `global_hotkey_status`), `ActiveCallState::local_screen_share`, `CallParticipantView` (`screen_sharing`, `screen_width`, `screen_height`, `screen_fps`, `screen_audio_active`, `screen_local_volume`), `ClientSettingsView` (`ptt_key` default, `hotkeys`, `call_panel_height_dp`, `screen_volumes`, `screen_share_defaults`) | Task 2 | Tasks 9, 10, 11, 12, 13, 14 |
| `crates/rudis-platform/src/window_host.rs` | `WindowHost::set_fullscreen(&self, fullscreen: bool)`, `HeadlessWindow::is_fullscreen(&self) -> bool` | Task 3 | Tasks 13, 14 |
| `crates/rudis-platform/src/hotkeys/mod.rs` | `PlatformHotkeyAction`, `PlatformModifierSet`, `PlatformHotkeyKey`, `PlatformHotkeyBinding`, `PlatformHotkeysConfig`, `PlatformHotkeyBackendStatus`, `PlatformHotkeyEvent::{Pressed, Released, StatusChanged, ForcePttRelease}`, `trait GlobalHotkeyBackend`, `create_global_hotkey_backend(...)`, `HeadlessHotkeyBackend` | Tasks 3, 4 | Task 13 |
| `crates/rudis-rtc/src/ipc.rs` | `SLOT_KIND_LOCAL_SCREEN=2`, `SLOT_KIND_REMOTE_SCREEN=3`, `DEFAULT_SHM_SLOT_COUNT=12`, `DEFAULT_SHM_SLOT_CAPACITY=1920*1080*4`, `WorkerCommand::{ListScreenSources, StartScreenShare, UpdateScreenShare, StopScreenShare, SetScreenShareVolume, ForcePttRelease}`, `WorkerEvent::{ScreenSourcesUpdated, ScreenShareStarted, ScreenShareUpdated, ScreenShareStopped, ScreenAudioUnavailable, RemoteScreenShareChanged, RemoteScreenAudioChanged}`, расширенный `WorkerEvent::ConnectionQualityChanged` | Task 5 | Tasks 6, 7, 8 |
| `crates/rudis-rtc/src/screen_capture/mod.rs` | `trait ScreenCaptureSession`, `CapturedVideoFrame`, `ScreenAudioPacket`, `list_video_sources()`, `list_audio_app_sources()`, `open_capture_session(...)`, `scale_rgba_fit(...)`, `rgba_to_i420(...)`, `i420_to_abgr(...)` | Tasks 6, 7 | Task 8 |
| `crates/rudis-text/src/icons/icons.txt` | `Icon::Monitor` | Task 9 | Tasks 9, 10, 11 |
| `crates/rudis-ui/src/lib.rs` | `UiCursor::NsResize`, `MouseButtonKind::{Back, Forward}`, `UiInputEvent::KeyDown`/`KeyUp { physical_key: Option<HotkeyKey>, .. }`, `UiAction::{SetWindowFullscreen(bool), ConfigureSystemHotkeys, RequestHotkeyPermission}`, `UiApp::is_capturing_hotkey() -> bool` | Tasks 9, 12 | Tasks 10, 11, 13, 14 |

---

### Task 1: Workspace dependencies, feature gates, CI workflows & macOS packaging

**Объём:** результатов 3 · тестов 3 · вход ~22k · дифф ~220 строк
**Агенты:** implementer `ds-low` · reviewer `ds-high` — `high: task review build feature gates and macOS packaging`
**Снимки:** нет

**Files:**
- Modify: `Cargo.toml`
- Modify: `crates/rudis-platform/Cargo.toml`
- Modify: `crates/rudis-rtc/Cargo.toml`
- Modify: `crates/rudis-desktop/Cargo.toml`
- Modify: `crates/rudis-server/Cargo.toml`
- Modify: `.github/workflows/ci.yml`
- Modify: `.github/workflows/release.yml`
- Modify: `scripts/build_macos.py` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/build_macos.py-map.md`, разделы `Info.plist`, `minimum_system`, `--self-test`)

**Interfaces:**
- Consumes: существующий workspace `Cargo.toml` и `scripts/build_macos.py`.
- Produces: разрешённый `Cargo.lock` с 6 новыми опциональными крейтами + `libwebrtc = "0.5.2"`, строгая изоляция `feature = "worker"` в `rudis-rtc`, X11 в дефолтных Linux-фичах `rudis-platform`/`rudis-desktop`, `libpipewire-0.3-dev libspa-0.2-dev` в CI/release, `minimum_system = "12.3"` + `NSScreenCaptureUsageDescription` + проверка `otool -L`/`otool -l` в `scripts/build_macos.py`.

- [ ] **Step 1: Добавить workspace-зависимости и настроить feature-гейты во всех 5 `Cargo.toml`**
  - В корневом `Cargo.toml` (`[workspace.dependencies]`): добавить `libwebrtc = "0.5.2"`, `windows-capture = "=2.0.1"`, `wasapi = "0.29.0"`, `ashpd = { version = "0.14", default-features = false, features = ["tokio"] }`, `pipewire = "0.10"`, `x11rb = { version = "0.13", default-features = false }`, `objc2-screen-capture-kit = "0.3"`.
  - В `crates/rudis-rtc/Cargo.toml`:
    - `rudis-platform = { path = "../rudis-platform", default-features = false }`.
    - `libwebrtc = { workspace = true, optional = true }` добавить в `worker = ["dep:livekit", "dep:libwebrtc", ...]`.
    - Target-specific optional зависимости строго под `feature = "worker"`:
      - `[target.'cfg(windows)'.dependencies]`: `windows-capture = { workspace = true, optional = true }`, `wasapi = { workspace = true, optional = true }`;
      - `[target.'cfg(target_os = "linux")'.dependencies]`: `ashpd = { workspace = true, optional = true, features = ["screencast"] }`, `pipewire = { workspace = true, optional = true }`, `x11rb = { workspace = true, optional = true, features = ["shm", "composite", "randr"] }`;
      - `[target.'cfg(target_os = "macos")'.dependencies]`: `objc2-screen-capture-kit = { workspace = true, optional = true }`.
    - В `[features]`: `worker = ["dep:livekit", "dep:libwebrtc", "dep:windows-capture", "dep:wasapi", "dep:ashpd", "dep:pipewire", "dep:x11rb", "dep:objc2-screen-capture-kit"]` (Cargo игнорирует target-неподходящие optional deps при компиляции на других ОС — проверить на `cargo check` и `cargo metadata`).
  - В `crates/rudis-platform/Cargo.toml`:
    - На Linux `winit` включает `["rwh_06", "wayland", "x11"]`.
    - Добавить `[target.'cfg(target_os = "linux")'.dependencies]` optional `ashpd = { workspace = true, optional = true, features = ["global_shortcuts"] }` и `x11rb = { workspace = true, optional = true, features = ["xinput"] }`, привязать к `window = ["dep:winit", "dep:ashpd", "dep:x11rb"]`.
  - В `crates/rudis-desktop/Cargo.toml`:
    - На Linux в `winit`/`glutin`/`glutin-winit` включить `x11` и `glx` в дефолтные Linux-зависимости (Q7); оставить `linux-x11 = []` как no-op алиас обратной совместимости.
  - В `crates/rudis-server/Cargo.toml`:
    - В `[dev-dependencies]` выставить `rudis-platform = { path = "../rudis-platform", default-features = false }` (не добавлять `rudis-platform` в `[dependencies]`).

- [ ] **Step 2: Обновить `.github/workflows/ci.yml` и `.github/workflows/release.yml`**
  - В обоих workflow добавить `libpipewire-0.3-dev` и `libspa-0.2-dev` в блок `apt-get install` для `ubuntu-24.04`.

- [ ] **Step 3: Обновить `scripts/build_macos.py` и его `--self-test`**
  - Поднять дефолтный `--minimum-system` (`MACOSX_DEPLOYMENT_TARGET`) с `"12.0"` до `"12.3"`.
  - Добавить `NSScreenCaptureUsageDescription` в генерацию `Info.plist` (понятное описание на русском/английском о захвате экрана и звука в звонках Rudis).
  - Добавить функцию парсинга и проверки вывода `otool -L` / `otool -l` (`verify_macos_macho_links(desktop_otool_l, worker_otool_l_load_cmds)`): `rudis-desktop` не должен ссылаться на `ScreenCaptureKit`, а `rudis-media-worker` должен иметь `minos >= 12.3`; вызывать её в darwin-шаге упаковки после сборки бинарников.
  - В `--self-test` добавить 3 проверки: наличие `NSScreenCaptureUsageDescription` и `LSMinimumSystemVersion == 12.3` в `Info.plist`, позитивный и негативный кейсы парсера `otool -L`/`otool -l` (отклоняет `ScreenCaptureKit` в `rudis-desktop` и `minos 12.0` в `rudis-media-worker`).

- [ ] **Step 4: Проверить сборку графа зависимостей и self-test**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check -p rudis-desktop --no-default-features
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check -p rudis-server
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check -p rudis-platform -p rudis-rtc
    python3 scripts/build_macos.py --self-test
    ```
  - Expected: все 4 команды завершаются с `rc=0`; `cargo tree -p rudis-server` не содержит `pipewire`/`ashpd`/`x11rb`.

- [ ] **Step 5: Commit**
  - `git add Cargo.toml Cargo.lock crates/*/Cargo.toml .github/workflows/ci.yml .github/workflows/release.yml scripts/build_macos.py && git commit -m "build: add Stage 2 screenshare/hotkey deps, feature gates and macOS 12.3 checks"`

---

### Task 2: Canonical `rudis-core` contracts, `ClientSettingsView` migration & `CallFsm`/`CoreRuntime` state

**Объём:** результатов 3 · тестов 8 · вход ~42k · дифф ~580 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review core contracts and CallFsm invariants`
**Снимки:** нет

**Files:**
- Modify: `crates/rudis-core/src/traits.rs`
- Modify: `crates/rudis-core/src/ui_contract.rs`
- Modify: `crates/rudis-core/src/call_fsm.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/call_fsm.rs-map.md`, разделы `CallFsm`, `set_ptt_active`, `set_muted`/`set_deafened`, `apply_call_updated`, `build_participant_views`)
- Modify: `crates/rudis-core/src/runtime.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/runtime.rs-map.md`, разделы `sanitize_settings`, `handle_command`, `handle_media_event`, `build_snapshot`)

**Interfaces:**
- Consumes: существующие типы `rudis-core`.
- Produces: все POD-типы и методы из таблицы Shared Interfaces (`traits.rs`, `ui_contract.rs`) + `CallFsm::force_ptt_release`, `CallFsm` с картой `remote_screens`, миграция и санитизация `ClientSettingsView`.

- [ ] **Step 1: Написать падающие юнит-тесты (8 тестов)**
  - `settings_migration_legacy_ptt_key_to_hotkeys`: JSON без `hotkeys`, но с `ptt_key: "KeyT"` мигрирует в `hotkeys: Some({ push_to_talk: Some(KeyT), toggle_mute: None, toggle_deafen: None })`.
  - `settings_migration_respects_explicit_none_ptt_without_legacy_field`: JSON без поля `ptt_key`, но с `hotkeys: { push_to_talk: null, toggle_mute: { key: "KeyM", modifiers: { ctrl: true } }, toggle_deafen: null }` десериализуется без ошибки и сохраняет `push_to_talk: None`.
  - `sanitize_settings_clamps_screen_volumes_and_panel_height_and_dedups_hotkeys`: кламп `screen_volumes` в `0.0..=2.0`, отбрасывание `NaN`/`<= 0.0` `call_panel_height_dp`, дедупликация одинаковых биндингов, синхронизация legacy `ptt_key` с `hotkeys.push_to_talk`.
  - `call_fsm_remote_screens_survive_ws_call_updated_and_early_subscribe`: `RemoteScreenShareChanged { active: true, width: 1280, height: 720, fps: 60 }` до и после WS `CallUpdated` сохраняется в `build_participant_views` и очищается при `active: false` или выходе участника.
  - `call_fsm_ptt_and_force_release_never_overwrite_vad_mode`: в `VoiceMode::Vad` вызовы `set_ptt_active(true)` и `force_ptt_release()` не меняют `voice_mode`; в `VoiceMode::PushToTalk { active: true }` вызов `force_ptt_release()` переводит в `active: false` и вызывает `MediaEngine::force_ptt_release()`.
  - `call_fsm_global_mute_and_deafen_work_before_and_during_call_with_single_sound`: `ToggleMute` / `ToggleDeafen` (через `CoreCommand`) обновляют `muted`/`deafened` и до звонка, и во время звонка, проигрывая звук только из `CallFsm`.
  - `runtime_screen_audio_warning_set_and_dismissed`: `MediaEvent::ScreenAudioUnavailable { reason }` выставляет `local_screen_share.audio_warning = Some(reason)` и `audio_active = false`, сохраняя видео; `CoreCommand::DismissScreenAudioWarning` очищает баннер.
  - `runtime_connection_quality_carries_optional_screen_stats`: `MediaEvent::ConnectionQualityChanged` с `screen_codec: Some("H264")`, `screen_hw_encoder: Some(true)`, `screen_bitrate_kbps: Some(4200)` попадает в `AppStateSnapshot.connection_quality` и сбрасывается при остановке демки.

- [ ] **Step 2: Запустить тесты и убедиться, что они не компилируются / падают**
  - Run: `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-core --lib`

- [ ] **Step 3: Расширить `crates/rudis-core/src/traits.rs` и `crates/rudis-core/src/ui_contract.rs`**
  - В `traits.rs`:
    - `VideoSlot::{LocalPreview, Remote(Uuid), LocalScreen, RemoteScreen(Uuid)}`.
    - `ScreenResolution::{P720, P1080}`, `ScreenFrameRate::{Fps30, Fps60}`, `ScreenContentType::{Smoothness, Clarity}`, `ScreenSourceKind::{Window, Monitor, Portal}`, `ScreenAudioMode::{None, Application { pid, stream_id, label }, System}`, `ScreenSourceInfo { id, title, kind, pid, app_name }`, `AudioAppSourceInfo { id, label, pid }`, `ScreenShareConfig`, `ScreenShareDefaults`, `LocalScreenShareState { config, width, height, fps, audio_active, audio_warning: Option<String>, starting: bool }`, `RemoteScreenState { width, height, fps, audio_active }`.
    - `GlobalHotkeyAction::{PushToTalk, ToggleMute, ToggleDeafen}`, `ModifierSet { ctrl, alt, shift, super_key }`, полный закрытый `HotkeyKey` (`KeyA..KeyZ`, `Digit0..Digit9`, `F1..F24`, `Space`, `Tab`, `Backquote`, `Minus`, `Equal`, `BracketLeft`, `BracketRight`, `Backslash`, `Semicolon`, `Quote`, `Comma`, `Period`, `Slash`, `ArrowUp/Down/Left/Right`, `Insert`, `Delete`, `Home`, `End`, `PageUp`, `PageDown`, `Numpad0..Numpad9`, `CapsLock`, `Pause`, `Mouse4`, `Mouse5`) + helper `parse_legacy_ptt_key(&str) -> Option<HotkeyBinding>` и `HotkeyBinding::display_label(&self) -> String`, `GlobalHotkeysConfig`, `GlobalHotkeyBackendStatus::{Active { backend_name, bound_actions }, PortalConfigured { bound_actions }, PermissionRequired { reason }, Unavailable { reason }}`.
    - `MediaEvent`: добавить 7 screen-share событий (§3.5) и опциональные поля `screen_codec: Option<String>`, `screen_hw_encoder: Option<bool>`, `screen_bitrate_kbps: Option<u32>` в `ConnectionQualityChanged`.
    - `trait MediaEngine`: добавить 6 методов (§3.5) с дефолтными `Ok(())` no-op реализациями.
  - В `ui_contract.rs`:
    - Расширить `ConnectionQuality`, `CoreCommand`, `AppStateSnapshot`, `ActiveCallState`, `CallParticipantView`, `ClientSettingsView` (добавить `#[serde(default = "default_ptt_key")]` на `ptt_key` и `#[serde(default)]` на все новые поля).

- [ ] **Step 4: Обновить `crates/rudis-core/src/call_fsm.rs` и `crates/rudis-core/src/runtime.rs`**
  - В `call_fsm.rs`:
    - Хранить `remote_screens: HashMap<Uuid, RemoteScreenState>` и `local_screen_share: Option<LocalScreenShareState>` отдельно от WS-списка участников; мержить в `build_participant_views`.
    - Защитить `set_ptt_active` и `force_ptt_release` проверкой `matches!(voice_mode, VoiceMode::PushToTalk { .. })`.
    - Обрабатывать `SetScreenShareVolume { user_id, gain }` с сохранением в `settings.screen_volumes` и отправкой в `MediaEngine::set_screen_share_volume`.
  - В `runtime.rs`:
    - Однократная миграция `ptt_key` → `hotkeys` при `hotkeys.is_none()` при загрузке настроек + `sanitize_settings`.
    - Обработка всех новых `CoreCommand` и `MediaEvent`, сброс `local_screen_share`/`remote_screens`/screen-полей `connection_quality` при `LeaveCall`/`Disconnected`.

- [ ] **Step 5: Проверить тесты `rudis-core` и закоммитить**
  - Run: `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-core`
  - Expected: все тесты `rudis-core` зелёные.
  - `git add crates/rudis-core/src/ && git commit -m "feat(core): add screenshare and global hotkeys contracts, migration and CallFsm state"`

---

### Task 3: `rudis-platform` `WindowHost::set_fullscreen`, hotkey core types, matcher & `HeadlessHotkeyBackend`

**Объём:** результатов 3 · тестов 7 · вход ~26k · дифф ~420 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review platform hotkey matching and failsafe invariants`
**Снимки:** нет

**Files:**
- Modify: `crates/rudis-platform/src/lib.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/platform_lib.rs-map.md`)
- Modify: `crates/rudis-platform/src/window_host.rs`
- Create: `crates/rudis-platform/src/hotkeys/mod.rs`
- Create: `crates/rudis-platform/src/hotkeys/matcher.rs`
- Create: `crates/rudis-platform/src/hotkeys/headless.rs`

**Interfaces:**
- Consumes: `winit::window::Fullscreen` (под `cfg(feature = "window")`), без зависимости от `rudis-core`.
- Produces: `WindowHost::set_fullscreen(bool)`, `HeadlessWindow::is_fullscreen() -> bool`, `PlatformHotkey*` типы, `PlatformHotkeyEvent::{Pressed, Released, StatusChanged, ForcePttRelease}`, `HotkeyMatcher`, `trait GlobalHotkeyBackend`, `HeadlessHotkeyBackend`.

- [ ] **Step 1: Написать падающие юнит-тесты (7 тестов)**
  - `window_host_headless_fullscreen_toggle`: `HeadlessWindow::set_fullscreen(true/false)` меняет `is_fullscreen()`.
  - `matcher_ptt_uses_subset_modifiers_and_releases_on_key_or_required_mod_up`: при биндинге `Ctrl+V` зажатие `Shift+W+Ctrl+V` эмитит `Pressed(PushToTalk)`, отпускание `Shift` не сбрасывает PTT, отпускание `Ctrl` или `V` эмитит `Released(PushToTalk)`.
  - `matcher_left_right_modifier_merge`: зажатие `LShift` + `RShift`, затем отпускание `LShift` сохраняет `shift = true`; отпускание `RShift` переводит `shift = false`.
  - `matcher_toggle_mute_deafen_exact_modifiers_and_no_autorepeat`: `ToggleMute` с `Ctrl+M` не срабатывает на `Ctrl+Shift+M` и игнорирует повторные `KeyDown` без `KeyUp`.
  - `matcher_mouse4_mouse5_bindings`: `Mouse4`/`Mouse5` работают для PTT (hold) и ToggleMute (edge).
  - `matcher_pause_and_reset_emits_force_ptt_release`: при активном PTT вызов `reset_for_failsafe()` / `set_paused(true)` сбрасывает активное состояние и возвращает `ForcePttRelease`.
  - `headless_hotkey_backend_injects_events_and_updates_config`: `HeadlessHotkeyBackend` доставляет `Pressed`/`Released`/`ForcePttRelease` и обновляет `status()`.

- [ ] **Step 2: Реализовать `WindowHost::set_fullscreen` и `hotkeys/{mod,matcher,headless}.rs`**
  - В `window_host.rs`: `WindowHost::set_fullscreen(&self, fullscreen: bool)` → `Fullscreen::Borderless(None)` / `None` на `Native`, `AtomicBool` на `HeadlessWindow`.
  - В `hotkeys/mod.rs`: самодостаточные `PlatformHotkeyAction`, `PlatformModifierSet`, `PlatformHotkeyKey` (1:1 зеркало `HotkeyKey`), `PlatformHotkeyBinding`, `PlatformHotkeysConfig`, `PlatformHotkeyBackendStatus`, `PlatformHotkeyEvent::{Pressed(PlatformHotkeyAction), Released(PlatformHotkeyAction), StatusChanged(PlatformHotkeyBackendStatus), ForcePttRelease}`, `trait GlobalHotkeyBackend: Send + Sync` (`update_config`, `set_paused`, `status`, `configure_system_shortcuts`, `request_permission`), фабрика `create_global_hotkey_backend(...)` (пока возвращает `Unavailable` на OS-ветках до Task 4, и `HeadlessHotkeyBackend` в тестах/headless).
  - В `hotkeys/matcher.rs`: `HotkeyMatcher` с раздельным трекингом левых/правых модификаторов (`lctrl/rctrl`, `lalt/ralt`, `lshift/rshift`, `lsuper/rsuper`), subset-матчингом для `PushToTalk`, exact-матчингом + анти-автоповтором для `ToggleMute`/`ToggleDeafen`, и методом `failsafe_reset()`.
  - В `hotkeys/headless.rs`: `HeadlessHotkeyBackend` с методами инъекции клавиш/событий для детерминированных тестов.
  - В `lib.rs`: экспортировать `pub mod hotkeys;` (под `#[cfg(feature = "window")]`, либо типы и `HeadlessHotkeyBackend` всегда доступны, а OS-бэкенды под `feature = "window"` — выбрать доступность `pub mod hotkeys` под `#[cfg(feature = "window")]` согласно §4.1).

- [ ] **Step 3: Проверить тесты `rudis-platform` и закоммитить**
  - Run: `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-platform`
  - Expected: все 7 новых тестов + существующие тесты зелёные.
  - `git add crates/rudis-platform/src/ && git commit -m "feat(platform): add WindowHost::set_fullscreen, hotkey matcher and HeadlessHotkeyBackend"`

---

### Task 4: `rudis-platform` OS hotkey backends (Linux Wayland Portal + X11 XI2, Windows LL hooks + watchdog, macOS CGEventTap)

**Объём:** результатов 3 · тестов 6 · вход ~24k · дифф ~680 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review OS hotkey hooks, Wayland portal lifecycle and PTT watchdog`
**Снимки:** нет

**Files:**
- Modify: `crates/rudis-platform/src/hotkeys/mod.rs`
- Create: `crates/rudis-platform/src/hotkeys/linux.rs`
- Create: `crates/rudis-platform/src/hotkeys/windows.rs`
- Create: `crates/rudis-platform/src/hotkeys/macos.rs`

**Interfaces:**
- Consumes: `HotkeyMatcher`, `PlatformHotkey*`, `trait GlobalHotkeyBackend` из Task 3.
- Produces: рабочие OS-реализации в `create_global_hotkey_backend(...)` для Linux (Wayland Portal + X11 XI2), Windows (LL hooks + 100 ms `GetAsyncKeyState` watchdog → `ForcePttRelease`), macOS (`CGPreflightListenEventAccess` + `CGEventTap` + `kCGEventTapDisabledByTimeout` → `ForcePttRelease`).

- [ ] **Step 1: Написать юнит-тесты OS-таблиц маппинга и выбора бэкенда (6 тестов)**
  - `linux_evdev_keycode_mapping_layout_independent`: проверка `evdev` кодов (`detail - 8`) для `KeyA..KeyZ`, `Digit0..9`, `F1..F12`, `Space`, модификаторов и кнопок X11 `8`/`9` → `Mouse4`/`Mouse5`.
  - `linux_session_selector_prefers_wayland_then_x11_then_unavailable`: чистая функция выбора по `(wayland_display, xdg_session_type, x11_display)` возвращает `Wayland` / `X11` / `Unavailable`.
  - `wayland_portal_trigger_formatting_and_v1_v2_rebind_state`: форматирование XDG trigger-строк и переходы состояния сессии (`list_shortcuts` → первичный `bind_shortcuts` → `configure_shortcuts` на v2 / пересоздание сессии на v1).
  - `windows_vk_scancode_mapping_roundtrip` (чистая таблица, тестируемая на всех ОС через `#[cfg(test)]` или `#[cfg(windows)]` + общая таблица): `VK_*` + scancode → `PlatformHotkeyKey` и `XBUTTON1`/`XBUTTON2` → `Mouse4`/`Mouse5`.
  - `macos_cgkeycode_mapping_roundtrip`: проверка таблицы `CGKeyCode` → `PlatformHotkeyKey` и `otherMouse` кнопок `3`/`4` → `Mouse4`/`Mouse5`.
  - `watchdog_timeout_emits_force_ptt_release`: чистая функция проверки состояния PTT watchdog возвращает `Some(PlatformHotkeyEvent::ForcePttRelease)` при потере основной клавиши или обязательного модификатора.

- [ ] **Step 2: Реализовать `linux.rs`, `windows.rs`, `macos.rs` и подключить в `hotkeys/mod.rs`**
  - `linux.rs` (`#[cfg(target_os = "linux")]`):
    - **Wayland (`ashpd::desktop::global_shortcuts`):** ленивый запуск только при `WAYLAND_DISPLAY`; на старте `list_shortcuts` (не открывает системный диалог на каждом запуске); первичный `bind_shortcuts` если действия не зарегистрированы или по `configure_system_shortcuts()`; при повторном изменении на portal v2 — `configure_shortcuts`, на v1 — `close()` старой сессии + новая сессия + `bind_shortcuts`; сохраняет фактически привязанные `bound_actions` в `PortalConfigured { bound_actions }`; слушает `Activated`/`Deactivated`/`ShortcutsChanged`.
    - **X11 (`x11rb` XInput2 ≥ 2.1):** выделенный поток, `xi_select_events` на root-окне (`RawKeyPress`/`RawKeyRelease`/`RawButtonPress`/`RawButtonRelease`), `evdev = detail.saturating_sub(8)` независимо от раскладки, кнопки 8/9 = `Mouse4`/`Mouse5`, прогон через `HotkeyMatcher`.
  - `windows.rs` (`#[cfg(windows)]`):
    - Выделенный поток с Win32 message loop + `SetWindowsHookExW(WH_KEYBOARD_LL, ...)` (и `WH_MOUSE_LL` при наличии `Mouse4`/`Mouse5` в конфиге), мгновенный push в канал + `CallNextHookEx`.
    - Watchdog-таймер каждые `100 ms` пока `PushToTalk` активен: сверяет `GetAsyncKeyState` для основной клавиши и каждого обязательного модификатора; при потере клавиши/модификатора или отказе хука сбрасывает `HotkeyMatcher` и шлёт `PlatformHotkeyEvent::ForcePttRelease`.
  - `macos.rs` (`#[cfg(target_os = "macos")]`):
    - `CGPreflightListenEventAccess()` → если `false`, статус `PermissionRequired`; `request_permission()` вызывает `CGRequestListenEventAccess()`.
    - При наличии прав — `CGEventTapCreate` (`kCGEventTapOptionListenOnly`) на `keyDown`/`keyUp`/`flagsChanged`/`otherMouseDown`/`otherMouseUp` (кнопки 3/4); при `kCGEventTapDisabledByTimeout` перевключает tap (`CGEventTapEnable`) и шлёт `PlatformHotkeyEvent::ForcePttRelease`.
  - В `hotkeys/mod.rs`: подключить OS-фабрику в `create_global_hotkey_backend(...)`.

- [ ] **Step 3: Проверить тесты и clippy для `rudis-platform` и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-platform
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo clippy -p rudis-platform --all-targets -- -D clippy::all
    ```
  - `git add crates/rudis-platform/src/hotkeys/ && git commit -m "feat(platform): implement Linux Wayland/X11, Windows and macOS global hotkey backends"`

---

### Task 5: `rudis-rtc` 12-slot 1080p `ShmVideoRing` (`AtomicU64`), IPC contracts, `VoiceGate::force_release` & `LiveKitMediaEngine`

**Объём:** результатов 3 · тестов 8 · вход ~36k · дифф ~540 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review concurrency ShmVideoRing seqlock and IPC contracts`
**Снимки:** нет

**Files:**
- Modify: `crates/rudis-rtc/src/ipc.rs`
- Modify: `crates/rudis-rtc/src/audio.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/audio.rs-map.md`, раздел `VoiceGate`)
- Modify: `crates/rudis-rtc/src/lib.rs`

**Interfaces:**
- Consumes: `VideoSlot`, `ScreenShareConfig`, `ScreenAudioMode`, `MediaEvent`, `trait MediaEngine` из Task 2.
- Produces: 12-слотовый 1080p `ShmVideoRing` (4 `SLOT_KIND_*`, 2-pass `read_new_frames`, `AtomicU64` + zero-padding), расширенные `WorkerCommand`/`WorkerEvent`, `VoiceGate::force_release()`, методы `LiveKitMediaEngine` (включая `refresh_screen_sources()` вне звонка и при `RUDIS_SYNTHETIC_MEDIA=1`, кэш `screen_volumes`, адаптивный `SHM_POLL_INTERVAL` `4 ms`/`8 ms`).

- [ ] **Step 1: Написать падающие юнит-тесты (8 тестов)**
  - `shm_ring_12_slots_1080p_four_slot_kinds`: запись и чтение `LocalPreview`, `Remote(u1)`, `LocalScreen`, `RemoteScreen(u2)` с 1080p буфером (`1920*1080*4`).
  - `shm_ring_two_pass_prevents_seq_inversion_and_skips_stale`: запись 20 кадров в один `VideoSlot` (с оборачиванием кольца) → `read_new_frames` отдаёт ровно 1 самый свежий кадр на `VideoSlot` в порядке возрастания `seq`, не перезаписывая `last_read_seq` на torn-слотах.
  - `shm_ring_atomic_u64_handles_non_multiple_of_8_payload`: запись/чтение payload длиной не кратной 8 (например, 13 байт) с zero-padding последнего `u64`-слова и точным срезом `payload_len`.
  - `voice_gate_force_release_bypasses_150ms_hold`: в `VoiceMode::PushToTalk` при активном hold-таймере `force_release()` немедленно закрывает гейт на следующем 10 мс фрейме; в `VoiceMode::Vad` вызов `force_release()` является no-op.
  - `ipc_screen_commands_and_events_serde_roundtrip`: сериализация/десериализация всех новых `WorkerCommand` и `WorkerEvent` (включая `ConnectionQualityChanged` со статой демки и без неё).
  - `refresh_screen_sources_dormant_outside_call_emits_empty_without_spawning_worker`: вне звонка `refresh_screen_sources()` не спавнит `rudis-media-worker` и немедленно эмитит `MediaEvent::ScreenSourcesUpdated { video: [], audio: [] }`.
  - `refresh_screen_sources_synthetic_mode_emits_synthetic_source_immediately`: при `RUDIS_SYNTHETIC_MEDIA=1` `refresh_screen_sources()` немедленно эмитит `MediaEvent::ScreenSourcesUpdated` с `rudis:synthetic:screen` без спавна воркера.
  - `screen_volumes_clamped_cached_and_replayed_on_join`: `set_screen_share_volume(uid, 3.0)` клампит в `2.0`, сохраняет в `EngineConfig.screen_volumes` и пересылает при `join_room`.

- [ ] **Step 2: Реализовать изменения в `ipc.rs`, `audio.rs`, `lib.rs`**
  - В `ipc.rs`:
    - `DEFAULT_SHM_SLOT_COUNT = 12`, `DEFAULT_SHM_SLOT_CAPACITY = 1920 * 1080 * 4`, `SLOT_KIND_LOCAL_SCREEN = 2`, `SLOT_KIND_REMOTE_SCREEN = 3`.
    - `write_frame` и `read_new_frames`: копирование payload исключительно через `AtomicU64` (выровненный 8-байтный буфер, дополнение нулями последнего слова при `len % 8 != 0`, срез до `payload_len` при чтении — без смешивания `AtomicU64`/`AtomicU32`).
    - 2-проходный `read_new_frames`: Проход 1 читает заголовки всех слотов `0..slot_count`, отсеивает torn/невалидные, выбирает max `seq` на каждый `VideoSlot` (обновляя `last_read_seq` пропущенных устаревших слотов только при валидном заголовке); Проход 2 копирует payload только победителей по возрастанию `seq` и обновляет `last_read_seq` строго после успешной финальной проверки seqlock.
    - Добавить 6 вариантов `WorkerCommand`, 7 вариантов `WorkerEvent` и 3 опциональных поля `#[serde(default)]` в `WorkerEvent::ConnectionQualityChanged` + маппинг в `into_media_event`.
  - В `audio.rs`: добавить `VoiceGate::force_release(&mut self)` (сбрасывает `hold_remaining_frames = 0` и `ptt_active = false`, не трогая `VoiceMode::Vad`).
  - В `lib.rs`:
    - Добавить `screen_volumes: HashMap<Uuid, f32>` и `active_high_fps_screen: AtomicBool` в `LiveKitMediaEngine`; переключение `SHM_POLL_INTERVAL` между `4 ms` (при активной 60 FPS демке) и `8 ms`.
    - Реализовать все 6 новых методов `MediaEngine`, включая `refresh_screen_sources()` вне звонка и при `RUDIS_SYNTHETIC_MEDIA=1` (заметка ревьюера #3).

- [ ] **Step 3: Проверить тесты `rudis-rtc` и закоммитить**
  - Run: `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-rtc --lib`
  - `git add crates/rudis-rtc/src/ipc.rs crates/rudis-rtc/src/audio.rs crates/rudis-rtc/src/lib.rs && git commit -m "feat(rtc): upgrade ShmVideoRing to 12x1080p AtomicU64, add screenshare IPC and VoiceGate force_release"`

---

### Task 6: `rudis-rtc` screen capture abstraction, synthetic backend, SIMD YUV scaler & Linux PulseAudio sink-input isolation

**Объём:** результатов 3 · тестов 6 · вход ~32k · дифф ~520 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review FFI ABI pulse_linux and YUV color conversion`
**Снимки:** нет

**Files:**
- Create: `crates/rudis-rtc/src/screen_capture/mod.rs`
- Create: `crates/rudis-rtc/src/screen_capture/synthetic.rs`
- Modify: `crates/rudis-rtc/src/pulse_linux/ffi.rs`
- Modify: `crates/rudis-rtc/src/pulse_linux/mod.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/pulse_linux_mod.rs-map.md`)
- Modify: `crates/rudis-rtc/src/lib.rs` (подключение `#[cfg(feature = "worker")] pub mod screen_capture;`)

**Interfaces:**
- Consumes: `ScreenShareConfig`, `ScreenAudioMode`, `ScreenSourceInfo`, `AudioAppSourceInfo` из Task 2; `libwebrtc::native::yuv_helper` под `feature = "worker"`.
- Produces: `CapturedVideoFrame`, `ScreenAudioPacket`, `trait ScreenCaptureHandle`, `scale_rgba_fit(src, src_w, src_h, max_w, max_h, dst) -> (u32, u32)`, `rgba_to_i420(...)`, `i420_to_abgr(...)`, `SyntheticScreenCapture` (`rudis:synthetic:screen` + 440 Гц), `pulse_linux::{list_sink_inputs, start_sink_input_monitor, start_default_sink_monitor}`.

- [ ] **Step 1: Написать падающие юнит-тесты (6 тестов)**
  - `scale_rgba_fit_preserves_aspect_and_even_dims`: вход `2560x1440` в `1920x1080` → `1920x1080`; вход `1920x1080` в `1280x720` → `1280x720`; нечётный вход `1365x767` в `1280x720` → чётные размеры без паники.
  - `simd_yuv_roundtrip_rgba_channel_order`: конвертация тестовых пикселей чистого красного `(255,0,0,255)`, зелёного `(0,255,0,255)` и синего `(0,0,255,255)` через `rgba_to_i420` → `i420_to_abgr` сохраняет порядок каналов R/G/B/A в пределах допуска YUV420 (не путает R и B!).
  - `synthetic_screen_capture_emits_video_and_440hz_audio`: `rudis:synthetic:screen` генерирует кадры целевого разрешения и 48 кГц моно 440 Гц аудио-пакеты (480 сэмплов / 10 мс); при `ScreenAudioMode::None` аудио не генерируется.
  - `stereo_to_mono_downmix_preserves_both_channels`: даунмикс `(L=1.0, R=0.0)` и `(L=0.0, R=1.0)` даёт `0.5` (правый канал не отбрасывается).
  - `pulse_linux_pa_sink_input_info_abi_layout` (`#[cfg(target_os = "linux")]`): проверка `size_of` / `align_of` и смещений полей `PaSinkInputInfo` против заголовков `libpulse` (`index`, `name`, `owner_module`, `client`, `sink`, `sample_spec`, `channel_map`, `volume`, `buffer_usec`, `sink_usec`, `resample_method`, `driver`, `mute`, `proplist`, `corked`, `has_volume`, `volume_writable`, `format`).
  - `pulse_linux_missing_optional_symbols_do_not_break_voice_calls` (`#[cfg(target_os = "linux")]`): отсутствие `pa_stream_set_monitor_stream` возвращает `ScreenAudioUnavailable` без паники и не ломает базовый `PulseLib`.

- [ ] **Step 2: Реализовать `screen_capture/{mod,synthetic}.rs` и расширить `pulse_linux/{ffi,mod}.rs`**
  - В `screen_capture/mod.rs`: типы захвата, `scale_rgba_fit` (переиспользование `dst: &mut Vec<u8>`), SIMD-обёртки над `libwebrtc::native::yuv_helper` (`abgr_to_i420` / `argb_to_i420` и `i420_to_abgr`), хелпер `downmix_stereo_to_mono_i16`, маршрутизация на `synthetic.rs` при `RUDIS_SYNTHETIC_MEDIA=1` или `source_id == "rudis:synthetic:screen"`.
  - В `screen_capture/synthetic.rs`: генератор тестового экрана (градиент + движущийся маркер кадра) и опционального 440 Гц синуса 48 кГц моно; при `source_id == "rudis:synthetic:screen-audio-fail"` симулирует отказ изоляции звука для интеграционного теста без фолбэка на `System`.
  - В `pulse_linux/ffi.rs` и `mod.rs`:
    - Загрузить 5 новых символов `libpulse.so.0` (`pa_context_get_sink_input_info_list`, `pa_proplist_gets`, `pa_stream_set_monitor_stream`, `pa_context_subscribe`, `pa_context_set_subscribe_callback`) строго как `Option<fn>`.
    - Не ослаблять фильтр микрофонов в `build_source_devices` / `PulseRecordStream::start`.
    - Реализовать `list_sink_inputs()` (возвращает `Vec<AudioAppSourceInfo>` с `pid`, `stream_id = index`, `label = application.name`) и захват: для `Application` — `pa_stream_set_monitor_stream(stream, idx) == 0` строго **до** `pa_stream_connect_record` с `PA_STREAM_DONT_MOVE` + подписка `PA_SUBSCRIPTION_EVENT_SINK_INPUT` (при удалении потока — коллбэк `ScreenAudioUnavailable`, без фолбэка на `.monitor`); для `System` — запись с `.monitor` активного sink с даунмиксом стерео → моно 48 кГц.

- [ ] **Step 3: Проверить тесты и clippy для `rudis-rtc` и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-rtc --lib screen_capture
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-rtc --lib pulse_linux
    ```
  - `git add crates/rudis-rtc/src/screen_capture/ crates/rudis-rtc/src/pulse_linux/ crates/rudis-rtc/src/lib.rs && git commit -m "feat(rtc): add screen_capture abstraction, synthetic backend, SIMD YUV and pulse_linux sink-input isolation"`

---

### Task 7: `rudis-rtc` OS screen & audio capture backends (Linux Wayland/PipeWire + X11, Windows WGC + WASAPI, macOS ScreenCaptureKit)

**Объём:** результатов 3 · тестов 5 · вход ~28k · дифф ~780 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review concurrency OS capture lifecycles and audio isolation`
**Снимки:** нет

**Files:**
- Create: `crates/rudis-rtc/src/screen_capture/linux.rs`
- Create: `crates/rudis-rtc/src/screen_capture/windows.rs`
- Create: `crates/rudis-rtc/src/screen_capture/macos.rs`
- Modify: `crates/rudis-rtc/src/screen_capture/mod.rs`

**Interfaces:**
- Consumes: `ScreenCaptureHandle`, `CapturedVideoFrame`, `ScreenAudioPacket`, `downmix_stereo_to_mono_i16`, `pulse_linux` из Task 6.
- Produces: OS-бэкенды захвата видео и звука для Linux (Wayland `ashpd`+`pipewire`, X11 `x11rb`), Windows (`windows-capture = "=2.0.1"` + `wasapi = "0.29.0"`), macOS (`objc2-screen-capture-kit = "0.3"`), подключённые в `screen_capture/mod.rs`.

- [ ] **Step 1: Написать юнит-тесты чистой логики выбора режимов/курсора/матрицы SCStream (5 тестов)**
  - `linux_wayland_cursor_mode_selection`: при отсутствии `Embedded` в `available_cursor_modes` выбирается `Metadata` или `Hidden` (портал не падает).
  - `linux_backend_selector_wayland_vs_x11`: `WAYLAND_DISPLAY` / `XDG_SESSION_TYPE=wayland` → Wayland; `DISPLAY` → X11; иначе `Unavailable`.
  - `windows_audio_mode_never_falls_back_to_system_on_app_failure`: чистая функция политики обработки ошибки активации WASAPI `Application` возвращает `ScreenAudioUnavailable` без попытки `System`.
  - `macos_scstream_topology_matrix`: проверка матрицы 1-stream vs 2-stream для всех 6 комбинаций `(Window|Monitor) × (None|Application|System)` и поведения на macOS `12.3..12.7` (видео работает, аудио → `ScreenAudioUnavailable`).
  - `screen_capture_drop_stops_session_cleanly`: остановка сессии освобождает поток/каналы без дедлока.

- [ ] **Step 2: Реализовать `linux.rs`, `windows.rs`, `macos.rs` и подключить в `screen_capture/mod.rs`**
  - `linux.rs` (`#[cfg(target_os = "linux")]`):
    - **Wayland (`ashpd` + `pipewire`):** проверять `available_source_types` и `available_cursor_modes` до `select_sources`; `create_session` → `select_sources` → `start` → `open_pipe_wire_remote` → `Context::connect_fd`; хранить `Session` + `Core` + `Stream` внутри `CaptureSession` (чтобы смена качества не открывала портал повторно); использовать `pipewire-serial` / `target.object` при portal v6; CPU-буферы `MemFd`/`MemPtr`; `ResponseError::Cancelled` → `ScreenShareStopped { reason: None }`; сигнал `Closed` → остановка.
    - **X11 (`x11rb`):** RandR-мониторы и `_NET_CLIENT_LIST` окна (`_NET_WM_PID`, `_NET_WM_NAME`), MIT-SHM `GetImage` с fallback на обычный `GetImage`, `Composite::name_window_pixmap` с обработкой resize/unmap/destroy.
    - **Linux аудио:** делегирует в `pulse_linux` (Task 6).
  - `windows.rs` (`#[cfg(windows)]`):
    - **Видео:** `windows-capture = "=2.0.1"`, перечисление мониторов (`EnumDisplayMonitors`) и видимых не-cloaked окон (`EnumWindows` + `GetWindowThreadProcessId`), закрытие окна → `ScreenShareStopped { reason: Some("Окно закрыто") }`.
    - **Звук:** `wasapi = "0.29.0"` на выделенном MTA COM-потоке (`PendingActivation::join()?`), `Direction::Capture` + `ShareMode::Shared`, явный `WaveFormat` (48 кГц) + `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY` (без `get_mixformat()` / `get_buffer_size()`) для обоих process-loopback режимов (`Application` `include=true` и `System` `exclude_pid=std::process::id(), include=false`); при ошибке `Application` — без фолбэка на `System`, эмитить `ScreenAudioUnavailable`; на ОС `< 20348` при явном `System` — render-device loopback с переоткрытием при смене устройства.
  - `macos.rs` (`#[cfg(target_os = "macos")]`):
    - `objc2-screen-capture-kit = "0.3"` строго под `feature = "worker"`; проверка `NSProcessInfo.operatingSystemVersion >= 13.0` + `respondsToSelector:` перед вызовом `capturesAudio` / `excludesCurrentProcessAudio`.
    - Точная реализация 6-ячеечной матрицы `Window`/`Monitor` × `None`/`Application`/`System` (§4.4, включая лёгкий 2×2 аудио-`SCStream` для изоляции звука окна без утечки соседних окон).
    - Ошибка TCC Screen Recording → понятное сообщение без цикла перезапуска.

- [ ] **Step 3: Проверить сборку и тесты `rudis-rtc` и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-rtc --lib screen_capture
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo clippy -p rudis-rtc --all-targets -- -D clippy::all
    ```
  - `git add crates/rudis-rtc/src/screen_capture/ && git commit -m "feat(rtc): implement Linux Wayland/X11, Windows WGC/WASAPI and macOS ScreenCaptureKit backends"`

---

### Task 8: `rudis-media-worker` LiveKit screenshare publishing, `TrackSid` routing, `UpdateScreenShare`, `stats.rs` & `audio_io` mixing

**Объём:** результатов 3 · тестов 8 · вход ~44k · дифф ~760 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review concurrency media_worker TrackSid routing and teardown`
**Снимки:** нет

**Files:**
- Create: `crates/rudis-rtc/src/bin/media_worker/screen_share.rs`
- Modify: `crates/rudis-rtc/src/bin/media_worker.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/media_worker.rs-map.md`, разделы `AudioSwitchTracker`, `RoomEvent`, `pump_remote_video_stream`, `teardown_room_streams`, `main select!`)
- Modify: `crates/rudis-rtc/src/bin/media_worker/audio_io.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/audio_io.rs-map.md`)
- Modify: `crates/rudis-rtc/src/stats.rs`

**Interfaces:**
- Consumes: `WorkerCommand`, `WorkerEvent`, `ShmVideoRing`, `VoiceGate::force_release` (Task 5); `screen_capture` (Tasks 6–7).
- Produces: полный жизненный цикл публикации/обновления/остановки демки и звука в `rudis-media-worker`, `TrackSid`-маршрутизация удалённых видео/аудио треков, микширование `screen_audio_queues` в `audio_io.rs` (включая `SYNTHETIC_AUDIO_OUTPUT_ID`), извлечение `screen_codec`/`screen_hw_encoder`/`screen_bitrate_kbps` в `stats.rs`.

- [ ] **Step 1: Написать падающие юнит-тесты (8 тестов)**
  - `screen_publish_options_match_spec_presets_and_flexfec`: проверка `build_screen_publish_options(cfg, hw_h264)` для всех 4 пресетов (`720p30/60`, `1080p30/60`), `simulcast == false`, `fec == FecProtection::adaptive()`, `degradation_preference` (`MaintainFramerate` vs `MaintainResolution`), `H264+Hardware` vs `VP8+Auto`, и имени трека `"screen:720p60"` / парсера номинального FPS.
  - `update_screen_share_publish_error_tears_down_video_and_audio`: при ошибке `publish_track` нового видео во время `UpdateScreenShare` останавливается и `CaptureSession`, и локальный аудио-захват, и снимается `screen_audio_sid` (Review Focus F1).
  - `local_track_republished_filters_by_source_and_checks_video_audio_sid_independently`: `LocalTrackRepublished` игнорирует `Camera`/`Microphone`, обновляет `screen_video_sid`/`screen_audio_sid` независимо по `previous_sid` и снимает устаревший `publication.sid()` (Review Focus F2).
  - `track_sid_routing_isolates_camera_screen_voice_and_screen_audio`: `TrackUnsubscribed` видео не удаляет голосовые очереди; `TrackSource::Unknown` видео принимается как `Camera` только если у `peer_id` нет активной камеры; невалидный UUID пропускается; `ParticipantDisconnected` чистит все `TrackSid` пира и эмитит `active: false`.
  - `screen_gen_stale_async_outcome_drops_without_publishing`: поздний `ScreenShareOutcome` с устаревшим `screen_gen` после `StopScreenShare`/`Leave` освобождает ресурсы и не публикует трек.
  - `audio_io_mixes_voice_and_screen_audio_with_independent_volumes_and_deafen`: в ветке `SYNTHETIC_AUDIO_OUTPUT_ID` дренируются `voice_queues` (`peer_volumes`) и `screen_audio_queues` (`screen_volumes`), суммируются до `soft_clip` и `apm.process_reverse_stream`, а `deafened = true` глушит оба.
  - `screen_audio_unavailable_keeps_video_active_without_system_fallback`: при отказе аудио-захвата (`rudis:synthetic:screen-audio-fail`) видео-трек остаётся активным и эмитится `WorkerEvent::ScreenAudioUnavailable`.
  - `stats_extracts_active_screen_codec_hw_and_bitrate`: `stats.rs` извлекает `screen_codec`, `screen_hw_encoder`, `screen_bitrate_kbps` из `SessionStats` (и `None` при отсутствии активной демки).

- [ ] **Step 2: Реализовать `media_worker/screen_share.rs`, `media_worker.rs`, `audio_io.rs` и `stats.rs`**
  - В `media_worker/screen_share.rs`:
    - Разделить `CaptureSession` (владеет источником захвата, параметрами скейла/пейсера и `Arc<Mutex<Option<NativeVideoSource>>>`) и `ScreenVideoPublisher` (`NativeVideoSource`, `LocalVideoTrack`, `TrackSid`) + `ScreenAudioPublisher` (`NativeAudioSource` 48 кГц моно, `LocalAudioTrack`, `TrackSid`, `dtx: false, red: true, max_bitrate: 96_000`, в обход `VoiceGate` и APM).
    - Однократная кэшированная проба HW H264: `PeerConnectionFactory::default().video_encoder_codecs(VideoEncoderBackend::Hardware)` содержит `libwebrtc::video_codec::VideoCodec::H264` → `livekit::options::VideoCodec::H264` + `livekit::options::VideoEncoderBackend::Hardware` (при ошибке `publish_track` — откат на `VP8` + `Auto`); иначе сразу `VP8` + `Auto`.
    - Пайплайн кадров: `DropOldest(2)` + монотонный пейсер (проверяет `bool`-возврат `capture_frame`), локальное превью в `ShmVideoRing` (`VideoSlot::LocalScreen`) ограничено `<= 1280x720 @ 30 FPS`.
    - `UpdateScreenShare`: audio-only не трогает видео; при смене видео `*sink = None` до `unpublish_track(old_sid)`, без перезапуска `CaptureSession`; при ошибке `publish_track` — полный teardown видео + аудио (`stop` + `unpublish` `screen_audio_sid`) + `ScreenShareStopped { reason: Some(...) }`.
  - В `media_worker.rs`:
    - Асинхронный отменяемый запуск `StartScreenShare` / `UpdateScreenShare` с `screen_gen: u64` (по образцу `AudioSwitchTracker`), `ListScreenSources` в `spawn_blocking`.
    - Индексация удалённых треков по `TrackSid` (`(peer_id, TrackSource)`): `Screenshare` → `VideoSlot::RemoteScreen(peer_id)` + `publication.set_fec_protection(FecProtection::adaptive())` + даунскейл `>1920x1080` + SIMD `i420_to_abgr`; `ScreenshareAudio` → `screen_audio_queues` (без `SpeakingChanged`/`RemoteAudioLevel`).
    - `LocalTrackRepublished` с фильтром по `TrackSource::{Screenshare, ScreenshareAudio}` и независимой сверкой `previous_sid`.
    - `WorkerCommand::ForcePttRelease` → `VoiceGate::force_release()`.
    - В `teardown_room_streams` / `Disconnected`: полная очистка локальной и удалённых демок.
  - В `audio_io.rs`: дренаж `voice_queues` + `screen_audio_queues` с `screen_volumes` (включая ветку `SYNTHETIC_AUDIO_OUTPUT_ID`) до `soft_clip` и `apm.process_reverse_stream`, `deafened` глушит оба.
  - В `stats.rs`: извлечение `screen_codec`, `screen_hw_encoder`, `screen_bitrate_kbps` из `SessionStats` при активном `screen_video_sid` и проброс в `WorkerEvent::ConnectionQualityChanged`.

- [ ] **Step 3: Проверить тесты и clippy `rudis-rtc` и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-rtc
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo clippy -p rudis-rtc --all-targets -- -D clippy::all
    ```
  - `git add crates/rudis-rtc/src/ && git commit -m "feat(rtc): implement media-worker screenshare publishing, TrackSid routing, audio mixing and stats"`

---

### Task 9: `rudis-text` `Icon::Monitor`, `rudis-ui` input/action extensions, `sidebar_voice` LIVE badge & `call_panel` draggable splitter + HUD

**Объём:** результатов 3 · тестов 6 · вход ~38k · дифф ~420 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** `call_grid_splitter_default`, `call_grid_splitter_dragged`, `sidebar_voice_live_badge`

**Files:**
- Modify: `crates/rudis-text/src/icons/icons.txt`
- Modify: `crates/rudis-ui/src/lib.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/rudis_ui_lib.rs-map.md`, разделы `UiCursor`, `MouseButtonKind`, `UiInputEvent`, `UiAction`, `active_video_slots`, layout call panel)
- Modify: `crates/rudis-ui/src/sidebar_voice.rs`
- Modify: `crates/rudis-ui/src/call_panel.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/call_panel.rs-map.md`, разделы `desired_top_height_dp`, `render_active_call` HUD)

**Interfaces:**
- Consumes: `VideoSlot::{LocalScreen, RemoteScreen}`, `ConnectionQuality` (screen stats), `ActiveCallState::local_screen_share`, `CallParticipantView::screen_sharing`, `ClientSettingsView::call_panel_height_dp` из Task 2.
- Produces: `Icon::Monitor`, `UiCursor::NsResize`, `MouseButtonKind::{Back, Forward}`, `UiInputEvent::KeyDown`/`KeyUp { physical_key: Option<HotkeyKey>, .. }`, `UiAction::{SetWindowFullscreen(bool), ConfigureSystemHotkeys, RequestHotkeyPermission}`, `active_video_slots()` с экранами, бейдж `LIVE`/монитор в `sidebar_voice.rs`, перетаскиваемая шторка 6dp и строка HUD демки в `call_panel.rs`.

- [ ] **Step 1: Написать падающие UI-тесты (6 тестов в `crates/rudis-ui/tests/call_settings.rs` или новом тесте)**
  - `splitter_drag_updates_height_and_persists_on_mouse_up`: перетаскивание 6dp шторки вниз/вверх обновляет высоту и на `MouseUp` эмитит `CoreCommand::UpdateClientSettings` с новым `call_panel_height_dp`; двойной клик сбрасывает на дефолт.
  - `splitter_clamps_safely_on_480x360_and_preserves_height_when_collapsed`: на окне `480x360` кламп оставляет чату `>= 120dp` (без паники и отрицательных высот); сворачивание (`collapsed = true`) не стирает `call_panel_height_dp` (Review Focus F5).
  - `active_video_slots_includes_local_and_remote_screens`: `active_video_slots()` возвращает `VideoSlot::LocalScreen` при `local_screen_share.is_some()` и `VideoSlot::RemoteScreen(uid)` при `p.screen_sharing`.
  - `sidebar_voice_renders_live_badge_for_local_and_remote_sharers`: в `sidebar_voice.rs` строки участников с активной демкой (локальной и удалённой) включают индикатор `LIVE` / `Icon::Monitor`.
  - `call_panel_hud_formats_active_screen_codec_hw_and_bitrate`: при `screen_codec = Some("H264"), screen_hw_encoder = Some(true), screen_bitrate_kbps = Some(4200)` в HUD появляется компактная подпись `H264 HW · 4.2 Mbps` (или `4200 kbps`), а при `None` строка не рисуется.
  - `icon_monitor_exists_and_parses`: `rudis_text::icons::Icon::Monitor` компилируется и возвращает непустую геометрию.

- [ ] **Step 2: Реализовать изменения в `icons.txt`, `lib.rs`, `sidebar_voice.rs`, `call_panel.rs`**
  - В `crates/rudis-text/src/icons/icons.txt`: добавить `monitor` (24×24 SVG из `rect`/`path` совместимый с `build.rs` парсером → `Icon::Monitor`).
  - В `crates/rudis-ui/src/lib.rs` (следить за лимитом `< 1500` строк!):
    - Добавить `UiCursor::NsResize`, `MouseButtonKind::{Back, Forward}`, поле `physical_key: Option<HotkeyKey>` в `UiInputEvent::KeyDown` и `UiInputEvent::KeyUp` (обновить существующие вызовы в тестах `rudis-ui`/`rudis-headless` с `physical_key: None`), варианты `UiAction::{SetWindowFullscreen(bool), ConfigureSystemHotkeys, RequestHotkeyPermission}`.
    - Расширить `active_video_slots()` слотами `VideoSlot::LocalScreen` и `VideoSlot::RemoteScreen(p.user_id)`.
  - В `crates/rudis-ui/src/sidebar_voice.rs`:
    - Прокинуть `screen_sharing` (для локального — `active_call.local_screen_share.is_some()`, для удалённых — `p.screen_sharing`) в `ParticipantRowSpec` и рисовать компактную иконку `Icon::Monitor` + пилюлю `LIVE` в цепочке справа налево до `Icon::Video`.
  - В `crates/rudis-ui/src/call_panel.rs`:
    - 6dp горизонтальная шторка между нижней границей не-свёрнутой панели звонка и чатом: hover-подсветка, `UiCursor::NsResize`, drag с клампом `min_call_h = 160.0_f32.min((center_h - 120.0).max(80.0))`, `max_call_h = (center_h - 120.0).max(min_call_h)`, сохранение `call_panel_height_dp` на `MouseUp`, сохранение при `collapsed = true`, сброс на дефолт по double-click.
    - В HUD качества связи (`render_active_call`): при наличии `screen_codec`/`screen_bitrate_kbps` в `snapshot.connection_quality` выводить компактную метку кодека/HW/битрейта демки.

- [ ] **Step 3: Проверить сборку и тесты `rudis-text` и `rudis-ui` и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-text -p rudis-ui
    ```
  - `git add crates/rudis-text/ crates/rudis-ui/ && git commit -m "feat(ui): add Icon::Monitor, input/action extensions, sidebar LIVE badge, call splitter and HUD"`

---

### Task 10: `rudis-ui` Discord-style `CallTile`, Focus/Fullscreen modes, `VolumeTarget::{Voice, Screen}`, `CallButton::ScreenShare` & `audio_warning` banner

**Объём:** результатов 3 · тестов 7 · вход ~42k · дифф ~720 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review UI state transitions Focus Fullscreen and Esc priority`
**Снимки:** `call_grid_with_screen_tile`, `call_focus_with_banner_and_volume`, `call_fullscreen_screen`

**Files:**
- Create: `crates/rudis-ui/src/call_panel_screen.rs`
- Modify: `crates/rudis-ui/src/call_panel.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/call_panel.rs-map.md`, разделы `CallButton`, `CallPanelState`, `compute_call_layout`, `VolumePopoverState`)
- Modify: `crates/rudis-ui/src/call_panel_overlay.rs`
- Modify: `crates/rudis-ui/src/lib.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/rudis_ui_lib.rs-map.md` — приоритет `Esc` и полноэкранное скрытие сайдбара/чата)

**Interfaces:**
- Consumes: `Icon::Monitor`, `UiAction::SetWindowFullscreen`, `VideoSlot::{LocalScreen, RemoteScreen}` (Task 9); `CoreCommand::{StopScreenShare, UpdateScreenShare, DismissScreenAudioWarning, SetScreenShareVolume}` (Task 2).
- Produces: `CallTile::{Participant(Uuid), ScreenShare { user_id, is_local }}`, `CallViewMode::{Grid, Focus(CallTile)}`, `VolumeTarget::{Voice(Uuid), Screen(Uuid)}`, `CallButton::ScreenShare`, меню активной демки, баннер `audio_warning`, полноэкранный режим с приоритетом `Esc`.

- [ ] **Step 1: Написать падающие UI-тесты (7 тестов)**
  - `call_grid_creates_separate_tiles_for_participants_and_screenshares`: при 2 участниках и 1 демке строятся 3 плитки (`Participant`, `Participant`, `ScreenShare`); видео демки использует `contain` без обрезки, рисует бейдж `720p 60 FPS` (без `0 FPS`, если `fps == 0`) и `В ЭФИРЕ`.
  - `click_tile_enters_focus_and_debounce_holds_1500ms_on_republish`: клик по плитке переводит в `Focus(tile)`; при `screen_sharing = false` фокус держится `1500 ms` (смена качества на лету не выкидывает в `Grid`), а по истечении `1500 ms` возвращается в `Grid`.
  - `fullscreen_toggle_and_auto_exit_on_leave_or_minimize`: клик «На весь экран» эмитит `UiAction::SetWindowFullscreen(true)` и скрывает сайдбар/чат; `LeaveCall`, `MinimizeToTray` или окончательное завершение сфокусированной демки эмитит `UiAction::SetWindowFullscreen(false)`.
  - `esc_priority_popover_before_fullscreen_before_normal`: при открытом поповере громкости в `Fullscreen` первый `Esc` закрывает поповер (оставляя `Fullscreen`), второй `Esc` выходит из `Fullscreen` в `Focus` (Review Focus F5).
  - `volume_popover_targets_screen_audio_only_for_remote_with_audio`: `VolumeTarget::Screen(uid)` доступен только для `!is_local && screen_audio_active` и эмитит `CoreCommand::SetScreenShareVolume`; для `Participant` — `VolumeTarget::Voice(uid)`.
  - `call_button_screenshare_compact_bar_and_active_menu`: 6 кнопок панели не выходят за ширину при узком окне (адаптивный компактный режим); при активной демке клик по «Экран» открывает меню («Изменить качество / звук», «Остановить эфир»), которое закрывается по клику вне или `Esc`.
  - `audio_warning_banner_enables_system_audio_or_dismisses`: клик «Включить общий звук» эмитит `CoreCommand::UpdateScreenShare` с `ScreenAudioMode::System`; клик `×` эмитит `CoreCommand::DismissScreenAudioWarning`.

- [ ] **Step 2: Реализовать `call_panel_screen.rs` и интегрировать в `call_panel.rs`, `call_panel_overlay.rs`, `lib.rs`**
  - Вынести логику `CallTile`, `CallViewMode`, раскладку `Focus` (главная сцена + верхняя строка «Экран <Имя>»/«Сетка»/«На весь экран» + сворачиваемая лента миниатюр), debounce-таймер `1500 ms`, `contain`-прямоугольник, бейджи `720p 60 FPS` / `В ЭФИРЕ`, баннер `audio_warning` и меню активной демки в новый модуль `crates/rudis-ui/src/call_panel_screen.rs` (чтобы `call_panel.rs` и `lib.rs` оставались `< 1500` строк!).
  - В `call_panel.rs` и `call_panel_overlay.rs`: заменить `user_id` в `VolumePopoverState` на `target: VolumeTarget`, добавить `CallButton::ScreenShare` с адаптивным сжатием подписей при `snapped.w < total_w + 24.0`, подключить рендер и хит-тесты из `call_panel_screen.rs`.
  - В `lib.rs`: при `call_panel.is_fullscreen()` отдавать панели звонка весь viewport (скрывая сайдбар, чат и список участников), реализовать приоритет `Esc` `(1) modal/popover/capture -> (2) Fullscreen->Focus -> (3) normal`, и автовыход из fullscreen при `LeaveCall`/`MinimizeToTray`.

- [ ] **Step 3: Проверить тесты `rudis-ui` и лимит строк (< 1500) и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui
    wc -l crates/rudis-ui/src/lib.rs crates/rudis-ui/src/call_panel.rs crates/rudis-ui/src/call_panel_screen.rs crates/rudis-ui/src/call_panel_overlay.rs
    ```
  - `git add crates/rudis-ui/ && git commit -m "feat(ui): add Discord-style call tiles, Focus/Fullscreen modes, screen volume and audio warning banner"`

---

### Task 11: `rudis-ui` `ScreenSharePickerModal` (Vesktop-style Start/Update modal)

**Объём:** результатов 1 · тестов 6 · вход ~30k · дифф ~480 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** `picker_start_modal`, `picker_update_modal`, `picker_linux_system_echo_warning`

**Files:**
- Create: `crates/rudis-ui/src/screen_share_picker.rs`
- Modify: `crates/rudis-ui/src/lib.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/rudis_ui_lib.rs-map.md` — состояние и рендер/ввод модалки)
- Modify: `crates/rudis-ui/src/call_panel.rs` (открытие модалки в режиме `Start` по кнопке «Экран» и в режиме `Update` из меню активной демки)

**Interfaces:**
- Consumes: `ScreenSourceInfo`, `AudioAppSourceInfo`, `ScreenShareConfig`, `ScreenResolution`, `ScreenFrameRate`, `ScreenContentType`, `ScreenAudioMode`, `CoreCommand::{RefreshScreenSources, StartScreenShare, UpdateScreenShare}` (Task 2); `Icon::Monitor` (Task 9).
- Produces: `ScreenSharePickerModal` (`open_start(...)`, `open_update(...)`, `is_open()`, `render(...)`, `handle_event(...)`).

- [ ] **Step 1: Написать падающие UI-тесты (6 тестов)**
  - `picker_start_disabled_when_no_source_selected`: при пустом списке источников и не-Wayland кнопка «Начать эфир» неактивна и клик по ней не эмитит `StartScreenShare`.
  - `picker_start_selects_window_defaults_to_app_audio_and_emits_start`: выбор окна ставит по умолчанию `ScreenAudioMode::Application`, `Smoothness`, `720p`/`30` (или `screen_share_defaults`) и по «Начать эфир» эмитит `CoreCommand::StartScreenShare`.
  - `picker_update_mode_hides_source_picker_and_emits_update`: в режиме `Update` выбор источника скрыт/зафиксирован, кнопка называется «Применить» и эмитит `CoreCommand::UpdateScreenShare`.
  - `picker_linux_monitor_defaults_none_and_warns_on_system_echo`: для экрана на Linux (флаг платформы/политики `supports_system_audio_exclusion = false`) дефолт звука — `None`, а выбор `System` показывает предупреждение об эхе.
  - `picker_monitor_app_audio_disabled_without_selected_app_stream`: для целого экрана вариант «Звук приложения» недоступен без выбранного конкретного аудиопотока из списка (с пояснением).
  - `picker_wayland_portal_card_allows_start_without_prelisted_window`: при наличии источника `ScreenSourceKind::Portal` показывается информационная карточка о системном окне портала и «Начать эфир» активна.

- [ ] **Step 2: Реализовать `crates/rudis-ui/src/screen_share_picker.rs` и подключить в `call_panel.rs` и `lib.rs`**
  - Вкладки «Окна» | «Экраны» (или карточка Wayland-портала), список источников с кнопкой «Обновить» (`CoreCommand::RefreshScreenSources`).
  - Сегментированные переключатели: Разрешение (`720p` | `1080p`), Частота кадров (`30 FPS` | `60 FPS`), Тип контента (`Плавность (игры)` | `Чёткость (текст)` + 1-строчная подсказка).
  - Выпадающий список «Источник звука» (`Звук приложения`, `Весь звук системы`, `Без звука` + обнаруженные аудиопотоки `screen_audio_sources`) + «Обновить».
  - Кнопки «Отмена» (`Esc` тоже закрывает) и «Начать эфир» / «Применить».

- [ ] **Step 3: Проверить тесты `rudis-ui` и закоммитить**
  - Run: `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui`
  - `git add crates/rudis-ui/ && git commit -m "feat(ui): add Vesktop-style ScreenSharePickerModal for Start and live Update"`

---

### Task 12: `rudis-ui` `SettingsTab::Hotkeys` & in-focus hotkey anti-double / fallback

**Объём:** результатов 2 · тестов 7 · вход ~34k · дифф ~540 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review hotkey anti-double and PTT capture failsafe`
**Снимки:** `settings_hotkeys_filled`, `settings_hotkeys_capturing`, `settings_hotkeys_permission_required`

**Files:**
- Create: `crates/rudis-ui/src/settings_hotkeys_tab.rs`
- Modify: `crates/rudis-ui/src/settings_modal.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/settings_modal.rs-map.md`, разделы `SettingsTab`, `AudioVideo` PTT row)
- Modify: `crates/rudis-ui/src/lib.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/rudis_ui_lib.rs-map.md`, раздел `handle_in_focus_hotkeys`)

**Interfaces:**
- Consumes: `GlobalHotkeyAction`, `HotkeyKey`, `ModifierSet`, `HotkeyBinding`, `GlobalHotkeysConfig`, `GlobalHotkeyBackendStatus`, `CoreCommand::ForcePttRelease` (Task 2); `UiInputEvent::KeyDown/KeyUp { physical_key }`, `MouseButtonKind::{Back, Forward}`, `UiAction::{ConfigureSystemHotkeys, RequestHotkeyPermission}` (Task 9).
- Produces: `SettingsTab::Hotkeys`, `UiApp::is_capturing_hotkey() -> bool`, логика анти-дубля и фолбэка в `handle_in_focus_hotkeys`.

- [ ] **Step 1: Написать падающие UI-тесты (7 тестов)**
  - `hotkeys_tab_captures_modifiers_and_mouse4_and_cancels_on_esc`: запись биндинга принимает `Ctrl+Shift+KeyV` и `Mouse4`, `Esc` отменяет запись без изменения настроек; старт записи немедленно эмитит `CoreCommand::ForcePttRelease` (Review Focus F4).
  - `hotkeys_tab_detects_duplicate_bindings_and_allows_clear`: назначение уже занятой комбинации показывает предупреждение о дубле; кнопка «Очистить» обнуляет биндинг (включая PTT) и синхронизируется со строкой PTT на вкладке `AudioVideo`.
  - `hotkeys_tab_status_card_actions_portal_and_permission`: при `PortalConfigured` кнопка «Настроить в системе» эмитит `UiAction::ConfigureSystemHotkeys`; при `PermissionRequired` кнопка «Запросить доступ» эмитит `UiAction::RequestHotkeyPermission`.
  - `in_focus_hotkeys_skips_actions_bound_globally_anti_double`: если `GlobalHotkeyBackendStatus::Active { bound_actions }` содержит `PushToTalk` и `ToggleMute`, `handle_in_focus_hotkeys` их пропускает (нет двойного срабатывания).
  - `in_focus_hotkeys_handles_all_three_actions_when_backend_unavailable`: при `Unavailable` / `PermissionRequired` (или не привязанном на портале действии) `handle_in_focus_hotkeys` обрабатывает PTT (subset-модификаторы + Mouse4/5), Mute и Deafen (exact-модификаторы), а при `toggle_mute == None` сохраняет локальный `M`.
  - `in_focus_hotkeys_text_input_suppresses_pressed_but_delivers_ptt_release`: при фокусе в текстовом поле одиночная печатаемая клавиша/`Space` не включает PTT, но `KeyUp` активного PTT доставляется всегда (Review Focus F4).
  - `settings_tab_hotkeys_persists_canonical_hotkey_key_not_winit_other`: сохранение биндинга не пишет сырые `Other(u32)` и обновляет `ClientSettingsView.hotkeys`.

- [ ] **Step 2: Реализовать `settings_hotkeys_tab.rs`, обновить `settings_modal.rs` и `lib.rs`**
  - В `settings_hotkeys_tab.rs`:
    - Карточка статуса глобального бэкенда (`Active`, `PortalConfigured` + «Настроить в системе», `PermissionRequired` + «Запросить доступ», `Unavailable` + подсказка про фокус; на Windows — строка про игры от Администратора).
    - 3 строки (`Push-to-Talk (удержание)`, `Вкл/выкл микрофона (Mute)`, `Вкл/выкл звука (Deafen)`): кнопка назначения, «Очистить», индикация дубля.
    - Чистый хелпер `dispatch_in_focus_hotkeys(...)` (вынесенный из `lib.rs` для соблюдения лимита `< 1500` строк!).
  - В `settings_modal.rs`: добавить `SettingsTab::Hotkeys` («Горячие клавиши»), синхронизировать отображение/редактирование PTT на вкладке `AudioVideo` с `hotkeys.push_to_talk`, при входе в `capturing_hotkey: None -> Some(_)` немедленно эмитить `CoreCommand::ForcePttRelease`.
  - В `lib.rs`: делегировать `handle_in_focus_hotkeys` в `settings_hotkeys_tab::dispatch_in_focus_hotkeys` и экспортировать `UiApp::is_capturing_hotkey(&self) -> bool`.

- [ ] **Step 3: Проверить тесты `rudis-ui` и лимит строк (< 1500) и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui
    wc -l crates/rudis-ui/src/lib.rs crates/rudis-ui/src/settings_modal.rs crates/rudis-ui/src/settings_hotkeys_tab.rs
    ```
  - `git add crates/rudis-ui/ && git commit -m "feat(ui): add SettingsTab::Hotkeys, capture failsafe and in-focus anti-double fallback"`

---

### Task 13: `rudis-desktop` `hotkeys_bridge.rs` & `main.rs` integration

**Объём:** результатов 2 · тестов 6 · вход ~34k · дифф ~380 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review desktop event loop and hotkey bridge`
**Снимки:** нет

**Files:**
- Create: `crates/rudis-desktop/src/hotkeys_bridge.rs`
- Modify: `crates/rudis-desktop/src/main.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/desktop_main.rs-map.md`, разделы `active_video_streaming`, `detect_ui_zoom_shortcut`, `WindowEvent::KeyboardInput`/`MouseInput`, `UiAction` dispatch)

**Interfaces:**
- Consumes: `HotkeyKey`, `GlobalHotkeysConfig`, `GlobalHotkeyBackendStatus`, `CoreCommand::{SetPttActive, ForcePttRelease, ToggleMute, ToggleDeafen, UpdateGlobalHotkeyStatus}` (Task 2); `PlatformHotkey*`, `PlatformHotkeyEvent`, `GlobalHotkeyBackend`, `WindowHost::set_fullscreen` (Tasks 3–4); `UiInputEvent::KeyDown/KeyUp { physical_key }`, `MouseButtonKind::{Back, Forward}`, `UiAction::{SetWindowFullscreen, ConfigureSystemHotkeys, RequestHotkeyPermission}`, `UiApp::is_capturing_hotkey()` (Tasks 9, 12).
- Produces: полная связка глобальных хоткеев, физических клавиш, `Mouse4`/`Mouse5`, `Fullscreen` и `active_video_streaming` в `rudis-desktop`.

- [ ] **Step 1: Написать падающие юнит-тесты в `crates/rudis-desktop/src/hotkeys_bridge.rs` (6 тестов)**
  - `bridge_roundtrip_platform_and_core_hotkey_types`: 1:1 конвертация всех вариантов `PlatformHotkeyKey` ↔ `HotkeyKey`, `PlatformModifierSet` ↔ `ModifierSet`, `PlatformHotkeysConfig` ↔ `GlobalHotkeysConfig`, `PlatformHotkeyBackendStatus` ↔ `GlobalHotkeyBackendStatus`.
  - `bridge_winit_physical_key_to_hotkey_key`: маппинг `winit::keyboard::PhysicalKey::Code(...)` → `Option<HotkeyKey>` для букв, цифр, `F1..F24`, `Space`, навигации, numpad.
  - `bridge_translates_force_ptt_release_one_to_one`: `PlatformHotkeyEvent::ForcePttRelease` транслируется строго в `CoreCommand::ForcePttRelease` (заметка ревьюера #4).
  - `bridge_text_input_suppresses_unmodified_printable_pressed_only`: при `window_focused && text_input_focused` подавляется `Pressed` биндинга без модификаторов на печатаемую клавишу/`Space`, но `Pressed` с модификатором (`Ctrl+V`) и любой `Released(PushToTalk)` / `ForcePttRelease` доставляются всегда (Review Focus F4).
  - `bridge_paused_during_capture_drops_pressed_and_allows_status`: при `capturing_hotkey == true` события `Pressed` не уходят в `CoreCommand`, а `StatusChanged` обновляется.
  - `bridge_mute_deafen_dispatch_does_not_play_duplicate_desktop_sound`: `Pressed(ToggleMute)` / `Pressed(ToggleDeafen)` эмитит ровно `CoreCommand::ToggleMute` / `CoreCommand::ToggleDeafen` (звук играет только `CallFsm`).

- [ ] **Step 2: Реализовать `hotkeys_bridge.rs` и интегрировать в `crates/rudis-desktop/src/main.rs`**
  - В `hotkeys_bridge.rs`: чистые функции конвертации `PlatformHotkey*` ↔ `rudis-core`, `winit::keyboard::PhysicalKey` ↔ `HotkeyKey`, трансляция `PlatformHotkeyEvent` → `Option<CoreCommand>` с фильтром текстового фокуса (`Pressed`-only) и паузой записи.
  - В `main.rs`:
    - Инициализировать `GlobalHotkeyBackend` из `rudis-platform`, синхронизировать `settings.hotkeys` при изменении и `set_paused(ui.is_capturing_hotkey())`, пробрасывать `StatusChanged` → `CoreCommand::UpdateGlobalHotkeyStatus`.
    - В `WindowEvent::KeyboardInput`: заполнять `physical_key` через `hotkeys_bridge`; отключать `detect_ui_zoom_shortcut` пока `ui.is_capturing_hotkey()`.
    - В `WindowEvent::MouseInput`: пробрасывать `winit::event::MouseButton::Back` → `MouseButtonKind::Back` и `Forward` → `MouseButtonKind::Forward` (перестать их отбрасывать).
    - Обрабатывать `UiAction::SetWindowFullscreen(fs)` → `window_host.set_fullscreen(fs)`, `UiAction::ConfigureSystemHotkeys` → `hotkey_backend.configure_system_shortcuts()`, `UiAction::RequestHotkeyPermission` → `hotkey_backend.request_permission()`.
    - В `active_video_streaming()`: учитывать `active_call.local_screen_share.is_some()` и `active_call.participants.iter().any(|p| p.screen_sharing)`.

- [ ] **Step 3: Проверить тесты и сборку `rudis-desktop` (с `rtc` и `--no-default-features`) и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-desktop
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check -p rudis-desktop --no-default-features
    ```
  - `git add crates/rudis-desktop/src/ && git commit -m "feat(desktop): wire hotkeys_bridge, Mouse4/5, fullscreen and screenshare streaming"`

---

### Task 14: `rudis-headless` Stage 2 visual scenes (`2560x1440` @ `1.333`) & automated layout assertions

**Объём:** результатов 1 · тестов 5 · вход ~26k · дифф ~420 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** `stage2_grid_splitter`, `stage2_focus_banner_volume`, `stage2_fullscreen`, `stage2_picker_start_update`, `stage2_settings_hotkeys`

**Files:**
- Create: `crates/rudis-headless/src/stage2_scenes.rs`
- Modify: `crates/rudis-headless/src/lib.rs`
- Create: `crates/rudis-headless/tests/stage2_screenshare_hotkeys.rs`

**Interfaces:**
- Consumes: `render_ui_scene_png` (`crates/rudis-headless/src/lib.rs:171-193`), образец `crates/rudis-headless/tests/social_scenes.rs:29-89`, все UI-компоненты Tasks 9–12.
- Produces: детерминированный рендер всех обязательных визуальных сцен Этапа 2 в `/tmp/rudis-stage2-png/` при `2560x1440` scale `1.333` с автопроверкой непустых PNG и отсутствия перекрытий/обрезок.

- [ ] **Step 1: Реализовать 5 сцен в `crates/rudis-headless/src/stage2_scenes.rs` и тест `tests/stage2_screenshare_hotkeys.rs`**
  - По образцу `crates/rudis-headless/tests/social_scenes.rs` (`WIDTH = 2560`, `HEIGHT = 1440`, `SCALE = 1.333`), с выводом PNG в `/tmp/rudis-stage2-png/`:
    1. `stage2_grid_splitter_default.png` и `stage2_grid_splitter_dragged.png` — сетка звонка с участниками + отдельной плиткой демки (`720p 60 FPS`, `В ЭФИРЕ`, `contain`) + бейдж `LIVE` в сайдбаре + шторка (обычная и перетянутая высота).
    2. `stage2_focus_banner_volume.png` — фокус-режим демки с лентой миниатюр снизу, HUD кодека/HW/битрейта, янтарным баннером предупреждения звука и открытым поповером громкости демки.
    3. `stage2_fullscreen.png` — полноэкранный режим демки (скрыты сайдбар и чат).
    4. `stage2_picker_start.png` и `stage2_picker_update.png` — модалка `ScreenSharePickerModal` (Start с окнами/экранами и Update на лету).
    5. `stage2_settings_hotkeys.png` и `stage2_settings_hotkeys_capture.png` — вкладка Настроек «Горячие клавиши» (заполненные биндинги с модификаторами/`Mouse4`, статус бэкенда, режим захвата).
  - Добавить 5 тестов в `tests/stage2_screenshare_hotkeys.rs` (проверка размеров `2560x1440`, непустой рендер, `verify_png`, отсутствие выходов за границы).

- [ ] **Step 2: Запустить headless-тесты (Mesa software EGL) и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env LIBGL_ALWAYS_SOFTWARE=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-headless --test stage2_screenshare_hotkeys
    ```
  - Expected: все 5 тестов зелёные, все 8 PNG лежат в `/tmp/rudis-stage2-png/`.
  - `git add crates/rudis-headless/ && git commit -m "test(headless): add Stage 2 screenshare and hotkeys QHD visual scenes"`

---

## Final Integration & Visual Verification Gate (SDD-закрытие `[D3]`)

После завершения Tasks 1–14 в worktree `.worktrees/stage2-screenshare-hotkeys`:
1. Прогнать все жёсткие ворота workspace под `flock /tmp/rudis-stage2-cargo.lock`:
   - `make fmt-check`
   - `cargo check --workspace --all-targets`
   - `cargo check -p rudis-desktop --no-default-features`
   - `cargo check -p rudis-server`
   - `cargo clippy --workspace --all-targets -- -D clippy::all`
   - `LIBGL_ALWAYS_SOFTWARE=1 cargo test --workspace`
   - `python3 scripts/build_macos.py --self-test`
   - `make rss` (сверка, что dormant idle RSS до звонка не вырос)
2. **Обязательный осмотр всех PNG глазами** в главной сессии через `read_file` (`/tmp/rudis-stage2-png/*.png`, `2560x1440` scale `1.333`) — проверить отсутствие сдвигов, обрезок, перекрытий и вылетов с базовой линии.
3. Финальное перекрёстное ревью ветки `73facbd..HEAD` (`ds-high` + `final-reviewer`), закрытие находок, обновление `Goal-Anchor` (`[D3]`) без мержа в `main` и без `git push`.
