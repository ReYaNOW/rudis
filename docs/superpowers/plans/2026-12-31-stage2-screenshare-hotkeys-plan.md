# Rudis Stage 2 (Track 1): Screen Share with App Audio & Global Hotkeys — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Реализовать в Rudis кроссплатформенную (Windows, Linux Wayland/X11, macOS) демонстрацию экрана/окон со звуком приложений/игр (720p/1080p, 30/60 FPS, приоритет плавности и чёткости на плохих сетях, пикер Vesktop, раскладка Discord со шторкой, фокусом и фулскрином, бейджем LIVE в сайдбаре и HUD демки) и глобальные хоткеи поверх игр (Push-to-Talk, Mute, Deafen с модификаторами и Mouse4/Mouse5).

**Architecture:** `rudis-core` владеет всеми сериализуемыми POD-контрактами (настройки, `VideoSlot`, `ScreenShare*`, `Hotkey*`, `ConnectionQuality` со статой демки) и не зависит от `rudis-platform`/`winit`/`livekit`. `rudis-platform` реализует автономные зеркальные типы `PlatformHotkey*`, OS-бэкенды глобальных хоткеев (Win32 LL hooks + watchdog, Linux Wayland Portal / X11 XI2, macOS CGEventTap через CoreGraphics/CoreFoundation FFI, Headless) и `WindowHost::set_fullscreen`. `rudis-rtc` изолирует захват экрана/звука и WebRTC/LiveKit строго под `feature = "worker"`, разделяя `CaptureSession` и `ScreenVideoPublisher` для смены параметров на лету без потери источника и 12-слотового 1080p `ShmVideoRing` с `AtomicU64`. `rudis-ui` и `rudis-desktop` добавляют шторку, сетку/фокус/фулскрин, пикер, вкладку хоткеев и мост `hotkeys_bridge.rs`.

**Tech Stack:** Rust (`edition = "2024"`), LiveKit 0.15 + `libwebrtc = "0.5.2"` (`yuv_helper`, `PeerConnectionFactory`), `windows-capture = "=2.0.1"`, `wasapi = "0.29.0"`, `ashpd = "0.14"`, `pipewire = "0.10"`, `x11rb = "0.13"`, `objc2-screen-capture-kit = "0.3"`, `winit 0.30` / `glutin 0.32`, `rudis-headless` (Mesa software EGL).

**Spec:** `/home/reyan/projects/rudis/.worktrees/stage2-screenshare-hotkeys/docs/superpowers/specs/2026-12-31-stage2-screenshare-hotkeys-design.md` (`rev3`, `73facbd`)
**SDD Workspace & Symbol Maps:** `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/`

## Global Constraints

- **Очередь сборок (мандат пользователя):** все команды `cargo` запускать строго через `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo ...` (для headless/EGL добавлять `LIBGL_ALWAYS_SOFTWARE=1`).
- **Dormant media engine:** захват экрана/звука и `rudis-media-worker` не стартуют до входа в звонок; `rudis-server` не зависит ни от `window`-крейтов (`winit`, `ashpd`, `x11rb`), ни от `worker`-крейтов; `rudis-desktop --no-default-features` не линкует захватные/WebRTC крейты `rudis-rtc` (`livekit`, `libwebrtc`, `libpipewire`, `windows-capture`, `wasapi`, `objc2-screen-capture-kit`).
- **Граница платформы:** `rudis-core` не зависит от `rudis-platform`/`winit`/`glow`/`livekit`; `rudis-platform` не зависит от `rudis-core`. Никаких `std::process::Command` или `std::env::{set_var,remove_var}` вне `rudis-platform`; персистентность настроек — только атомарно через `rudis-platform`.
- **Безопасность Rust:** ноль `.unwrap()` / `.expect()` в продакшен-коде (разрешены только в `#[cfg(test)]`); ноль `#[allow(...)]` ради обхода `clippy::all`.
- **Пиксельная стабильность и лимит файлов:** все **новые** исходники строго `< 1500` строк; существующие файлы, уже превышающие 1500 строк до Этапа 2 (`rudis-core/src/runtime.rs`, `rudis-ui/src/lib.rs`, `rudis-ui/src/settings_modal.rs`, `rudis-headless/src/lib.rs`), не раздувать — выносить новую логику в выделенные модули (`screen_share.rs`, `pulse_linux/screen_audio.rs`, `call_panel_screen.rs`, `screen_share_picker.rs`, `settings_hotkeys_tab.rs`, `hotkeys_bridge.rs`, `stage2_scenes.rs`). Никаких блокирующих I/O на render-потоке; округление координат/высот и `contain` без обрезки для видео демки.
- **Приватность звука и failsafe PTT:** отказ изоляции звука приложения никогда не переключается молча на `System`; `ForcePttRelease` никогда не трогает `VoiceMode::Vad` и сбрасывает `VoiceGate` в обход 150 мс hold (`PTT_HOLD_MS`).
- **Ветка и поставка:** вся работа идёт в `.worktrees/stage2-screenshare-hotkeys` (ветка `feat/stage2-screenshare-hotkeys`); дерево остаётся компилируемым после каждого коммита; без мержа в `main` и без `git push`.

## Review Focus

- **F1 (Зомби-аудио при отказе `UpdateScreenShare`):** если при смене видеопараметров на лету `publish_track` нового видео вернул ошибку, локальный аудио-захват и `screen_audio_sid` тоже должны быть остановлены и сняты с публикации (тест в Task 9).
- **F2 (Устаревший `LocalTrackRepublished` vs камера/микрофон):** обработка `LocalTrackRepublished` должна фильтроваться по `TrackSource::{Screenshare, ScreenshareAudio}` и независимо сверять `previous_sid` для видео и аудио, чтобы audio-only обновление не снимало видео и не трогало камеру/микрофон (тест в Task 9).
- **F3 (Обратная совместимость `settings.json`):** конфиг без `hotkeys` мигрирует `ptt_key` однократно; конфиг с `hotkeys: Some({ push_to_talk: None })` без поля `ptt_key` десериализуется и сохраняет явное `None` без отката к `KeyV` (тест в Task 3).
- **F4 (Залипание PTT при вводе текста и смене фокуса):** в текстовом поле Rudis подавляется только `Pressed` одиночной печатаемой клавиши/`Space`, но `Released(PushToTalk)` и `ForcePttRelease` доставляются всегда; вход в запись хоткея и watchdog/CGEventTap-timeout сбрасывают `VoiceGate` мгновенно (`last_active_ms = None`, без 150 мс hold) и не трогают `VoiceMode::Vad` (тесты в Tasks 3, 6, 14, 15).
- **F5 (Шторка на минимальном окне и `Esc`-приоритет):** при окне `480x360` кламп шторки не обнуляет чат и не паникует; свёрнутая панель не стирает `call_panel_height_dp`; `Esc` снимает модалку/поповер раньше `Fullscreen`, а `Fullscreen` раньше обычного `Esc` (тесты в Tasks 11, 12).

## Shared Interfaces Summary

| Модуль / Файл | Публичный контракт | Производитель | Потребители |
|---|---|---|---|
| `crates/rudis-core/src/traits.rs` | `VideoSlot::{LocalScreen, RemoteScreen(Uuid)}`, `ScreenResolution`, `ScreenFrameRate`, `ScreenContentType`, `ScreenSourceKind`, `ScreenAudioMode`, `ScreenSourceInfo`, `AudioAppSourceInfo`, `ScreenShareConfig`, `ScreenShareDefaults`, `LocalScreenShareState`, `RemoteScreenState`, `GlobalHotkeyAction`, `ModifierSet`, `HotkeyKey`, `HotkeyBinding`, `GlobalHotkeysConfig`, `GlobalHotkeyBackendStatus`, `MediaEvent::{ScreenSourcesUpdated, ScreenShareStarted, ScreenShareUpdated, ScreenShareStopped, ScreenAudioUnavailable, RemoteScreenShareChanged, RemoteScreenAudioChanged}`, расширенный `MediaEvent::ConnectionQualityChanged`, `MediaEngine::{refresh_screen_sources, start_screen_share, update_screen_share, stop_screen_share, set_screen_share_volume, force_ptt_release}` | Task 2 | Tasks 3, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16 |
| `crates/rudis-core/src/ui_contract.rs` | `CoreCommand::{RefreshScreenSources, StartScreenShare, UpdateScreenShare, StopScreenShare, DismissScreenAudioWarning, SetScreenShareVolume, ForcePttRelease, UpdateGlobalHotkeyStatus}`, `ConnectionQuality` (`screen_codec`, `screen_hw_encoder`, `screen_bitrate_kbps`), `AppStateSnapshot` (`screen_sources`, `screen_audio_sources`, `global_hotkey_status`), `ActiveCallState::local_screen_share`, `CallParticipantView` (`screen_sharing`, `screen_width`, `screen_height`, `screen_fps`, `screen_audio_active`, `screen_local_volume`), `ClientSettingsView` (`ptt_key` default, `hotkeys`, `call_panel_height_dp`, `screen_volumes`, `screen_share_defaults`) | Task 2 | Tasks 3, 10, 11, 12, 13, 14, 15, 16 |
| `crates/rudis-platform/src/window_host.rs` | `WindowHost::set_fullscreen(&self, fullscreen: bool)`, `HeadlessWindow::is_fullscreen(&self) -> bool` | Task 4 | Tasks 15, 16 |
| `crates/rudis-platform/src/hotkeys/mod.rs` | `#[cfg(feature = "window")] pub mod hotkeys`: `PlatformHotkeyAction`, `PlatformModifierSet`, `PlatformHotkeyKey`, `PlatformHotkeyBinding`, `PlatformHotkeysConfig`, `PlatformHotkeyBackendStatus`, `PlatformHotkeyEvent::{Pressed, Released, StatusChanged, ForcePttRelease}`, `trait GlobalHotkeyBackend { update_config(&mut self, cfg: PlatformHotkeysConfig), set_paused(&mut self, paused: bool), poll_events(&mut self) -> Vec<PlatformHotkeyEvent>, configure_shortcuts(&mut self, window: Option<&WindowHost>), request_permission(&mut self), status(&self) -> PlatformHotkeyBackendStatus }`, `create_global_hotkey_backend(...)`, `HeadlessHotkeyBackend` | Tasks 4, 5 | Task 15 |
| `crates/rudis-rtc/src/ipc.rs` | `SLOT_KIND_LOCAL_SCREEN=2`, `SLOT_KIND_REMOTE_SCREEN=3`, `DEFAULT_SHM_SLOT_COUNT=12`, `DEFAULT_SHM_SLOT_CAPACITY=1920*1080*4`, `WorkerCommand::{ListScreenSources, StartScreenShare, UpdateScreenShare, StopScreenShare, SetScreenShareVolume, ForcePttRelease}`, `WorkerEvent::{ScreenSourcesUpdated, ScreenShareStarted, ScreenShareUpdated, ScreenShareStopped, ScreenAudioUnavailable, RemoteScreenShareChanged, RemoteScreenAudioChanged}`, расширенный `WorkerEvent::ConnectionQualityChanged` | Task 6 | Tasks 7, 8, 9 |
| `crates/rudis-rtc/src/screen_capture/mod.rs` | `trait ScreenCaptureSession`, `CapturedVideoFrame`, `ScreenAudioPacket`, `list_video_sources()`, `list_audio_app_sources()`, `open_capture_session(...)`, `scale_rgba_fit(...)`, `rgba_to_i420(...)`, `i420_to_abgr(...)` | Tasks 7, 8 | Task 9 |
| `crates/rudis-text/src/icons/icons.txt` | `Icon::Monitor` | Task 10 | Tasks 11, 12, 13 |
| `crates/rudis-ui/src/lib.rs` | `UiCursor::NsResize`, `MouseButtonKind::{Back, Forward}`, `UiInputEvent::KeyDown`/`KeyUp { physical_key: Option<HotkeyKey>, .. }`, `UiAction::{SetWindowFullscreen(bool), ConfigureSystemHotkeys, RequestHotkeyPermission}`, `UiApp::{is_capturing_hotkey, is_call_fullscreen, exit_call_fullscreen}` | Tasks 10, 12, 14 | Tasks 11, 12, 13, 15, 16 |

---

### Task 1: Workspace dependencies, feature gates, CI workflows & macOS packaging

**Объём:** результатов 3 · тестов 3 · вход ~24k · дифф ~240 строк (плюс автогенерируемый `Cargo.lock`)
**Агенты:** implementer `ds-low` · reviewer `ds-high` — `high: task review build feature gates and macOS packaging`
**Снимки:** нет

**Files:**
- Modify: `Cargo.toml`
- Modify: `Cargo.lock`
- Modify: `crates/rudis-platform/Cargo.toml`
- Modify: `crates/rudis-rtc/Cargo.toml`
- Modify: `crates/rudis-desktop/Cargo.toml`
- Modify: `crates/rudis-server/Cargo.toml`
- Modify: `.github/workflows/ci.yml`
- Modify: `.github/workflows/release.yml`
- Modify: `scripts/build_macos.py` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/build_macos.py-map.md`, разделы `Info.plist`, `minimum_system`, `--self-test`)

**Interfaces:**
- Consumes: существующий workspace `Cargo.toml` и `scripts/build_macos.py`.
- Produces: единый разрешённый `Cargo.lock` для всех OS-зависимостей Этапа 2 (`rudis-rtc` + `rudis-platform`), строгая изоляция `feature = "worker"` в `rudis-rtc`, `window` в `rudis-platform`, X11 в дефолтных Linux-фичах `rudis-platform`/`rudis-desktop`, `libpipewire-0.3-dev libspa-0.2-dev` в CI/release, `minimum_system = "12.3"` + `NSScreenCaptureUsageDescription` + проверка `otool -L`/`otool -l` в `scripts/build_macos.py`.

- [ ] **Step 1: Добавить workspace-зависимости и настроить feature-гейты во всех 5 `Cargo.toml`**
  - В корневом `Cargo.toml` (`[workspace.dependencies]`): добавить `libwebrtc = "0.5.2"`, `windows-capture = "=2.0.1"`, `wasapi = "0.29.0"`, `ashpd = { version = "0.14", default-features = false, features = ["tokio"] }`, `pipewire = "0.10"`, `x11rb = { version = "0.13", default-features = false }`, `objc2-screen-capture-kit = "0.3"`.
  - В `crates/rudis-rtc/Cargo.toml`:
    - `rudis-platform = { path = "../rudis-platform", default-features = false }`.
    - `libwebrtc = { workspace = true, optional = true }` и target-specific optional зависимости строго под `feature = "worker"`:
      - `[target.'cfg(windows)'.dependencies]`: `windows-capture = { workspace = true, optional = true }`, `wasapi = { workspace = true, optional = true }`, `windows-sys = { version = "0.60.2", optional = true, features = ["Win32_Foundation", "Win32_Graphics_Dwm", "Win32_Graphics_Gdi", "Win32_UI_WindowsAndMessaging"] }`;
      - `[target.'cfg(target_os = "linux")'.dependencies]`: `ashpd = { workspace = true, optional = true, features = ["screencast"] }`, `pipewire = { workspace = true, optional = true }`, `x11rb = { workspace = true, optional = true, features = ["shm", "composite", "randr"] }`;
      - `[target.'cfg(target_os = "macos")'.dependencies]`: `objc2-screen-capture-kit = { workspace = true, optional = true }`.
    - В `[features]`: `worker = ["dep:livekit", "dep:libwebrtc", "dep:windows-capture", "dep:wasapi", "dep:windows-sys", "dep:ashpd", "dep:pipewire", "dep:x11rb", "dep:objc2-screen-capture-kit"]`.
  - В `crates/rudis-platform/Cargo.toml`:
    - На Linux `winit` включает `["rwh_06", "wayland", "x11"]`.
    - `[target.'cfg(target_os = "linux")'.dependencies]`: optional `ashpd = { workspace = true, optional = true, features = ["global_shortcuts"] }`, `x11rb = { workspace = true, optional = true, features = ["xinput"] }`, `tokio = { workspace = true, optional = true }`.
    - `[target.'cfg(windows)'.dependencies]`: добавить в `windows-sys` фичу `Win32_UI_Input_KeyboardAndMouse` (`Win32_UI_WindowsAndMessaging` уже включена на `:61`; нужны для `WH_KEYBOARD_LL`/`WH_MOUSE_LL`/`GetAsyncKeyState`).
    - В `[features]`: `window = ["dep:winit", "dep:ashpd", "dep:x11rb", "dep:tokio"]` (на macOS `CGEventTap` идёт через прямой `CoreGraphics`/`CoreFoundation` FFI без новых крейтов).
  - В `crates/rudis-desktop/Cargo.toml`:
    - На Linux в `winit`/`glutin`/`glutin-winit` включить `x11` и `glx` в дефолтные Linux-зависимости (Q7); оставить `linux-x11 = []` как no-op алиас обратной совместимости.
  - В `crates/rudis-server/Cargo.toml`:
    - В `[dev-dependencies]` выставить `rudis-platform = { path = "../rudis-platform", default-features = false }` (не добавлять в `[dependencies]`).

- [ ] **Step 2: Обновить `.github/workflows/ci.yml` и `.github/workflows/release.yml`**
  - В обоих workflow добавить `libpipewire-0.3-dev` и `libspa-0.2-dev` в блок `apt-get install` для `ubuntu-24.04`.

- [ ] **Step 3: Обновить `scripts/build_macos.py` и его `--self-test`**
  - Поднять дефолтный `--minimum-system` (`MACOSX_DEPLOYMENT_TARGET`) с `"12.0"` до `"12.3"`, включая захардкоженные вызовы `"12.0"` в `self_test()` (`scripts/build_macos.py:703,801`).
  - Добавить `NSScreenCaptureUsageDescription` в генерацию `Info.plist`.
  - Добавить `verify_macos_macho_links(desktop_otool_l, worker_otool_l_load_cmds)`: `rudis-desktop` не ссылается на `ScreenCaptureKit`, `rudis-media-worker` имеет `minos >= 12.3`; вызывать в darwin-шаге упаковки после сборки.
  - В `--self-test` проверить `NSScreenCaptureUsageDescription`, `LSMinimumSystemVersion == 12.3`, позитивный и негативный кейсы `verify_macos_macho_links`.

- [ ] **Step 4: Проверить сборку и self-test**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check -p rudis-desktop --no-default-features
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check -p rudis-server
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check -p rudis-platform -p rudis-rtc
    python3 scripts/build_macos.py --self-test
    ```
  - Expected: все 4 команды `rc=0`; `cargo tree -p rudis-server` не содержит `pipewire`/`ashpd`/`x11rb`.

- [ ] **Step 5: Commit**
  - `git add Cargo.toml Cargo.lock crates/*/Cargo.toml .github/workflows/ci.yml .github/workflows/release.yml scripts/build_macos.py && git commit -m "build: add Stage 2 screenshare/hotkey deps, feature gates and macOS 12.3 checks"`

---

### Task 2: Canonical `rudis-core` POD contracts & exhaustive struct caller updates

**Объём:** результатов 2 · тестов 1 (workspace compile gate) · вход ~36k · дифф ~420 строк
**Агенты:** implementer `ds-low` · reviewer `ds-high` — `high: task review core POD contracts and serde defaults`
**Снимки:** нет

**Files:**
- Modify: `crates/rudis-core/src/traits.rs`
- Modify: `crates/rudis-core/src/ui_contract.rs`
- Modify: `crates/rudis-core/src/store.rs` (`AppStateSnapshot` literal `:1360`, по паттерну `:1393-1395` отдаёт пустые `screen_sources`/`screen_audio_sources` и `Unavailable` для `global_hotkey_status`, которые заполняет `CoreRuntime::build_snapshot`)
- Modify: `crates/rudis-core/src/call_fsm.rs` (минимальные заглушки для `MediaEvent::ConnectionQualityChanged`, `ConnectionQuality`, `ActiveCallState`, `CallParticipantView` на `:682, :688, :1141, :1386` до Task 3)
- Modify: `crates/rudis-core/src/runtime.rs` (минимальные заглушки match-веток для новых `MediaEvent` и `CoreCommand` на `:880-933, :1504+` до Task 3)
- Modify: `crates/rudis-core/src/call_fsm_tests.rs` (`:200, :212, :222`)
- Modify: `crates/rudis-rtc/src/ipc.rs` (`:166-175` `MediaEvent::ConnectionQualityChanged` + `:409-412` заглушки `VideoSlot::{LocalScreen, RemoteScreen}` до Task 6)
- Modify: `crates/rudis-rtc/tests/rtc_unit.rs` (`:425-435` `match meta.slot`)
- Modify: `crates/rudis-ui/src/sidebar_voice.rs` (`:757-769` литерал `ActiveCallState`)
- Modify: `crates/rudis-ui/tests/call_settings.rs` (`:128, :134, :146-166, :357, :690, :701, :784, :928, :940-960`)
- Modify: `crates/rudis-headless/src/lib.rs` (`:645, :651, :663, :673, :683`)
- Modify: `crates/rudis-headless/tests/social_scenes.rs` (`:396`)

**Interfaces:**
- Consumes: существующие типы `rudis-core`.
- Produces: все новые POD-типы, enum-варианты, поля `ConnectionQuality`/`AppStateSnapshot`/`ActiveCallState`/`CallParticipantView`/`ClientSettingsView`, дефолтные методы `trait MediaEngine`, и обновлённые литералы во всём workspace.

- [ ] **Step 1: Добавить типы и поля в `crates/rudis-core/src/traits.rs` и `crates/rudis-core/src/ui_contract.rs`**
  - В `traits.rs`:
    - `VideoSlot::{LocalPreview, Remote(Uuid), LocalScreen, RemoteScreen(Uuid)}`.
    - `ScreenResolution::{P720, P1080}`, `ScreenFrameRate::{Fps30, Fps60}`, `ScreenContentType::{Smoothness, Clarity}`, `ScreenSourceKind::{Window, Monitor, Portal}`, `ScreenAudioMode::{None, Application { pid, stream_id, label }, System}`, `ScreenSourceInfo`, `AudioAppSourceInfo`, `ScreenShareConfig`, `ScreenShareDefaults`, `LocalScreenShareState { config, width, height, fps, audio_active, audio_warning: Option<String>, starting: bool }`, `RemoteScreenState { width, height, fps, audio_active }`.
    - `GlobalHotkeyAction::{PushToTalk, ToggleMute, ToggleDeafen}`, `ModifierSet`, закрытый `HotkeyKey` (`KeyA..KeyZ`, `Digit0..Digit9`, `F1..F24`, `Space`, `Tab`, `Backquote`, `Minus`, `Equal`, `BracketLeft`, `BracketRight`, `Backslash`, `Semicolon`, `Quote`, `Comma`, `Period`, `Slash`, `ArrowUp/Down/Left/Right`, `Insert`, `Delete`, `Home`, `End`, `PageUp`, `PageDown`, `Numpad0..Numpad9`, `CapsLock`, `Pause`, `Mouse4`, `Mouse5`), `parse_legacy_ptt_key(&str) -> Option<HotkeyBinding>`, `HotkeyBinding::display_label(&self) -> String`, `GlobalHotkeysConfig`, `GlobalHotkeyBackendStatus`.
    - `MediaEvent`: 7 screen-share событий (§3.5) + опциональные `screen_codec`, `screen_hw_encoder`, `screen_bitrate_kbps` в `ConnectionQualityChanged`.
    - `trait MediaEngine`: 6 новых методов (§3.5) с дефолтными `Ok(())` no-op реализациями.
  - В `ui_contract.rs`:
    - Расширить `ConnectionQuality`, `CoreCommand`, `AppStateSnapshot`, `ActiveCallState`, `CallParticipantView`, `ClientSettingsView` (с `#[serde(default = "default_ptt_key")]` на `ptt_key` и `#[serde(default)]` на все новые поля).
  - Обновить исчерпывающие литералы и match-ветки во всех перечисленных в `Files` файлах (`store.rs`, `call_fsm.rs`, `runtime.rs`, `call_fsm_tests.rs`, `rudis-rtc/src/ipc.rs`, `rudis-rtc/tests/rtc_unit.rs`, `rudis-ui/src/sidebar_voice.rs`, `rudis-ui/tests/call_settings.rs`, `rudis-headless/{src/lib.rs,tests/social_scenes.rs}`) минимальными дефолтами/заглушками до Tasks 3 и 6.

- [ ] **Step 2: Проверить компиляцию всего workspace и закоммитить**
  - Run: `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check --workspace --all-targets`
  - Expected: `rc=0`.
  - `git add crates/rudis-core/ crates/rudis-rtc/ crates/rudis-ui/src/sidebar_voice.rs crates/rudis-ui/tests/call_settings.rs crates/rudis-headless/ && git commit -m "feat(core): add Stage 2 screenshare and global hotkeys POD contracts"`

---

### Task 3: `rudis-core` `ClientSettingsView` migration, `CallFsm` & `CoreRuntime` logic

**Объём:** результатов 3 · тестов 8 · вход ~38k · дифф ~420 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review CallFsm invariants and settings migration`
**Снимки:** нет

**Files:**
- Modify: `crates/rudis-core/src/call_fsm.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/call_fsm.rs-map.md`, разделы `CallFsm`, `set_ptt_active`, `set_muted`/`set_deafened`, `apply_call_updated`, `build_participant_views`)
- Create: `crates/rudis-core/src/call_fsm_screen.rs` (вынесенные методы screen-share для `CallFsm`, чтобы `call_fsm.rs` оставался `< 1500` строк)
- Modify: `crates/rudis-core/src/runtime.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/runtime.rs-map.md`, разделы `sanitize_settings`, `handle_command`, `handle_media_event`, `build_snapshot`)
- Modify: `crates/rudis-core/src/call_fsm_tests.rs`

**Interfaces:**
- Consumes: все POD-контракты из Task 2.
- Produces: миграция и санитизация `ClientSettingsView`, `CallFsm::force_ptt_release`, карта `remote_screens` устойчивая к WS `CallUpdated`, обработка всех новых `CoreCommand` и `MediaEvent` в `CoreRuntime`.

- [ ] **Step 1: Написать падающие юнит-тесты (8 тестов в `call_fsm_tests.rs` / `runtime.rs`)**
  - `settings_migration_legacy_ptt_key_to_hotkeys` (Review Focus F3).
  - `settings_migration_respects_explicit_none_ptt_without_legacy_field` (Review Focus F3).
  - `sanitize_settings_clamps_screen_volumes_and_panel_height_and_dedups_hotkeys`.
  - `call_fsm_remote_screens_survive_ws_call_updated_and_early_subscribe`.
  - `call_fsm_ptt_and_force_release_never_overwrite_vad_mode` (Review Focus F4).
  - `call_fsm_global_mute_and_deafen_work_before_and_during_call_with_single_sound`.
  - `runtime_screen_audio_warning_set_and_dismissed`.
  - `runtime_connection_quality_carries_optional_screen_stats`.

- [ ] **Step 2: Реализовать логику в `call_fsm.rs` и `runtime.rs`**
  - В `call_fsm.rs`: отдельная карта `remote_screens: HashMap<Uuid, RemoteScreenState>` и `local_screen_share: Option<LocalScreenShareState>` с мержем в `build_participant_views`; защита `set_ptt_active` и `force_ptt_release` проверкой `matches!(voice_mode, VoiceMode::PushToTalk { .. })`; `SetScreenShareVolume` с клампом `0.0..=2.0`.
  - В `runtime.rs`: однократная миграция `ptt_key` → `hotkeys` при `hotkeys.is_none()`, расширение `sanitize_settings`, маршрутизация всех новых `CoreCommand` и `MediaEvent`, сброс `local_screen_share`/`remote_screens`/screen-полей `connection_quality` при `LeaveCall`/`Disconnected`.

- [ ] **Step 3: Проверить тесты `rudis-core` и лимит строк `call_fsm.rs` (< 1500) и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-core
    wc -l crates/rudis-core/src/call_fsm.rs crates/rudis-core/src/call_fsm_screen.rs
    ```
  - `git add crates/rudis-core/src/ && git commit -m "feat(core): implement settings migration, CallFsm remote_screens and ForcePttRelease"`

---

### Task 4: `rudis-platform` `WindowHost::set_fullscreen`, hotkey core types, matcher & `HeadlessHotkeyBackend`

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
- Produces: `WindowHost::set_fullscreen(bool)`, `HeadlessWindow { fullscreen: AtomicBool }` + `is_fullscreen() -> bool`, `#[cfg(feature = "window")] pub mod hotkeys`, `PlatformHotkey*`, `PlatformHotkeyEvent::{Pressed, Released, StatusChanged, ForcePttRelease}`, `HotkeyMatcher`, `trait GlobalHotkeyBackend`, `HeadlessHotkeyBackend`.

- [ ] **Step 1: Написать падающие юнит-тесты (7 тестов)**
  - `window_host_headless_fullscreen_toggle`.
  - `matcher_ptt_uses_subset_modifiers_and_releases_on_key_or_required_mod_up`.
  - `matcher_left_right_modifier_merge`.
  - `matcher_toggle_mute_deafen_exact_modifiers_and_no_autorepeat`.
  - `matcher_mouse4_mouse5_bindings`.
  - `matcher_pause_and_reset_emits_force_ptt_release`.
  - `headless_hotkey_backend_injects_events_and_updates_config`.

- [ ] **Step 2: Реализовать `window_host.rs`, `hotkeys/{mod,matcher,headless}.rs` и `lib.rs`**
  - В `window_host.rs`: добавить поле `fullscreen: AtomicBool` в `HeadlessWindow`, методы `WindowHost::set_fullscreen(&self, fullscreen: bool)` (`Fullscreen::Borderless(None)` / `None` на `Native`) и `HeadlessWindow::is_fullscreen(&self) -> bool`.
  - В `lib.rs`: экспортировать строго под `#[cfg(feature = "window")] pub mod hotkeys;` (рядом с `window_host`).
  - В `hotkeys/{mod,matcher,headless}.rs`: самодостаточные зеркальные типы, `PlatformHotkeyEvent::ForcePttRelease`, `trait GlobalHotkeyBackend: Send + Sync` с точными методами `update_config(&mut self, cfg: PlatformHotkeysConfig)`, `set_paused(&mut self, paused: bool)`, `poll_events(&mut self) -> Vec<PlatformHotkeyEvent>`, `configure_shortcuts(&mut self, window: Option<&WindowHost>)`, `request_permission(&mut self)`, `status(&self) -> PlatformHotkeyBackendStatus`, `HotkeyMatcher` (раздельный трекинг левых/правых модификаторов, subset PTT, exact Mute/Deafen без автоповтора, `failsafe_reset()`), `HeadlessHotkeyBackend`.

- [ ] **Step 3: Проверить тесты `rudis-platform` (с `window` и `--no-default-features`) и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-platform
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check -p rudis-platform --no-default-features
    ```
  - `git add crates/rudis-platform/src/ && git commit -m "feat(platform): add WindowHost::set_fullscreen, hotkey matcher and HeadlessHotkeyBackend"`

---

### Task 5: `rudis-platform` OS hotkey backends (Linux Wayland Portal + X11 XI2, Windows LL hooks + watchdog, macOS CGEventTap)

**Объём:** результатов 3 · тестов 6 · вход ~24k · дифф ~720 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review OS hotkey hooks, Wayland portal lifecycle and PTT watchdog`
**Снимки:** нет

**Files:**
- Modify: `crates/rudis-platform/src/hotkeys/mod.rs`
- Create: `crates/rudis-platform/src/hotkeys/linux.rs`
- Create: `crates/rudis-platform/src/hotkeys/windows.rs`
- Create: `crates/rudis-platform/src/hotkeys/macos.rs`

**Interfaces:**
- Consumes: `HotkeyMatcher`, `PlatformHotkey*`, `trait GlobalHotkeyBackend` (Task 4); зависимости `ashpd`/`x11rb`/`tokio`/`windows-sys` (Task 1).
- Produces: OS-бэкенды в `create_global_hotkey_backend(...)` для Linux (Wayland Portal + X11 XI2), Windows (LL hooks + 100 ms watchdog → `ForcePttRelease`), macOS (`CGPreflightListenEventAccess` + `CGEventTap` через CoreGraphics/CoreFoundation FFI + `kCGEventTapDisabledByTimeout` → `ForcePttRelease`).

- [ ] **Step 1: Написать юнит-тесты OS-таблиц маппинга и чистой логики (6 тестов)**
  - `linux_evdev_keycode_mapping_layout_independent` (`evdev = detail - 8`, кнопки `8`/`9` → `Mouse4`/`Mouse5`).
  - `linux_session_selector_prefers_wayland_then_x11_then_unavailable`.
  - `wayland_portal_trigger_formatting_and_v1_v2_rebind_state`.
  - `windows_vk_scancode_mapping_roundtrip` (чистая таблица, запускаемая на всех ОС).
  - `macos_cgkeycode_mapping_roundtrip` (чистая таблица `CGKeyCode` + кнопки `3`/`4`).
  - `watchdog_timeout_emits_force_ptt_release`.

- [ ] **Step 2: Реализовать `linux.rs`, `windows.rs`, `macos.rs` и подключить в `hotkeys/mod.rs`**
  - `linux.rs`: Wayland (`ashpd` `GlobalShortcuts`: ленивый старт при `WAYLAND_DISPLAY`, `list_shortcuts` на старте без диалога, первичный `bind_shortcuts`, `configure_shortcuts` на v2 / `close()` + пересоздание сессии на v1, хранение фактических `bound_actions`) и X11 (`x11rb` XInput2 ≥ 2.1 `RawKey*`/`RawButton*` на root-окне с `evdev = detail - 8`).
  - `windows.rs`: выделенный поток с message loop + `WH_KEYBOARD_LL` (и `WH_MOUSE_LL` при `Mouse4`/`Mouse5`), watchdog каждые `100 ms` по `GetAsyncKeyState` → `PlatformHotkeyEvent::ForcePttRelease`.
  - `macos.rs`: прямой `CoreGraphics`/`CoreFoundation` FFI (`CGPreflightListenEventAccess`, `CGRequestListenEventAccess`, `CGEventTapCreate` `kCGEventTapOptionListenOnly`, `otherMouse` 3/4, перевключение при `kCGEventTapDisabledByTimeout` + `PlatformHotkeyEvent::ForcePttRelease`).

- [ ] **Step 3: Проверить тесты и clippy `rudis-platform` и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-platform
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo clippy -p rudis-platform --all-targets -- -D clippy::all
    ```
  - `git add crates/rudis-platform/src/hotkeys/ && git commit -m "feat(platform): implement Linux Wayland/X11, Windows and macOS global hotkey backends"`

---

### Task 6: `rudis-rtc` 12-slot 1080p `ShmVideoRing` (`AtomicU64`), IPC contracts, `VoiceGate::force_release` & `LiveKitMediaEngine`

**Объём:** результатов 3 · тестов 8 · вход ~38k · дифф ~560 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review concurrency ShmVideoRing seqlock and IPC contracts`
**Снимки:** нет

**Files:**
- Modify: `crates/rudis-rtc/src/ipc.rs`
- Modify: `crates/rudis-rtc/src/audio.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/audio.rs-map.md`, раздел `VoiceGate`, `:306-311`)
- Modify: `crates/rudis-rtc/src/lib.rs`
- Modify: `crates/rudis-rtc/src/bin/media_worker.rs` (минимальные arms для новых `WorkerCommand` на `:816-883` и `screen_codec: None, screen_hw_encoder: None, screen_bitrate_kbps: None` на `:511, :984`, чтобы воркер компилировался до Task 9)

**Interfaces:**
- Consumes: `VideoSlot`, `ScreenShareConfig`, `ScreenAudioMode`, `MediaEvent`, `trait MediaEngine` (Task 2).
- Produces: 12-слотовый 1080p `ShmVideoRing` (4 `SLOT_KIND_*`, 2-pass `read_new_frames`, `AtomicU64` + zero-padding), расширенные `WorkerCommand`/`WorkerEvent`, `VoiceGate::force_release()` (`last_active_ms = None`), методы `LiveKitMediaEngine` (включая `refresh_screen_sources()` вне звонка и при `RUDIS_SYNTHETIC_MEDIA=1`, кэш `screen_volumes`, адаптивный `SHM_POLL_INTERVAL` `4 ms`/`8 ms`).

- [ ] **Step 1: Написать падающие юнит-тесты (8 тестов)**
  - `shm_ring_12_slots_1080p_four_slot_kinds`.
  - `shm_ring_two_pass_prevents_seq_inversion_and_skips_stale`.
  - `shm_ring_atomic_u64_handles_non_multiple_of_8_payload`.
  - `voice_gate_force_release_bypasses_150ms_hold`: в `PushToTalk` с активным `last_active_ms` вызов `force_release()` сбрасывает `last_active_ms = None` и закрывает гейт на следующем 10 мс фрейме; в `Vad` — no-op (Review Focus F4).
  - `ipc_screen_commands_and_events_serde_roundtrip`.
  - `refresh_screen_sources_dormant_outside_call_emits_empty_without_spawning_worker`.
  - `refresh_screen_sources_synthetic_mode_emits_synthetic_source_immediately`.
  - `screen_volumes_clamped_cached_and_replayed_on_join`.

- [ ] **Step 2: Реализовать изменения в `ipc.rs`, `audio.rs`, `lib.rs` и минимальные заглушки в `media_worker.rs`**
  - В `ipc.rs`: `DEFAULT_SHM_SLOT_COUNT = 12`, `DEFAULT_SHM_SLOT_CAPACITY = 1920 * 1080 * 4`, `SLOT_KIND_LOCAL_SCREEN = 2`, `SLOT_KIND_REMOTE_SCREEN = 3`, копирование исключительно через `AtomicU64` с zero-padding последнего слова, 2-проходный `read_new_frames` (Проход 1 — заголовки + max `seq` на `VideoSlot`; Проход 2 — payload победителей по возрастанию `seq` + `last_read_seq` только после финальной проверки seqlock), 6 `WorkerCommand`, 7 `WorkerEvent`, опциональные `screen_*` поля в `WorkerEvent::ConnectionQualityChanged` + `into_media_event`.
  - В `audio.rs`: `VoiceGate::force_release(&mut self)` (сбрасывает `self.last_active_ms = None` и флаг активности PTT, не трогая `VoiceMode::Vad`).
  - В `lib.rs`: `screen_volumes: HashMap<Uuid, f32>`, производный расчёт `SHM_POLL_INTERVAL` (`4 ms` если `local_screen_high_fps || !remote_screen_high_fps.is_empty()`, иначе `8 ms`, с полным сбросом при `Disconnected`/выходе воркера — без гонки одиночного флага при 2+ активных 60 FPS демках), 6 методов `MediaEngine` (вне звонка и при `RUDIS_SYNTHETIC_MEDIA=1` `refresh_screen_sources()` немедленно эмитит `MediaEvent::ScreenSourcesUpdated` без спавна воркера).
  - В `media_worker.rs`: добавить минимальные match-ветки для новых `WorkerCommand` (пока no-op/log до Task 9) и `None` для 3 полей в `ConnectionQualityChanged`, чтобы `cargo test -p rudis-rtc` собирался целиком.

- [ ] **Step 3: Проверить тесты `rudis-rtc` (включая `--no-default-features`) и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-rtc
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check -p rudis-rtc --no-default-features
    ```
  - `git add crates/rudis-rtc/src/ && git commit -m "feat(rtc): upgrade ShmVideoRing to 12x1080p AtomicU64, add screenshare IPC and VoiceGate force_release"`

---

### Task 7: `rudis-rtc` `ScreenCaptureSession` abstraction, synthetic backend, SIMD YUV scaler & Linux PulseAudio sink-input isolation

**Объём:** результатов 3 · тестов 6 · вход ~32k · дифф ~540 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review FFI ABI pulse_linux and YUV color conversion`
**Снимки:** нет

**Files:**
- Create: `crates/rudis-rtc/src/screen_capture/mod.rs`
- Create: `crates/rudis-rtc/src/screen_capture/synthetic.rs`
- Modify: `crates/rudis-rtc/src/pulse_linux/ffi.rs`
- Create: `crates/rudis-rtc/src/pulse_linux/screen_audio.rs` (вынесенный модуль, чтобы `pulse_linux/mod.rs` оставался `< 1500` строк)
- Modify: `crates/rudis-rtc/src/pulse_linux/mod.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/pulse_linux_mod.rs-map.md` — только подключение `screen_audio` и `Option<fn>` полей в `PulseLib`)
- Modify: `crates/rudis-rtc/src/lib.rs` (подключение `#[cfg(feature = "worker")] pub mod screen_capture;`)

**Interfaces:**
- Consumes: `ScreenShareConfig`, `ScreenAudioMode`, `ScreenSourceInfo`, `AudioAppSourceInfo` (Task 2); `libwebrtc::native::yuv_helper` под `feature = "worker"`.
- Produces: `trait ScreenCaptureSession`, `CapturedVideoFrame`, `ScreenAudioPacket`, `scale_rgba_fit(...)`, `rgba_to_i420(...)`, `i420_to_abgr(...)`, `downmix_stereo_to_mono_i16(...)`, `SyntheticScreenCapture`, `pulse_linux::screen_audio::{list_sink_inputs, start_sink_input_monitor, start_default_sink_monitor}`.

- [ ] **Step 1: Написать падающие юнит-тесты (6 тестов)**
  - `scale_rgba_fit_preserves_aspect_and_even_dims`.
  - `simd_yuv_roundtrip_rgba_channel_order` (чистые R/G/B/A пиксели через `rgba_to_i420` → `i420_to_abgr`, проверка порядка каналов).
  - `synthetic_screen_capture_emits_video_and_440hz_audio` (`rudis:synthetic:screen` и `rudis:synthetic:screen-audio-fail`).
  - `stereo_to_mono_downmix_preserves_both_channels`.
  - `pulse_linux_pa_sink_input_info_abi_layout` (`#[cfg(target_os = "linux")]`).
  - `pulse_linux_missing_optional_symbols_do_not_break_voice_calls` (`#[cfg(target_os = "linux")]`).

- [ ] **Step 2: Реализовать `screen_capture/{mod,synthetic}.rs` и `pulse_linux/{ffi,screen_audio,mod}.rs`**
  - В `screen_capture/mod.rs`: `pub trait ScreenCaptureSession: Send`, `scale_rgba_fit`, SIMD-обёртки `libwebrtc::native::yuv_helper`, `downmix_stereo_to_mono_i16`, маршрутизация на `synthetic.rs` при `RUDIS_SYNTHETIC_MEDIA=1` или `source_id.starts_with("rudis:synthetic:")`.
  - В `pulse_linux/ffi.rs` + `screen_audio.rs` + `mod.rs`: 5 новых символов `libpulse.so.0` строго как `Option<fn>`; фильтр микрофонов не ослаблять; `pa_stream_set_monitor_stream(stream, idx) == 0` строго до `pa_stream_connect_record` с `PA_STREAM_DONT_MOVE` + `PA_SUBSCRIPTION_EVENT_SINK_INPUT` (при исчезновении потока — `ScreenAudioUnavailable`, без фолбэка на `.monitor`).

- [ ] **Step 3: Проверить тесты `rudis-rtc` и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-rtc --lib screen_capture
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-rtc --lib pulse_linux
    ```
  - `git add crates/rudis-rtc/src/ && git commit -m "feat(rtc): add ScreenCaptureSession, synthetic backend, SIMD YUV and pulse_linux sink-input isolation"`

---

### Task 8: `rudis-rtc` OS screen & audio capture backends (Linux Wayland + X11, Windows WGC + WASAPI, macOS ScreenCaptureKit)

**Объём:** результатов 3 · тестов 5 · вход ~28k · дифф ~780 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review concurrency OS capture lifecycles and audio isolation`
**Снимки:** нет

**Files:**
- Create: `crates/rudis-rtc/src/screen_capture/linux_wayland.rs`
- Create: `crates/rudis-rtc/src/screen_capture/linux_x11.rs`
- Create: `crates/rudis-rtc/src/screen_capture/windows.rs`
- Create: `crates/rudis-rtc/src/screen_capture/macos.rs`
- Modify: `crates/rudis-rtc/src/screen_capture/mod.rs`

**Interfaces:**
- Consumes: `trait ScreenCaptureSession`, `CapturedVideoFrame`, `ScreenAudioPacket`, `downmix_stereo_to_mono_i16`, `pulse_linux::screen_audio` (Task 7).
- Produces: OS-реализации `ScreenCaptureSession` для Linux (Wayland `ashpd`+`pipewire`, X11 `x11rb`), Windows (`windows-capture = "=2.0.1"` + `wasapi = "0.29.0"`), macOS (`objc2-screen-capture-kit = "0.3"`), подключённые в `screen_capture/mod.rs`.

- [ ] **Step 1: Написать юнит-тесты чистой логики выбора режимов/курсора/матрицы SCStream (5 тестов)**
  - `linux_wayland_cursor_mode_selection`.
  - `linux_backend_selector_wayland_vs_x11`.
  - `windows_audio_mode_never_falls_back_to_system_on_app_failure`.
  - `macos_scstream_topology_matrix` (все 6 комбинаций `(Window|Monitor) × (None|Application|System)` и macOS `12.3..12.7`).
  - `screen_capture_drop_stops_session_cleanly`.

- [ ] **Step 2: Реализовать `linux_wayland.rs`, `linux_x11.rs`, `windows.rs`, `macos.rs` и подключить в `screen_capture/mod.rs`**
  - `linux_wayland.rs`: проверка `available_source_types`/`available_cursor_modes` до `select_sources`; `create_session` → `select_sources` → `start` → `open_pipe_wire_remote` → `Context::connect_fd` (хранить `Session`+`Core`+`Stream` в реализации `ScreenCaptureSession`); `pipewire-serial`/`target.object` при portal v6; `MemFd`/`MemPtr`; `Cancelled` → `ScreenShareStopped { reason: None }`; `Closed` → остановка.
  - `linux_x11.rs`: RandR-мониторы, `_NET_CLIENT_LIST` + `_NET_WM_PID` + `_NET_WM_NAME`, MIT-SHM `GetImage` с fallback на обычный `GetImage`, `Composite::name_window_pixmap` с resize/unmap/destroy.
  - `windows.rs`: `windows-capture = "=2.0.1"` + `EnumDisplayMonitors`/`EnumWindows`, закрытие окна → `ScreenShareStopped { reason: Some("Окно закрыто") }`; `wasapi = "0.29.0"` на выделенном MTA-потоке (`PendingActivation::join()?`), `Direction::Capture` + `ShareMode::Shared`, явный `WaveFormat` (48 кГц) + `AUTOCONVERTPCM | SRC_DEFAULT_QUALITY` без `get_mixformat()`/`get_buffer_size()` для `Application` и `System` exclude-PID (без молчаливого фолбэка на `System`).
  - `macos.rs`: `objc2-screen-capture-kit = "0.3"` под `feature = "worker"`, `NSProcessInfo.operatingSystemVersion >= 13.0` + `respondsToSelector:` перед аудио-селекторами, 6-ячеечная матрица 1-stream vs 2-stream (§4.4), TCC-ошибка без цикла перезапуска.

- [ ] **Step 3: Проверить тесты и clippy `rudis-rtc` и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-rtc --lib screen_capture
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo clippy -p rudis-rtc --all-targets -- -D clippy::all
    ```
  - `git add crates/rudis-rtc/src/screen_capture/ && git commit -m "feat(rtc): implement Linux Wayland/X11, Windows WGC/WASAPI and macOS ScreenCaptureKit backends"`

---

### Task 9: `rudis-media-worker` LiveKit screenshare publishing, `TrackSid` routing, `UpdateScreenShare`, `stats.rs` & `audio_io` mixing

**Объём:** результатов 3 · тестов 8 · вход ~44k · дифф ~760 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review concurrency media_worker TrackSid routing and teardown`
**Снимки:** нет

**Files:**
- Create: `crates/rudis-rtc/src/bin/media_worker/screen_share.rs` (вся логика `CaptureSession`, `ScreenVideoPublisher`, `ScreenAudioPublisher`, `TrackSid`-таблиц и `LocalTrackRepublished` выносится сюда, чтобы `media_worker.rs` оставался `< 1500` строк)
- Modify: `crates/rudis-rtc/src/bin/media_worker.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/media_worker.rs-map.md`, тонкая диспетчеризация в `screen_share.rs`)
- Modify: `crates/rudis-rtc/src/bin/media_worker/audio_io.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/audio_io.rs-map.md`)
- Modify: `crates/rudis-rtc/src/stats.rs`

**Interfaces:**
- Consumes: `WorkerCommand`, `WorkerEvent`, `ShmVideoRing`, `VoiceGate::force_release` (Task 6); `trait ScreenCaptureSession`, `scale_rgba_fit`, `rgba_to_i420`, `i420_to_abgr` (Tasks 7–8).
- Produces: полный жизненный цикл публикации/обновления/остановки демки и звука в `rudis-media-worker`, `TrackSid`-маршрутизация удалённых видео/аудио треков, микширование `screen_audio_queues` в `audio_io.rs` (включая `SYNTHETIC_AUDIO_OUTPUT_ID`), извлечение `screen_codec`/`screen_hw_encoder`/`screen_bitrate_kbps` в `stats.rs`.

- [ ] **Step 1: Написать падающие юнит-тесты (8 тестов)**
  - `screen_publish_options_match_spec_presets_and_flexfec`: все 4 пресета (`720p30/60`, `1080p30/60`), `simulcast == false`, `fec == FecProtection::adaptive()`, `DegradationPreference`, `H264+Hardware` vs `VP8+Auto`, имя трека `"screen:720p60"` и парсер номинального FPS.
  - `update_screen_share_publish_error_tears_down_video_and_audio`: при ошибке `publish_track` нового видео останавливается и `CaptureSession`, и локальный аудио-захват, и снимается `screen_audio_sid` (Review Focus F1).
  - `local_track_republished_filters_by_source_and_checks_video_audio_sid_independently`: фильтр `TrackSource::{Screenshare, ScreenshareAudio}`, независимая сверка `previous_sid` для видео и аудио, снятие устаревшего `publication.sid()` (Review Focus F2).
  - `track_sid_routing_isolates_camera_screen_voice_and_screen_audio`: `TrackUnsubscribed` и `TrackUnpublished` видео не удаляют голосовые очереди и эмитят `RemoteScreenShareChanged { active: false }` только при исчезновении последнего трека `Screenshare` пира; `TrackSource::Unknown` видео принимается как `Camera` только при отсутствии активной камеры; невалидный UUID пропускается; `ParticipantDisconnected` чистит все `TrackSid` пира; динамическое обновление `(width, height)` и сглаженного бакета FPS (`15/30/60`, ≤ 1 раз / 2 с) + даунскейл входящего кадра `> 1920x1080` (2560×1440 → 1920×1080).
  - `screen_gen_stale_async_outcome_drops_without_publishing`.
  - `audio_io_mixes_voice_and_screen_audio_with_independent_volumes_and_deafen`: в ветке `SYNTHETIC_AUDIO_OUTPUT_ID` дренируются `voice_queues` (`peer_volumes`) и `screen_audio_queues` (`screen_volumes`), суммируются до `soft_clip` и `apm.process_reverse_stream`, `deafened = true` глушит оба (также обновить существующий юнит-тест `audio_io.rs:550-615`).
  - `screen_audio_unavailable_keeps_video_active_without_system_fallback` (`rudis:synthetic:screen-audio-fail`).
  - `stats_extracts_active_screen_codec_hw_and_bitrate`: `stats::extract_screen_stats(&[RtcStats], &mut ScreenBitrateTracker)` считает дельту `bytes_sent`/`timestamp` в `kbps`, извлекает `CodecStats.mime_type` и `power_efficient_encoder`/`encoder_implementation`.

- [ ] **Step 2: Реализовать `media_worker/screen_share.rs`, `media_worker.rs`, `audio_io.rs` и `stats.rs`**
  - В `media_worker/screen_share.rs`:
    - Разделить `CaptureSession` (владеет `Box<dyn ScreenCaptureSession>`, параметрами скейла/пейсера и `Arc<Mutex<Option<NativeVideoSource>>>`) и `ScreenVideoPublisher` (`NativeVideoSource`, `LocalVideoTrack`, `TrackSid`) + `ScreenAudioPublisher` (`NativeAudioSource` 48 кГц моно, `LocalAudioTrack`, `TrackSid`, `dtx: false, red: true, max_bitrate: 96_000`, в обход `VoiceGate` и APM).
    - Однократная кэшированная проба HW H264: `PeerConnectionFactory::default().video_encoder_codecs(VideoEncoderBackend::Hardware)` содержит `libwebrtc::video_codec::VideoCodec::H264` → `livekit::options::VideoCodec::H264` + `livekit::options::VideoEncoderBackend::Hardware` (откат на `VP8` + `Auto` при ошибке `publish_track`); иначе сразу `VP8` + `Auto`.
    - Пайплайн кадров: `DropOldest(2)` + монотонный пейсер (проверяет `bool`-возврат `capture_frame`), локальное превью `VideoSlot::LocalScreen` в SHM ограничено `<= 1280x720 @ 30 FPS`.
    - `UpdateScreenShare`: audio-only не трогает видео; при смене видео `*sink = None` до `unpublish_track(old_sid)`, без перезапуска `CaptureSession`; при ошибке `publish_track` — полный teardown видео + аудио (`stop` + `unpublish` `screen_audio_sid`) + `ScreenShareStopped { reason: Some(...) }`.
  - В `media_worker.rs`:
    - Асинхронный отменяемый запуск с `screen_gen: u64`, `ListScreenSources` в `spawn_blocking`, делегирование `TrackSid`-таблиц, `RoomEvent::TrackUnpublished` (наряду с `TrackUnsubscribed`) и `LocalTrackRepublished` в `screen_share.rs`, `WorkerCommand::ForcePttRelease` → `VoiceGate::force_release()`, полная очистка в `teardown_room_streams` / `Disconnected`.
    - При `TrackSubscribed` для `(TrackSource::Screenshare, RemoteTrack::Video)`: вызывать `publication.set_fec_protection(FecProtection::adaptive())`, парсить номинальный FPS из имени трека `"screen:..."` и обновлять `RemoteScreenShareChanged` при смене фактического `(width, height)` или сглаженного бакета FPS (`15/30/60`, не чаще раза в 2 с).
    - В `pump_remote_video_stream`: перевести декодирование на SIMD `i420_to_abgr` и при входящем кадре `> 1920x1080` масштабировать через `scale_rgba_fit(..., 1920, 1080, ...)` (чётные размеры) до записи в `ShmVideoRing`.
  - В `audio_io.rs`: дренаж `voice_queues` + `screen_audio_queues` с `screen_volumes` (включая `SYNTHETIC_AUDIO_OUTPUT_ID`) до `soft_clip` и `apm.process_reverse_stream`, `deafened` глушит оба; обновить существующий тест `audio_io.rs:550-615`.
  - В `stats.rs` и `media_worker.rs`: при активном `screen_video_publisher` запрашивать статистику напрямую через `screen_video_publisher.track.get_stats().await` (таймаут 1500 мс) и разбирать `Vec<RtcStats>` через `stats::extract_screen_stats(&[RtcStats], &mut ScreenBitrateTracker)` (дельта `bytes_sent`/`timestamp`, `CodecStats.mime_type`, `power_efficient_encoder`/`encoder_implementation`), сбрасывая `ScreenBitrateTracker` при старте/обновлении/остановке демки.

- [ ] **Step 3: Проверить тесты, clippy и лимит строк `media_worker.rs` (< 1500) и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-rtc
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo clippy -p rudis-rtc --all-targets -- -D clippy::all
    wc -l crates/rudis-rtc/src/bin/media_worker.rs crates/rudis-rtc/src/bin/media_worker/screen_share.rs
    ```
  - `git add crates/rudis-rtc/src/ && git commit -m "feat(rtc): implement media-worker screenshare publishing, TrackSid routing, audio mixing and stats"`

---

### Task 10: Mechanical UI contract extensions (`Icon::Monitor`, `UiCursor::NsResize`, `UiInputEvent`, `UiAction`) & workspace callers

**Объём:** результатов 2 · тестов 1 (`icon_monitor_exists_and_parses` + workspace compile gate) · вход ~34k · дифф ~280 строк
**Агенты:** implementer `ds-low` · reviewer `ds-low`
**Снимки:** нет

**Files:**
- Modify: `crates/rudis-text/src/icons/icons.txt`
- Modify: `crates/rudis-text/src/icons.rs` (юнит-тест `icon_monitor_exists_and_parses`)
- Modify: `crates/rudis-ui/src/lib.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/rudis_ui_lib.rs-map.md`, `:91-97, :127-131, :205-209, :236-255, :1016`)
- Modify: `crates/rudis-ui/src/widgets.rs` (`:921`)
- Modify: `crates/rudis-ui/src/auth_screen.rs` (`:374`)
- Modify: `crates/rudis-ui/src/chat_feed.rs` (`:1310`)
- Modify: `crates/rudis-ui/tests/call_settings.rs`
- Modify: `crates/rudis-ui/tests/chat_screen.rs`
- Modify: `crates/rudis-ui/tests/widgets_auth.rs`
- Modify: `crates/rudis-ui/tests/update_modal.rs`
- Modify: `crates/rudis-desktop/src/main.rs` (`map_ui_cursor:393`, `process_ui_actions:606`, `KeyDown/KeyUp:1169,1183`)
- Modify: `crates/rudis-headless/src/lib.rs` (`:2371`)
- Modify: `crates/rudis-headless/src/win_polish_scenes.rs` (`:145`)
- Modify: `crates/rudis-headless/tests/social_scenes.rs` (`:517, :537`)

**Interfaces:**
- Consumes: `HotkeyKey` (Task 2).
- Produces: `Icon::Monitor`, `UiCursor::NsResize`, `MouseButtonKind::{Back, Forward}`, `UiInputEvent::KeyDown/KeyUp { physical_key: Option<HotkeyKey>, .. }`, `UiAction::{SetWindowFullscreen(bool), ConfigureSystemHotkeys, RequestHotkeyPermission}` с компилируемыми ветками во всём workspace.

- [ ] **Step 1: Добавить `monitor` в `icons.txt` и расширить UI enum-контракты во всех файлах `Files`**
  - В `crates/rudis-text/src/icons/icons.txt`: добавить `monitor` (24×24 SVG из `rect`/`path` → `Icon::Monitor`) и юнит-тест `icon_monitor_exists_and_parses`.
  - В `crates/rudis-ui/src/lib.rs`: добавить `UiCursor::NsResize`, `MouseButtonKind::{Back, Forward}`, `physical_key: Option<HotkeyKey>` в `UiInputEvent::KeyDown`/`KeyUp`, варианты `UiAction::{SetWindowFullscreen(bool), ConfigureSystemHotkeys, RequestHotkeyPermission}`.
  - Обновить все исчерпывающие паттерны/литералы в `widgets.rs`, `auth_screen.rs`, `chat_feed.rs`, `rudis-ui/tests/*`, `rudis-headless/*`, и `crates/rudis-desktop/src/main.rs` (`UiCursor::NsResize => CursorIcon::NsResize`, `physical_key: None` до Task 15, заглушки для 3 новых `UiAction` до Task 15).

- [ ] **Step 2: Проверить сборку всего workspace и тесты `rudis-text` и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check --workspace --all-targets
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-text
    ```
  - `git add crates/rudis-text/ crates/rudis-ui/ crates/rudis-desktop/src/main.rs crates/rudis-headless/ && git commit -m "feat(ui): add Icon::Monitor and extend UiCursor, MouseButtonKind, UiInputEvent and UiAction"`

---

### Task 11: `rudis-ui` `sidebar_voice` LIVE badge, `call_panel` draggable splitter, HUD & `active_video_slots`

**Объём:** результатов 3 · тестов 5 · вход ~34k · дифф ~340 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** нет (сводный рендер всех 8 QHD PNG выполняется в Task 16)

**Files:**
- Create: `crates/rudis-ui/src/call_panel_screen.rs` (логика и рендер 6dp шторки и HUD демки, чтобы `call_panel.rs` оставался `< 1500` строк)
- Modify: `crates/rudis-ui/src/sidebar_voice.rs`
- Modify: `crates/rudis-ui/src/call_panel.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/call_panel.rs-map.md`, разделы `desired_top_height_dp`, `render_active_call` HUD)
- Modify: `crates/rudis-ui/src/lib.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/rudis_ui_lib.rs-map.md`, `active_video_slots`, `split_center_column:1058` с учётом 6dp шторки)
- Create: `crates/rudis-ui/tests/stage2_screenshare_ui.rs`

**Interfaces:**
- Consumes: `Icon::Monitor`, `UiCursor::NsResize` (Task 10); `VideoSlot::{LocalScreen, RemoteScreen}`, `ConnectionQuality` (screen stats), `ClientSettingsView::call_panel_height_dp` (Task 2).
- Produces: `active_video_slots()` с экранами, бейдж `LIVE` + `Icon::Monitor` в `sidebar_voice.rs`, перетаскиваемая 6dp шторка с безопасным клампом и персистентностью, строка HUD демки в `call_panel.rs`.

- [ ] **Step 1: Написать падающие UI-тесты в `crates/rudis-ui/tests/stage2_screenshare_ui.rs` (5 тестов)**
  - `splitter_drag_updates_height_and_persists_on_mouse_up` (включая двойной клик для сброса).
  - `splitter_clamps_safely_on_480x360_and_preserves_height_when_collapsed` (Review Focus F5).
  - `active_video_slots_includes_local_and_remote_screens`.
  - `sidebar_voice_renders_live_badge_for_local_and_remote_sharers`.
  - `call_panel_hud_formats_active_screen_codec_hw_and_bitrate`.

- [ ] **Step 2: Реализовать изменения в `sidebar_voice.rs`, `call_panel.rs`, `lib.rs`**
  - В `sidebar_voice.rs`: прокинуть `screen_sharing` (локальный `local_screen_share.is_some()` и удалённый `p.screen_sharing`) в `ParticipantRowSpec`, рисовать `Icon::Monitor` + пилюлю `LIVE` в цепочке иконок справа налево до `Icon::Video`.
  - В `call_panel.rs`: 6dp горизонтальная шторка с hover/drag, `UiCursor::NsResize`, кламп `min_call_h = 160.0_f32.min((center_h - 120.0).max(80.0))`, `max_call_h = (center_h - 120.0).max(min_call_h)`, сохранение `call_panel_height_dp` на `MouseUp` (не стирается при `collapsed = true`), сброс на дефолт по double-click; строка HUD активной демки (`screen_codec`, HW/SW, `screen_bitrate_kbps`).
  - В `lib.rs`: расширить `active_video_slots()` слотами `VideoSlot::LocalScreen` и `VideoSlot::RemoteScreen(p.user_id)`.

- [ ] **Step 3: Проверить тесты `rudis-ui` и закоммитить**
  - Run: `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui --test stage2_screenshare_ui`
  - `git add crates/rudis-ui/ && git commit -m "feat(ui): add sidebar LIVE badge, draggable call splitter, HUD screen stats and active screen slots"`

---

### Task 12: `rudis-ui` Discord-style `CallTile`, Focus/Fullscreen modes, `VolumeTarget::{Voice, Screen}`, `CallButton::ScreenShare` & `audio_warning` banner

**Объём:** результатов 3 · тестов 7 · вход ~42k · дифф ~720 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review UI state transitions Focus Fullscreen and Esc priority`
**Снимки:** нет (сводный рендер всех 8 QHD PNG выполняется в Task 16)

**Files:**
- Modify: `crates/rudis-ui/src/call_panel_screen.rs` (создан в Task 11)
- Modify: `crates/rudis-ui/src/call_panel.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/call_panel.rs-map.md`, разделы `CallButton`, `CallPanelState`, `compute_call_layout`, `VolumePopoverState`)
- Modify: `crates/rudis-ui/src/call_panel_overlay.rs`
- Modify: `crates/rudis-ui/src/lib.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/rudis_ui_lib.rs-map.md` — приоритет `Esc`, `apply_snapshot` сброс fullscreen, `is_call_fullscreen`/`exit_call_fullscreen`)
- Modify: `crates/rudis-ui/tests/stage2_screenshare_ui.rs`

**Interfaces:**
- Consumes: `Icon::Monitor`, `UiAction::SetWindowFullscreen` (Task 10); `CoreCommand::{StopScreenShare, UpdateScreenShare, DismissScreenAudioWarning, SetScreenShareVolume}` (Task 2).
- Produces: `CallTile::{Participant(Uuid), ScreenShare { user_id, is_local }}`, `CallViewMode::{Grid, Focus(CallTile)}`, `VolumeTarget::{Voice(Uuid), Screen(Uuid)}` (с сохранением обёртки `open_volume_popover(user_id, ...)` для обратной совместимости `rudis-headless/src/lib.rs:704`), `CallButton::ScreenShare`, меню активной демки (в `call_panel_screen.rs`), баннер `audio_warning`, полноэкранный режим с приоритетом `Esc`.

- [ ] **Step 1: Добавить 7 падающих UI-тестов в `crates/rudis-ui/tests/stage2_screenshare_ui.rs`**
  - `call_grid_creates_separate_tiles_for_participants_and_screenshares` (`contain`, `720p 60 FPS` без `0 FPS`, `В ЭФИРЕ`).
  - `click_tile_enters_focus_and_debounce_holds_1500ms_on_republish`.
  - `fullscreen_toggle_and_auto_exit_on_leave_or_minimize`.
  - `esc_priority_popover_before_fullscreen_before_normal` (Review Focus F5).
  - `volume_popover_targets_screen_audio_only_for_remote_with_audio`.
  - `call_button_screenshare_compact_bar_and_active_menu`.
  - `audio_warning_banner_enables_system_audio_or_dismisses`.

- [ ] **Step 2: Реализовать `call_panel_screen.rs` и интегрировать в `call_panel.rs`, `call_panel_overlay.rs`, `lib.rs`**
  - В `call_panel_screen.rs`: `CallTile`, `CallViewMode`, раскладка `Focus` (главная сцена + верхняя строка «Экран <Имя>»/«Сетка»/«На весь экран» + сворачиваемая лента миниатюр), debounce `1500 ms`, `contain`-прямоугольник, бейджи, баннер `audio_warning`, меню активной демки («Изменить качество / звук», «Остановить эфир»).
  - В `call_panel.rs` и `call_panel_overlay.rs`: `VolumeTarget::{Voice(Uuid), Screen(Uuid)}` в `VolumePopoverState` (сохранив `pub fn open_volume_popover(user_id, ...)` как обёртку над `VolumeTarget::Voice(user_id)`), `CallButton::ScreenShare` с адаптивным сжатием подписей при `snapped.w < total_w + 24.0`.
  - В `lib.rs`: при `call_panel.is_fullscreen()` отдавать панели звонка весь viewport (скрывая сайдбар/чат/участников), реализовать приоритет `Esc` `(1) modal/popover/capture -> (2) Fullscreen->Focus -> (3) normal`, добавить `pub fn is_call_fullscreen(&self) -> bool` и `pub fn exit_call_fullscreen(&mut self)`, сбрасывать fullscreen при `active_call.is_none()` в `apply_snapshot`, при истечении 1500 мс debounce сфокусированной демки и при `LeaveCall`/`MinimizeToTray`.

- [ ] **Step 3: Проверить тесты `rudis-ui` и закоммитить**
  - Run: `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui`
  - `git add crates/rudis-ui/ && git commit -m "feat(ui): add Discord-style call tiles, Focus/Fullscreen modes, screen volume and audio warning banner"`

---

### Task 13: `rudis-ui` `ScreenSharePickerModal` (Vesktop-style Start/Update modal)

**Объём:** результатов 1 · тестов 6 · вход ~32k · дифф ~480 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** нет (сводный рендер всех 8 QHD PNG выполняется в Task 16)

**Files:**
- Create: `crates/rudis-ui/src/screen_share_picker.rs`
- Modify: `crates/rudis-ui/src/call_panel.rs` (открытие модалки `Start` по кнопке «Экран»)
- Modify: `crates/rudis-ui/src/call_panel_screen.rs` (открытие модалки `Update` из меню активной демки)
- Modify: `crates/rudis-ui/src/lib.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/rudis_ui_lib.rs-map.md` — состояние и рендер/ввод модалки)
- Create: `crates/rudis-ui/tests/stage2_picker_ui.rs`

**Interfaces:**
- Consumes: `ScreenSourceInfo`, `AudioAppSourceInfo`, `ScreenShareConfig`, `ScreenResolution`, `ScreenFrameRate`, `ScreenContentType`, `ScreenAudioMode`, `CoreCommand::{RefreshScreenSources, StartScreenShare, UpdateScreenShare}` (Task 2); `Icon::Monitor` (Task 10).
- Produces: `ScreenSharePickerModal` (`open_start`, `open_update`, `is_open`, `render`, `handle_event`).

- [ ] **Step 1: Написать 6 падающих UI-тестов в `crates/rudis-ui/tests/stage2_picker_ui.rs`**
  - `picker_start_disabled_when_no_source_selected`.
  - `picker_start_selects_window_defaults_to_app_audio_and_emits_start`.
  - `picker_update_mode_hides_source_picker_and_emits_update`.
  - `picker_linux_monitor_defaults_none_and_warns_on_system_echo`.
  - `picker_monitor_app_audio_disabled_without_selected_app_stream`.
  - `picker_wayland_portal_card_allows_start_without_prelisted_window`.

- [ ] **Step 2: Реализовать `crates/rudis-ui/src/screen_share_picker.rs` и подключить в `call_panel.rs`, `call_panel_screen.rs`, `lib.rs`**
  - Вкладки «Окна» | «Экраны» (или информационная карточка Wayland-портала), список источников + «Обновить» (`RefreshScreenSources`).
  - Сегментированные кнопки: Разрешение (`720p` | `1080p`), Частота кадров (`30 FPS` | `60 FPS`), Тип контента (`Плавность (игры)` | `Чёткость (текст)` + 1-строчная подсказка).
  - Выпадающий список «Источник звука» (`Звук приложения`, `Весь звук системы`, `Без звука` + аудиопотоки) + «Обновить», политика дефолтов и предупреждение об эхе по Q1/§6.3.
  - Кнопки «Отмена» (`Esc`) и «Начать эфир» / «Применить».

- [ ] **Step 3: Проверить тесты `rudis-ui` и закоммитить**
  - Run: `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui --test stage2_picker_ui`
  - `git add crates/rudis-ui/ && git commit -m "feat(ui): add Vesktop-style ScreenSharePickerModal for Start and live Update"`

---

### Task 14: `rudis-ui` `SettingsTab::Hotkeys` & in-focus hotkey anti-double / fallback

**Объём:** результатов 2 · тестов 7 · вход ~34k · дифф ~540 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review hotkey anti-double and PTT capture failsafe`
**Снимки:** нет (сводный рендер всех 8 QHD PNG выполняется в Task 16)

**Files:**
- Create: `crates/rudis-ui/src/settings_hotkeys_tab.rs`
- Modify: `crates/rudis-ui/src/settings_modal.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/settings_modal.rs-map.md`, разделы `SettingsTab`)
- Modify: `crates/rudis-ui/src/settings_tabs.rs` (`:524-529` — синхронизация отображения и захвата PTT на вкладке `AudioVideo` с `hotkeys.push_to_talk`)
- Modify: `crates/rudis-ui/src/lib.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/rudis_ui_lib.rs-map.md`, `handle_in_focus_hotkeys`)
- Create: `crates/rudis-ui/tests/stage2_hotkeys_ui.rs`

**Interfaces:**
- Consumes: `GlobalHotkeyAction`, `HotkeyKey`, `ModifierSet`, `HotkeyBinding`, `GlobalHotkeysConfig`, `GlobalHotkeyBackendStatus`, `CoreCommand::ForcePttRelease` (Task 2); `UiInputEvent::KeyDown/KeyUp { physical_key }`, `MouseButtonKind::{Back, Forward}`, `UiAction::{ConfigureSystemHotkeys, RequestHotkeyPermission}` (Task 10).
- Produces: `SettingsTab::Hotkeys`, `UiApp::is_capturing_hotkey() -> bool`, `dispatch_in_focus_hotkeys(...)` с анти-дублем и фолбэком.

- [ ] **Step 1: Написать 7 падающих UI-тестов в `crates/rudis-ui/tests/stage2_hotkeys_ui.rs`**
  - `hotkeys_tab_captures_modifiers_and_mouse4_and_cancels_on_esc` (старт записи немедленно эмитит `CoreCommand::ForcePttRelease`, Review Focus F4).
  - `hotkeys_tab_detects_duplicate_bindings_and_allows_clear` (синхронизация с `AudioVideo` PTT).
  - `hotkeys_tab_status_card_actions_portal_and_permission`.
  - `in_focus_hotkeys_skips_actions_bound_globally_anti_double`.
  - `in_focus_hotkeys_handles_all_three_actions_when_backend_unavailable` (включая сохранение локального `M` при `toggle_mute == None`).
  - `in_focus_hotkeys_text_input_suppresses_pressed_but_delivers_ptt_release` (Review Focus F4).
  - `settings_tab_hotkeys_persists_canonical_hotkey_key_not_winit_other`.

- [ ] **Step 2: Реализовать `settings_hotkeys_tab.rs`, обновить `settings_modal.rs` и `lib.rs`**
  - В `settings_hotkeys_tab.rs`: карточка статуса бэкенда (`Active`, `PortalConfigured` + «Настроить в системе», `PermissionRequired` + «Запросить доступ», `Unavailable` + подсказка про фокус, Windows UIPI справка), 3 строки действий с захватом и проверкой дублей, `dispatch_in_focus_hotkeys(...)`.
  - В `settings_modal.rs`: добавить `SettingsTab::Hotkeys`, синхронизировать PTT на `AudioVideo`, при `capturing_hotkey: None -> Some(_)` немедленно эмитить `CoreCommand::ForcePttRelease`.
  - В `lib.rs`: делегировать `handle_in_focus_hotkeys` в `settings_hotkeys_tab::dispatch_in_focus_hotkeys`, добавить `UiApp::is_capturing_hotkey(&self) -> bool`.

- [ ] **Step 3: Проверить тесты `rudis-ui` и закоммитить**
  - Run: `flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui`
  - `git add crates/rudis-ui/ && git commit -m "feat(ui): add SettingsTab::Hotkeys, capture failsafe and in-focus anti-double fallback"`

---

### Task 15: `rudis-desktop` `hotkeys_bridge.rs` & `main.rs` integration

**Объём:** результатов 2 · тестов 6 · вход ~34k · дифф ~380 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high` — `high: task review desktop event loop and hotkey bridge`
**Снимки:** нет

**Files:**
- Create: `crates/rudis-desktop/src/hotkeys_bridge.rs`
- Modify: `crates/rudis-desktop/src/main.rs` (карта: `/home/reyan/projects/rudis/.superpowers/sdd/2026-12-31-stage2-screenshare-hotkeys-plan/facts/desktop_main.rs-map.md`, разделы `active_video_streaming`, `detect_ui_zoom_shortcut`, `WindowEvent::KeyboardInput`/`MouseInput`, `UiAction` dispatch)

**Interfaces:**
- Consumes: `HotkeyKey`, `GlobalHotkeysConfig`, `GlobalHotkeyBackendStatus`, `CoreCommand::{SetPttActive, ForcePttRelease, SetMuted, SetDeafened, UpdateGlobalHotkeyStatus}` (Task 2); `PlatformHotkey*`, `PlatformHotkeyEvent`, `GlobalHotkeyBackend`, `WindowHost::set_fullscreen` (Tasks 4–5); `UiInputEvent::KeyDown/KeyUp { physical_key }`, `MouseButtonKind::{Back, Forward}`, `UiAction::{SetWindowFullscreen, ConfigureSystemHotkeys, RequestHotkeyPermission}`, `UiApp::{is_capturing_hotkey, is_call_fullscreen, exit_call_fullscreen}` (Tasks 10, 12, 14).
- Produces: полная связка глобальных хоткеев, физических клавиш, `Mouse4`/`Mouse5`, `Fullscreen` (включая `CloseRequested -> MinimizeToTray`) и `active_video_streaming` в `rudis-desktop` (при сохранении `main.rs < 1500` строк за счёт выноса контроллера хоткеев в `hotkeys_bridge.rs`).

- [ ] **Step 1: Написать 6 падающих юнит-тестов в `crates/rudis-desktop/src/hotkeys_bridge.rs`**
  - `bridge_roundtrip_platform_and_core_hotkey_types`.
  - `bridge_winit_physical_key_to_hotkey_key`.
  - `bridge_translates_force_ptt_release_one_to_one` (`PlatformHotkeyEvent::ForcePttRelease` → `CoreCommand::ForcePttRelease`).
  - `bridge_text_input_suppresses_unmodified_printable_pressed_only` (Review Focus F4).
  - `bridge_paused_during_capture_drops_pressed_and_allows_status`.
  - `bridge_mute_deafen_dispatch_toggles_from_snapshot_without_duplicate_sound`: `Pressed(ToggleMute)` / `Pressed(ToggleDeafen)` принимает `(muted, deafened)` из последнего `AppStateSnapshot` (`snapshot.is_muted()` / `snapshot.is_deafened()`, работает до и во время звонка) и эмитит ровно `CoreCommand::SetMuted(!muted)` / `CoreCommand::SetDeafened(!deafened)` без дублирования звука на десктопе.

- [ ] **Step 2: Реализовать `hotkeys_bridge.rs` и интегрировать в `crates/rudis-desktop/src/main.rs`**
  - В `hotkeys_bridge.rs`: 1:1 конвертация `PlatformHotkey*` ↔ `rudis-core`, `winit::keyboard::PhysicalKey` ↔ `HotkeyKey`, трансляция `PlatformHotkeyEvent` → `Option<CoreCommand>` (принимая текущие `(muted, deafened)` из `snapshot`, фильтр текстового фокуса `Pressed`-only и паузу записи), плюс обёртка `DesktopHotkeyController` и вынос `detect_ui_zoom_shortcut`, чтобы удержать `main.rs < 1500` строк.
  - В `main.rs`: инициализация `DesktopHotkeyController`, синхронизация `settings.hotkeys` и `set_paused(ui.is_capturing_hotkey())`, `StatusChanged` → `CoreCommand::UpdateGlobalHotkeyStatus`, заполнение `physical_key` в `KeyboardInput`, отключение `detect_ui_zoom_shortcut` при `is_capturing_hotkey()`, проброс `MouseButton::{Back, Forward}`, синхронизация `WindowHost::set_fullscreen(self.ui.is_call_fullscreen())` через `last_fullscreen: bool` (как `last_cursor`) + явный сброс `self.ui.exit_call_fullscreen()` и `window.set_fullscreen(false)` в `minimize_to_tray_or_exit` (`CloseAction::MinimizeToTray`, `:774-786`), вызов `configure_shortcuts(Some(&window_host))` и `request_permission()`, расширение `active_video_streaming()` на локальную и удалённые демки.

- [ ] **Step 3: Проверить тесты, сборку `rudis-desktop` и лимит строк `main.rs` (< 1500) и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-desktop
    flock /tmp/rudis-stage2-cargo.lock env CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check -p rudis-desktop --no-default-features
    wc -l crates/rudis-desktop/src/main.rs crates/rudis-desktop/src/hotkeys_bridge.rs
    ```
  - `git add crates/rudis-desktop/src/ && git commit -m "feat(desktop): wire hotkeys_bridge, Mouse4/5, fullscreen and screenshare streaming"`

---

### Task 16: `rudis-headless` Stage 2 visual scenes (`2560x1440` @ `1.333`) & automated layout assertions

**Объём:** результатов 1 · тестов 5 (рендерят 8 PNG) · вход ~26k · дифф ~420 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** `stage2_grid_splitter_default`, `stage2_grid_splitter_dragged`, `stage2_focus_banner_volume`, `stage2_fullscreen`, `stage2_picker_start`, `stage2_picker_update`, `stage2_settings_hotkeys`, `stage2_settings_hotkeys_capture`

**Files:**
- Create: `crates/rudis-headless/src/stage2_scenes.rs`
- Modify: `crates/rudis-headless/src/lib.rs` (добавить `pub mod stage2_scenes;` рядом с `:8-13`)
- Create: `crates/rudis-headless/tests/stage2_screenshare_hotkeys.rs`

**Interfaces:**
- Consumes: `render_ui_scene_png` (`crates/rudis-headless/src/lib.rs:171-193`), образец `crates/rudis-headless/tests/social_scenes.rs:29-89`, все UI-компоненты Tasks 11–14.
- Produces: детерминированный рендер всех 8 PNG Этапа 2 в `/tmp/rudis-stage2-png/` при `2560x1440` scale `1.333` с автопроверкой непустых PNG и отсутствия перекрытий/обрезок.

- [ ] **Step 1: Реализовать `crates/rudis-headless/src/stage2_scenes.rs` и 5 тестов в `tests/stage2_screenshare_hotkeys.rs`**
  - По образцу `tests/social_scenes.rs` (`WIDTH = 2560`, `HEIGHT = 1440`, `SCALE = 1.333`), вывод в `/tmp/rudis-stage2-png/`:
    1. `test_stage2_grid_and_splitter` → `stage2_grid_splitter_default.png` + `stage2_grid_splitter_dragged.png` (сетка с плиткой демки `720p 60 FPS` + `В ЭФИРЕ` + `contain` + сайдбар `LIVE` + шторка).
    2. `test_stage2_focus_banner_volume` → `stage2_focus_banner_volume.png` (фокус-режим, лента миниатюр, HUD кодека/HW/битрейта, янтарный баннер звука, поповер громкости демки).
    3. `test_stage2_fullscreen` → `stage2_fullscreen.png` (полноэкранный режим без сайдбара и чата).
    4. `test_stage2_picker_modals` → `stage2_picker_start.png` + `stage2_picker_update.png` (Vesktop-пикер Start и Update).
    5. `test_stage2_settings_hotkeys` → `stage2_settings_hotkeys.png` + `stage2_settings_hotkeys_capture.png` (вкладка «Горячие клавиши» с модификаторами/`Mouse4`, статус бэкенда, режим захвата).

- [ ] **Step 2: Запустить headless-тесты (Mesa software EGL) и закоммитить**
  - Run:
    ```bash
    flock /tmp/rudis-stage2-cargo.lock env LIBGL_ALWAYS_SOFTWARE=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-headless --test stage2_screenshare_hotkeys
    ```
  - Expected: все 5 тестов зелёные, все 8 PNG лежат в `/tmp/rudis-stage2-png/`.
  - `git add crates/rudis-headless/ && git commit -m "test(headless): add Stage 2 screenshare and hotkeys QHD visual scenes"`

---

## Final Integration & Visual Verification Gate (SDD-закрытие `[D3]`)

После завершения Tasks 1–16 в worktree `.worktrees/stage2-screenshare-hotkeys`:
1. Прогнать все жёсткие ворота workspace под `flock /tmp/rudis-stage2-cargo.lock`:
   - `make fmt-check`
   - `cargo check --workspace --all-targets`
   - `cargo check -p rudis-desktop --no-default-features`
   - `cargo check -p rudis-server`
   - `cargo clippy --workspace --all-targets -- -D clippy::all`
   - `LIBGL_ALWAYS_SOFTWARE=1 cargo test --workspace`
   - `python3 scripts/build_macos.py --self-test`
   - `make rss` (сверка, что dormant idle RSS до звонка не вырос)
2. **Обязательный осмотр всех 8 PNG глазами** в главной сессии через `read_file` (`/tmp/rudis-stage2-png/*.png`, `2560x1440` scale `1.333`) — проверить отсутствие сдвигов, обрезок, перекрытий и вылетов с базовой линии.
3. Финальное перекрёстное ревью ветки `73facbd..HEAD` (`ds-high` + `final-reviewer`), закрытие находок, обновление `Goal-Anchor` (`[D3]`) без мержа в `main` и без `git push`.
