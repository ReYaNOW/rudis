# Stage 3: Android-клиент Rudis — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use `superpowers:subagent-driven-development` to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Построить нативный Android-клиент Rudis (`arm64-v8a`, `minSdk 30`, `targetSdk 35`) по утверждённым O1-макетам на общем ядре `rudis-core` / `rudis-draw` / `rudis-gl` / `rudis-text` / `rudis-ui` и новом DSP-крейте `rudis-denoise` с переносом 120 FPS / EGL / IME-решений из `rlaude`, ленивым LiveKit Android SDK `2.32.0`, прямым YUV/I420-шейдером (`O3`), альбомной ориентацией полноэкранного `LIVE` (`O2`), джобой `android-apk` в CI (`O1`), реальными тестами и нативной проверкой на телефоне по `adb`.

**Architecture:** Rust-библиотека `crates/rudis-android` (`cdylib` + `rlib`) разделена на два уровня владения: `RudisCoreHost` (`Application`-scope, держит `CoreRuntime`, `AndroidMediaEngine`, `AudioPipelineState` из `rudis-denoise`) и `UiSession` (`Activity`-scope, держит `EglState`, `GlExecutor`, `TextSystem`, `MobileUi`). Тонкая Kotlin/Gradle-оболочка `android/` (под обёрткой `android/build.sh`) обслуживает `SurfaceView`/`Choreographer`, `EditText`, `AndroidKeyStore`, `Pickers`/`Downloads`, `CallForegroundService` и ленивый `LiveKitBridge` (`2.32.0`).

**Tech Stack:** Rust (`edition = "2024"`, `1.92+`), `glow` (GLES 3.0 / GL 3.3 Core), `swash`, `tokio`/`reqwest`/`rustls (ring)`, `jni = "0.21"`, C (`faster-enhancer` ARM64 NEON/dotprod/i8mm), Kotlin + Gradle + R8, Android NDK `28.2.13676358`, Build-Tools `35.0.0`, `io.livekit:livekit-android:2.32.0`, Mesa GLES 3.0 (`rudis-headless`).

**Spec:** [stage3-android-spec.md](file:///home/reyan/projects/rudis/docs/superpowers/specs/stage3-android-spec.md) (`approved`, `rev3` + `O1` + `O2` + `O3`).

**Карты больших файлов (>1000 строк) в workspace плана:**
- `.superpowers/sdd/2027-01-01-stage3-android-plan/facts/rudis-core-map.md`
- `.superpowers/sdd/2027-01-01-stage3-android-plan/facts/rudis-media-ui-map.md`
- `.superpowers/sdd/2027-01-01-stage3-android-plan/facts/rlaude-headless-ci-map.md`

---

## Global Constraints

- **Платформа и ABI:** `minSdk = 30`, `targetSdk = 35`, только `arm64-v8a`; `android:allowBackup="false"`, `android:extractNativeLibs="false"`, Gradle `useLegacyPackaging = false`, линковка `-Wl,-z,max-page-size=16384`; каждый `.so` внутри APK обязан иметь `p_align == 0x4000`, APK обязан проходить `zipalign -c -P 16 -v 4`.
- **Гигиена сборок и тестов (параллельная сессия `#1489`):** все локальные `cargo` и `make` вызовы оборачивать в `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 ...`; для `rudis-headless` и EGL-тестов всегда `LIBGL_ALWAYS_SOFTWARE=1`; `CARGO_TARGET_DIR` не экспортировать.
- **Безопасность Rust и `clippy.toml`:** ноль `.unwrap()` / `.expect()` в production-коде; не вызывать `std::process::Command::{spawn,output,status}` и `std::env::{set_var,remove_var}` вне `rudis-platform`; не подавлять предупреждения `#[allow(...)]`; файлы ≤ 1500 строк.
- **Копирайтинг и цвета (O1):** понятные семье русские формулировки, без сленга («Войс», «Мик») и техножаргона («P2P», «FCM», «GLES»); `LIVE` и `мс` оставляем; цвета строго из `rudis_draw::palette` (включая `BG_PANEL #262933` и `BTN_NEUTRAL #383A47`).
- **Округление и 120 FPS:** скролл, координаты и базовые линии текста округляются в целые пиксели; 0 FPS в покое (damage-driven); `CoreWorker` полностью уходит в suspend в фоне вне звонка (`0%` wake-up); `LiveKit.create()` вызывается только при `join_room`.
- **Владение `Cargo.toml` / `Cargo.lock`:** корневой `Cargo.toml` правят последовательно только Task 1 (`rudis-denoise`) и Task 11 (`rudis-android` + `jni`).

## Review Focus

1. **Потеря EGL-контекста (`GpuLost`) без смены `frame.version`:** `surfaceDestroyed → surfaceCreated` не должен оставлять чёрные прямоугольники или утечку `pending_frees` в `AvatarTextureCache` / `VideoTexturePool` / `TextSystem` → прибито тестом в **Task 6** и **Task 17**.
2. **Устаревшие JNI-коллбэки и переключение камеры/аудио на гонке `join → leave → join`:** события/кадры/аудио от предыдущего `call_session_id` или отклонённой смены камеры не должны менять состояние нового звонка или ронять процесс → прибито тестами в **Task 3**, **Task 11**, **Task 16**.
3. **Потоковые вложения > 100 MiB и `Logout` / `SessionRevoked` при мёртвой сети:** `CoreWorker` не блокируется, RAM не удваивается, `Logout` завершается за ≤ 3 с, все временные файлы `PickersBridge` удаляются при любом переходе `auth_phase → LoggedOut`, а `delete_source = false` не трогает пользовательские/фикстурные файлы → прибито тестами в **Task 5** и **Task 15**.
4. **Прямой YUV/I420-шейдер (`O3`) на нечётных размерах, BT.601/BT.709 и `mirror`:** I420-кадр с `width`/`height` (включая `mirror = true` для `LocalPreview` и невалидные буферы `w == 0` / неверная длина) должен корректно рисоваться в GLES 3.0 и Desktop GL 3.3 Core без паники и без цветных артефактов → прибито тестами в **Task 2**, **Task 6**, **Task 11**.
5. **Повреждённый `AndroidKeyStore` (`AEADBadTagException`) и `MandatoryUnsupported` на старте:** однократное чтение секрета на старте не должно затирать предупреждение `SecretStoreError::Corrupted` до экрана `Auth`, а `is_suspended()` не должен сбрасывать состояние экрана `Auth` или оставлять живым ни один из 7 таймеров `CoreWorker` → прибито тестами в **Task 3**, **Task 4**, **Task 14**.

## Таблица общих интерфейсов

| Компонент | Интерфейс / контракт | Поставщик | Потребители |
|---|---|---|---|
| `rudis-denoise` | `VoiceNoiseSuppressor::process_samples(&mut self, samples: &mut [i16]) -> bool`, `VoiceNoiseSuppressor::reset()`, `FeEngineSlot` (`Mutex::try_lock`), `GateMode`, `VoiceGate::evaluate_at_ms` | Task 1 | Task 1 (`rudis-rtc`), Task 11, Task 12 |
| `rudis-draw` / `rudis-gl` | `palette::{BG_PANEL, BTN_NEUTRAL}`, `QuadKind::YuvI420 = 5`, `YuvColorSpace`, `YuvI420Upload`, `DrawCmd::UploadYuvI420`, `DrawList::upload_yuv_i420`, `DrawList::yuv_image` | Task 2 | Task 6, Task 8–10, Task 17 |
| `rudis-core` | `CoreRuntimeConfig::for_android`, `CoreRuntime::{subscribe_snapshots -> Receiver<Arc<AppStateSnapshot>>, snapshot_if_changed}`, `UiVideoFrame { .., mirror: bool, yuv_i420: Option<Arc<YuvI420Frame>> }`, `SecretStoreError::Corrupted(String)`, `CoreCommand::{SetAppForeground, NetworkChanged, UploadAttachmentFromPath, TrimMemory, ClearMediaCache}`, `AppStateSnapshot::{active_audio_output, media_cache_bytes}`, `StateStorage::{resolve_path, exists_file}` | Task 3, Task 4, Task 5 | Task 6–12, Task 17 |
| `rudis-ui` | `AvatarTextureCache::reset_gpu`, `VideoTexturePool::{reset_gpu, bind_frame}` (RGBA + I420 + `mirror`), `mobile::MobileUi::{new, frame, on_touch, on_insets, on_back, on_gpu_lost, needs_redraw, active_ime_fields, requested_orientation}` | Task 6, Task 7–10 | Task 12, Task 17 |
| `rudis-android` ↔ Kotlin | `RudisCoreHost`, JNI 4 домена (`nativeAttachActivity`/`nativeFrame`/`nativeTouch`/`nativeSetInsets`/`nativeEvent`, `nativeVideoFrameYuv`/`nativeVideoFrame`, `nativeAudioProcessFrame`), канонические `DeviceId` (`"front"`, `"back"`, `"speaker"`, `"earpiece"`, `"wired"`, `"bluetooth"`) | Task 11, Task 12 | Task 13–16 |

---

## Группа A — Фундамент (`rudis-denoise`, `rudis-draw`/`rudis-gl`, `rudis-core`, `rudis-text`, `rudis-ui` GPU)

### Task 1: Вынос чистого DSP-крейта `crates/rudis-denoise` (`FastEnhancer` + `VoiceGate`) и рефакторинг `rudis-rtc`

**Объём:** результатов 2 · тестов 7 · вход ~28k · дифф ~650 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high — high: task review concurrency FFI FastEnhancer`
**Снимки:** нет
**Зависит от:** нет

**Files:**
- Create: `crates/rudis-denoise/Cargo.toml`
- Create: `crates/rudis-denoise/build.rs` (перенос логики `crates/rudis-rtc/build.rs:1-255` с `-DFE_QGEMM_QUIET` для release/android и без гейта на фичу `worker`)
- Create: `crates/rudis-denoise/vendor/faster-enhancer/` (перенос из `crates/rudis-rtc/vendor/faster-enhancer/`, с `#[cfg]`-защитой `#if !defined(__ANDROID__)` вокруг `mlock()` в `src/fe_pipeline.c:45-69`)
- Create: `crates/rudis-denoise/src/lib.rs`, `crates/rudis-denoise/src/denoise.rs`, `crates/rudis-denoise/src/gate.rs`
- Modify: `Cargo.toml` (добавить `crates/rudis-denoise` в `workspace.members` и `workspace.dependencies`)
- Modify: `crates/rudis-rtc/Cargo.toml`, `crates/rudis-rtc/build.rs`, `crates/rudis-rtc/src/audio.rs`, `crates/rudis-rtc/src/audio/denoise.rs` (делегировать в `rudis-denoise`, удалить дубликат `crates/rudis-rtc/vendor/faster-enhancer/`)

*(См. карту `.superpowers/sdd/2027-01-01-stage3-android-plan/facts/rudis-media-ui-map.md`, пп. 1–4.)*

**Interfaces:**
- Consumes: `cc = "1"` (build-dep). Ноль зависимостей от `rudis-core`, `rudis-platform`, `memmap2`, `tokio`.
- Produces:
  - `rudis_denoise::NoiseSuppressionMode { Off, WebRtcClean, FastEnhancer }`
  - `rudis_denoise::VoiceProcessingConfig { pub noise_mode: NoiseSuppressionMode, pub agc_enabled: bool }`
  - `rudis_denoise::fast_enhancer_available() -> bool`
  - `rudis_denoise::FeEngineSlot` (под `Mutex`: non-blocking `try_process_samples(&self, session_id: u64, samples: &mut [i16]) -> FeProcessOutcome`, `reset_for_session(&self, session_id: u64)`, `free_if_idle(&self)`)
  - `rudis_denoise::VoiceNoiseSuppressor` (адаптер 320-сэмпловых кадров с `ADAPTER_PREFILL_SAMPLES = 320`, `ADAPTER_BUF_CAP = 5120`, поддержкой `1 <= samples.len() <= 4800`, `process_10ms(&mut self, frame: &mut [i16; 480])`, `process_samples(&mut self, samples: &mut [i16]) -> Result<(), DenoiseError>`)
  - `rudis_denoise::GateMode { AlwaysOn, VoiceActivity { threshold_db: f32 }, PushToTalk { active: bool } }` и `rudis_denoise::VoiceGate` (`new`, `set_mode`, `evaluate_at_ms`, `evaluate`, `force_release`, `VoiceGateOutput`).

- [ ] **Step 1: Написать тесты в `crates/rudis-denoise/src/denoise.rs` и `gate.rs`**
  - `test_process_samples_arbitrary_chunk_sizes`: прогнать `160`, `320`, `480`, `960`, `4800` сэмплов 48 kHz PCM; убедиться, что длина сохраняется, значения конечные и не NaN/0 при ненулевом сигнале после prefill (320 сэмплов).
  - `test_process_samples_rejects_empty_and_oversized`: негативный кейс `samples.len() == 0` и `samples.len() == 4801` → `Err(DenoiseError::InvalidFrameLen)` без паники.
  - `test_fe_slot_try_lock_busy_returns_passthrough`: удержать `Mutex` слота из другого потока, вызвать `try_process_samples` → мгновенный возврат `FeProcessOutcome::BusyPassthrough`, буфер не испорчен.
  - `test_fe_slot_reset_on_session_change`: смена `session_id` вызывает `fe_reset()` и сбрасывает буферы адаптера.
  - `test_fe_slot_fallback_after_five_slow_frames`: имитация 5 подряд кадров >8 мс → возврат `FeProcessOutcome::FallbackToWebRtcNs`.
  - `test_fe_slot_free_and_reinit`: `free_if_idle()` + повторный `try_process_samples()` безопасно вызывает `fe_init()` заново.
  - `test_voice_gate_vad_hold_and_ptt`: проверка `GateMode::VoiceActivity` (открытие по порогу + hold) и `PushToTalk`.

- [ ] **Step 2: Запустить тесты `rudis-denoise` (ожидаем красную сборку/тесты до реализации)**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-denoise`

- [ ] **Step 3: Реализовать `crates/rudis-denoise` и переключить `crates/rudis-rtc`**
  - В `vendor/faster-enhancer/src/fe_pipeline.c` обернуть `mlock()` в `#if !defined(__ANDROID__)` (на Android — no-op).
  - В `crates/rudis-denoise/src/denoise.rs` реализовать `FastEnhancerAdapter` с `ADAPTER_PREFILL_SAMPLES = 320`, `ADAPTER_BUF_CAP = 5120`, и `FeEngineSlot` на `Mutex` с `try_lock()` без блокировки RT-потока; логировать код ошибки `fe_init` из Rust.
  - В `crates/rudis-rtc` заменить локальный вендор и `denoise.rs`/`VoiceGate` на реэкспорт/адаптер из `rudis-denoise` (маппинг `rudis_core::traits::VoiceMode ↔ rudis_denoise::GateMode`).

- [ ] **Step 4: Проверить тесты `rudis-denoise` и `rudis-rtc`**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-denoise -p rudis-rtc`
  - Expected: все тесты `rudis-denoise` (7+) и `rudis-rtc` зелёные; `cargo check --target aarch64-linux-android -p rudis-denoise` без ошибок.

- [ ] **Step 5: Commit**
  - `git add Cargo.toml Cargo.lock crates/rudis-denoise crates/rudis-rtc && git commit -m "feat(denoise): extract pure rudis-denoise crate with Android-safe FastEnhancer"`

---

### Task 2: `rudis-draw` + `rudis-gl` (`O3` — прямой YUV/I420-шейдер + константы `BG_PANEL`/`BTN_NEUTRAL`)

**Объём:** результатов 2 · тестов 6 · вход ~24k · дифф ~420 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high — high: task review shader YUV I420 GLES`
**Снимки:** нет
**Зависит от:** нет

**Files:**
- Modify: `crates/rudis-draw/src/geometry.rs` (добавить `palette::BG_PANEL` `#262933` и `palette::BTN_NEUTRAL` `#383A47`)
- Modify: `crates/rudis-draw/src/draw_list.rs` (`QuadKind::YuvI420 = 5`, `YuvColorSpace`, `YuvI420Upload`, `DrawCmd::UploadYuvI420`, методы `DrawList::upload_yuv_i420` и `DrawList::yuv_image`)
- Modify: `crates/rudis-draw/src/lib.rs` (реэкспорт `YuvColorSpace`, `YuvI420Upload`)
- Modify: `crates/rudis-gl/src/shaders.rs` (семплеры `u_yuv_u`, `u_yuv_v` и ветка `kind == 5.0` с BT.601/BT.709 limited/full + rounded corner coverage)
- Modify: `crates/rudis-gl/src/lib.rs` (хранение 3-плоскостных R8 текстур `(Y, U, V)` по `TextureId`, `GL_UNPACK_ALIGNMENT = 1`, `UploadYuvI420`, очистка в `FreeTexture`, биндинг юнитов 1/2/3 при `QuadKind::YuvI420`)
- Test: `crates/rudis-headless/tests/yuv_shader.rs`

*(См. карту `.superpowers/sdd/2027-01-01-stage3-android-plan/facts/rudis-media-ui-map.md`, пп. 5–10.)*

**Interfaces:**
- Consumes: `rudis_draw::DrawList`, `rudis_gl::GlExecutor`, `rudis_headless::HeadlessRenderer`.
- Produces:
  - `rudis_draw::palette::{BG_PANEL, BTN_NEUTRAL}`
  - `rudis_draw::QuadKind::YuvI420 = 5`
  - `rudis_draw::YuvColorSpace { Bt601Limited = 0, Bt709Limited = 1, Bt601Full = 2, Bt709Full = 3 }`
  - `rudis_draw::YuvI420Upload { pub tex: TextureId, pub w: u32, pub h: u32, pub offset: usize }` (плотно упакованные плоскости: `Y = w*h`, `U = cw*ch`, `V = cw*ch`, где `cw = w.div_ceil(2)`, `ch = h.div_ceil(2)`)
  - `DrawList::upload_yuv_i420(&mut self, tex: TextureId, w: u32, h: u32, y: &[u8], u: &[u8], v: &[u8])` (проверяет длины плоскостей, при несоответствии — no-op без паники)
  - `DrawList::yuv_image(&mut self, rect: Rect, tex: TextureId, uv: [f32; 4], radius: f32, alpha: f32, color_space: YuvColorSpace)`.

- [ ] **Step 1: Написать тесты в `crates/rudis-draw` и `crates/rudis-headless/tests/yuv_shader.rs`**
  - `test_palette_android_colors`: проверка `BG_PANEL == #262933` и `BTN_NEUTRAL == #383A47`.
  - `test_upload_yuv_i420_rejects_invalid_dims_or_lengths`: негативные кейсы `w == 0`, `h == 0`, короткий срез `u`/`v` → команда не добавляется, без паники.
  - `test_shader_sources_include_yuv_samplers_both_profiles`: проверка наличия `u_yuv_u`/`u_yuv_v` в GLES 300 es и Desktop 330 core.
  - `test_headless_yuv_bt601_and_bt709_colors`: рендер через `HeadlessRenderer` (Mesa GLES 3.0) синтетических I420-кадров (чистый красный, зелёный, синий, белый, чёрный) в BT.601 limited и BT.709 limited; сверка `read_rgba` с допуском `±4/255`.
  - `test_headless_yuv_mirror_and_odd_dimensions`: левый/правый контрастный кадр `17×13` с `uv = [1.0, 0.0, 0.0, 1.0]` (`mirror = true`) меняет левую и правую половины местами.
  - `test_headless_yuv_free_and_reupload_same_id`: `free_texture(id)` + повторный `upload_yuv_i420(id, ...)` нового размера без GL-ошибок.

- [ ] **Step 2: Проверить красный прогон тестов**
  - Run: `LIBGL_ALWAYS_SOFTWARE=1 flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-draw -p rudis-gl -p rudis-headless --test yuv_shader`

- [ ] **Step 3: Реализовать `rudis-draw` и `rudis-gl`**
  - В `shaders.rs`: при `kind == 5.0` читать `y = texture(u_image, v_uv).r`, `u = texture(u_yuv_u, v_uv).r`, `v = texture(u_yuv_v, v_uv).r`, применять точную матрицу BT.601/BT.709 (limited `[16..235]/[16..240]` или full `[0..255]`) по `v_kind_dir.y`, clamp `[0, 1]`, скругление по `v_radii.x` и premultiplied alpha.
  - В `rudis-gl/src/lib.rs`: хранить `yuv_textures: HashMap<TextureId, (glow::Texture, glow::Texture, glow::Texture)>`; при батчинге `QuadKind::YuvI420` привязывать 3 R8-текстуры на `TEXTURE1`, `TEXTURE2`, `TEXTURE3` и сбрасывать `GL_UNPACK_ALIGNMENT` обратно в `4` после загрузки (или всегда выставлять явно).

- [ ] **Step 4: Запустить тесты и убедиться в зелёном проходе**
  - Run: `LIBGL_ALWAYS_SOFTWARE=1 flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-draw -p rudis-gl -p rudis-headless --test yuv_shader`

- [ ] **Step 5: Commit**
  - `git add crates/rudis-draw crates/rudis-gl crates/rudis-headless/tests/yuv_shader.rs && git commit -m "feat(gl): add direct YUV/I420 GPU shader and mobile palette colors"`

---

### Task 3: `rudis-core` — `Arc<AppStateSnapshot>`, `CoreRuntimeConfig::for_android`, `UiVideoFrame` (`mirror`+`yuv_i420`), `SecretStoreError::Corrupted` и `SelectDevices` камеры

**Объём:** результатов 3 · тестов 6 · вход ~42k · дифф ~450 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high — high: task review concurrency CoreRuntime contracts`
**Снимки:** нет
**Зависит от:** Task 2

**Files:**
- Modify: `crates/rudis-core/src/traits.rs` (см. карту `rudis-core-map.md`, F10–F12: `SecretStoreError::Corrupted(String)`, `YuvI420Frame`, `UiVideoFrame` + `mirror` + `yuv_i420`, `StateStorage::{resolve_path, exists_file}` default-методы)
- Modify: `crates/rudis-core/src/ui_contract.rs` (см. карту `rudis-core-map.md`, F14–F15: `MemoryTrimLevel`, `CoreCommand::{SetAppForeground, NetworkChanged, UploadAttachmentFromPath, TrimMemory, ClearMediaCache}`, `AppStateSnapshot::{active_audio_output, media_cache_bytes}`, `OutboxStatus::Failed { error: String, retryable: bool }`)
- Modify: `crates/rudis-core/src/runtime.rs` (см. карту `rudis-core-map.md`, F1–F2, F5: `CoreRuntimeConfig` с лимитами RAM-кэшей и `max_decoded_image_dim` + `for_android`, `watch::channel<Arc<AppStateSnapshot>>`, `subscribe_snapshots`, `snapshot`, `snapshot_if_changed`, однократное стартовое чтение секрета в `with_config`, `SelectDevices` для активной камеры, `AudioOutputSwitched` → `active_audio_output`)
- Modify: `crates/rudis-rtc/src/video.rs` (заполнить `mirror: false, yuv_i420: None` в `UiVideoFrame` на строке 468–474)
- Modify: `crates/rudis-server/tests/e2e_core_server.rs` (обновить вызов `subscribe_snapshots` на строке 304 под `Arc<AppStateSnapshot>`)
- Modify: `crates/rudis-server/tests/e2e_rtc_call.rs` (обновить вызов `subscribe_snapshots` на строке 438 под `Arc<AppStateSnapshot>`)

**Interfaces:**
- Consumes: `rudis_draw::YuvColorSpace` (или собственный `rudis_core::traits::VideoColorSpace` — без зависимости `rudis-core` от `rudis-draw`! Использовать `rudis_core::traits::VideoColorSpace { Bt601Limited, Bt709Limited, Bt601Full, Bt709Full }`).
- Produces:
  - `YuvI420Frame { pub width: u32, pub height: u32, pub y: Arc<[u8]>, pub u: Arc<[u8]>, pub v: Arc<[u8]>, pub color_space: VideoColorSpace }`
  - `UiVideoFrame { pub slot: VideoSlot, pub version: u64, pub width: u32, pub height: u32, pub premul_rgba: Arc<[u8]>, pub yuv_i420: Option<Arc<YuvI420Frame>>, pub mirror: bool }`
  - `CoreRuntimeConfig::for_android(device_label: String, default_server_url: Option<String>, os_version: String) -> Self` (лимиты: `decoded_images = 16 MiB`, `gif_compact = 16 MiB`, `gif_animated = 16 MiB`, `avatar_images = 8 MiB`, `max_decoded_image_dim = Some(1600)`, `target_platform = "android-aarch64"`, `NoopUpdateInstaller`)
  - `CoreRuntime::subscribe_snapshots(&self) -> watch::Receiver<Arc<AppStateSnapshot>>`, `snapshot_if_changed(&self, last_rev: &mut u64) -> Option<Arc<AppStateSnapshot>>`
  - `SecretStoreError::Corrupted(String)`
  - `StateStorage::resolve_path(&self, _rel_path: &str) -> Option<PathBuf> { None }`, `StateStorage::exists_file(&self, rel_path: &str) -> bool`.

- [ ] **Step 1: Написать unit-тесты в `crates/rudis-core/src/runtime.rs`**
  - `test_snapshot_if_changed_skips_same_revision`: проверяет `None` при совпадении `revision` и `Some(Arc)` при росте `revision` без глубокого клонирования.
  - `test_corrupted_secret_store_read_once_shows_warning_on_auth`: `SecretStore` возвращает `Err(SecretStoreError::Corrupted(...))` на 1-м вызове и `Ok(None)` на последующих; проверить, что чтение было ровно 1 раз и `secret_store_warning` присутствует на `AuthPhase::LoggedOut`.
  - `test_select_devices_switches_active_camera_and_rolls_back_on_error`: при активном звонке с `camera_on == true` `SelectDevices { camera: Some("back") }` вызывает `media.set_camera_enabled(true, Some("back"))`; при ошибке откатывает `selected_camera` и ставит `status_banner`.
  - `test_audio_output_switched_event_updates_snapshot`: `MediaEvent::AudioOutputSwitched(Some("bluetooth"))` отражается в `snapshot.active_audio_output`.
  - `test_for_android_config_limits`: проверяет все 4 лимита кэшей (16/16/16/8 MiB), `max_decoded_image_dim == Some(1600)` и `target_platform == "android-aarch64"`.
  - `test_state_storage_default_exists_and_resolve_path`: проверка default-реализаций на `MemoryStateStorage`.

- [ ] **Step 2: Проверить красный прогон**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-core --lib`

- [ ] **Step 3: Внести изменения в `traits.rs`, `ui_contract.rs`, `runtime.rs`, `rudis-rtc/src/video.rs`, `rudis-server/tests/`**
  - Однократное чтение секрета: `CoreRuntime::with_config` вызывает `AppState::load_stored_session_result(&*secret_store)` ровно один раз и передаёт `Result<Option<StoredSession>, SecretStoreError>` в `CoreWorker` (убрать повторные вызовы в `restore_stored_session` и `run_startup_sequence`).
  - Негативный кейс: `SelectDevices` при `camera_on == false` или вне звонка обновляет `settings.selected_camera`, но не включает камеру в `MediaEngine`.

- [ ] **Step 4: Запустить узкие тесты и компиляцию затронутых крейтов**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-core -p rudis-rtc && flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo check -p rudis-server --tests`

- [ ] **Step 5: Commit**
  - `git add crates/rudis-core crates/rudis-rtc/src/video.rs crates/rudis-server/tests/e2e_core_server.rs crates/rudis-server/tests/e2e_rtc_call.rs && git commit -m "feat(core): add Android config, Arc snapshots, mirror/YUV video frame, and camera switching"`

---

### Task 4: `rudis-core` — suspend фона (`is_suspended`), `WsSyncHandle::abort()`, `OutboxEntry.retryable` + асинхронный дренаж, `telemetry`/`diagnostics`

**Объём:** результатов 3 · тестов 7 · вход ~44k · дифф ~480 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high — high: task review concurrency CoreWorker suspend`
**Снимки:** нет
**Зависит от:** Task 3

**Files:**
- Modify: `crates/rudis-core/src/ws_sync.rs` (см. `rudis-core-map.md`, F18: хранить `JoinHandle<()>` внутри `WsSyncHandle`, добавить `pub fn abort(&self)`)
- Modify: `crates/rudis-core/src/runtime.rs` (см. `rudis-core-map.md`, F3–F4: `app_in_background`, `is_suspended()`, сброс всех 7 дедлайнов, запрет перепланирования телеметрии в suspend, `SetAppForeground`, `NetworkChanged`, авто-suspend при завершении звонка в фоне, асинхронный FIFO-дренаж `retryable` outbox с `in_flight` guard и `session_epoch`)
- Modify: `crates/rudis-core/src/runtime_update.rs` (см. `rudis-core-map.md`, F7: учёт `is_suspended()` и `cancel_background_startup_checks()`)
- Modify: `crates/rudis-core/src/telemetry.rs` (см. `rudis-core-map.md`, F17: ветка `target_os = "android" => "and_"` в `platform_screen_code!`)
- Modify: `crates/rudis-core/src/diagnostics.rs` (см. `rudis-core-map.md`, F17: `set_os_version_override(version: String)` для передачи `Android 15 (API 35)`)
- Create: `crates/rudis-core/tests/android_lifecycle.rs` (локальный in-process `axum` HTTP/WS harness + реальный `CoreRuntime`, без Postgres)

**Interfaces:**
- Consumes: `CoreCommand::{SetAppForeground, NetworkChanged}`, `OutboxStatus::Failed { error, retryable }` (Task 3).
- Produces:
  - `WsSyncHandle::abort(&self)` (мгновенно прерывает in-flight `create_ws_ticket` / `connect_async` / `handle_hello_ack`)
  - `diagnostics::set_os_version_override(version: String)`
  - Детерминированное поведение `CoreWorker::is_suspended()` и асинхронного outbox-дренажа.

- [ ] **Step 1: Написать интеграционные тесты в `crates/rudis-core/tests/android_lifecycle.rs` (in-process `axum` HTTP/WS)**
  - `test_suspend_aborts_ws_and_clears_all_seven_deadlines`: после `SetAppForeground(false)` вне звонка WS обрывается, `ws_state == Disconnected`, ни один из 7 таймеров не будит `CoreWorker` (и `telemetry_flush_deadline` не перепланируется).
  - `test_suspend_deferred_during_call_then_auto_suspends_on_leave`: при активном звонке `SetAppForeground(false)` НЕ рвёт WS; после `LeaveCall` / `CallEnded` в фоне WS и таймеры автоматически останавливаются.
  - `test_network_changed_noop_when_suspended_or_logged_out`: негативный кейс — `NetworkChanged { force_reconnect: true }` при `is_suspended()` и на экране `Auth` не создаёт WS-подключений.
  - `test_foreground_resume_and_network_changed_catchup`: при `SetAppForeground(true)` (только при `Authenticated`) и `NetworkChanged` выполняется реконнект со сбросом backoff и catch-up пропущенных сообщений по курсору.
  - `test_outbox_async_fifo_drain_retryable_only_with_session_epoch`: 5xx/сетевая ошибка помечается `retryable = true` и дренируется в FIFO при `WS Connected` / `SetAppForeground(true)` без блокировки `CoreWorker`; 4xx помечается `retryable = false` и не повторяется; смена `session_epoch` (`Logout`) отбрасывает in-flight результат.
  - `test_platform_screen_code_and_os_version_override`: проверка `set_os_version_override("Android 15 (API 35)")`.
  - `test_set_foreground_true_on_auth_screen_does_not_spawn_ws`: негативный кейс на `AuthPhase::LoggedOut`.

- [ ] **Step 2: Проверить красный прогон**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-core --test android_lifecycle`

- [ ] **Step 3: Реализовать suspend, `WsSyncHandle::abort()`, outbox-дренаж, `telemetry`/`diagnostics`**
  - При переходе в `is_suspended() == true` предварительно сбрасывать накопленную телеметрию на диск (один раз, без повторного перепланирования) и сбрасывать все 7 дедлайнов `runtime.rs:689-701`.

- [ ] **Step 4: Запустить тесты**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-core --test android_lifecycle && flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-core --lib`

- [ ] **Step 5: Commit**
  - `git add crates/rudis-core && git commit -m "feat(core): add background suspend, WS abort, and async retryable outbox drain"`

---

### Task 5: `rudis-core` — потоковые вложения, даунскейл фото ≤1600 px, `TrimMemory`, `ClearMediaCache` и быстрый `Logout` (3 с)

**Объём:** результатов 3 · тестов 7 · вход ~42k · дифф ~520 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high — high: task review concurrency streaming attachments logout`
**Снимки:** нет
**Зависит от:** Task 4

**Files:**
- Modify: `crates/rudis-core/Cargo.toml` (добавить `tokio-util = { workspace = true }` для `ReaderStream`)
- Modify: `crates/rudis-core/src/http_client.rs` (см. `rudis-core-map.md`, F19: добавить `upload_attachment_from_path` через `tokio::fs::File` + `ReaderStream` + `Part::stream_with_length` с переоткрытием на 401-ретрае; добавить `download_attachment_to_writer` / потоковую запись в файл без `Vec<u8>`)
- Modify: `crates/rudis-core/src/store.rs` (см. `rudis-core-map.md`, F8–F9, F16: настраиваемые лимиты `DecodedImageLru` / `AvatarImageCache` / `gif_previews`, `decode_image_background` с `max_decoded_image_dim: Option<u32>`, fallback первого кадра GIF / `AttachmentLoadState::Failed`, `AttachmentCache::clear` + `total_bytes()`, `AttachmentCache::has_cached`, `TrimMemory` очистка)
- Modify: `crates/rudis-core/src/runtime.rs` (см. `rudis-core-map.md`, F5–F6: фоновые `tokio::spawn` для `UploadAttachmentFromPath` и `DownloadAttachment` с `session_epoch`, `ClearMediaCache` через `spawn_blocking` + `media_cache_bytes`, `TrimMemory`, `Logout` с `tokio::time::timeout(3s)` на `http.leave_call` и весь `http.logout()` + `spawn_blocking` для `AttachmentCache::clear()`)
- Create: `crates/rudis-core/tests/android_streaming_cache.rs` (in-process `axum` harness)

**Interfaces:**
- Consumes: `CoreCommand::{UploadAttachmentFromPath, TrimMemory, ClearMediaCache}`, `StateStorage::{resolve_path, exists_file}` (Task 3).
- Produces:
  - `CoreCommand::UploadAttachmentFromPath { chat_id: Uuid, path: PathBuf, filename: String, mime_type: String, mode: AttachmentUploadMode, delete_source: bool }`
  - Потоковый `DownloadAttachment` без чтения байт в `Vec<u8>` на cache-hit (`save_path: None`)
  - Детерминированное поведение `max_decoded_image_dim`, `TrimMemory`, `ClearMediaCache`, `Logout` (≤ 3 с).

- [ ] **Step 1: Написать тесты в `crates/rudis-core/tests/android_streaming_cache.rs`**
  - `test_upload_attachment_from_path_streams_and_retries_401`: файл с диска загружается потоком, на 1-й попытке сервер отдаёт 401 → refresh → переоткрытие файла и успешный 200; при `delete_source = true` файл удаляется, при `delete_source = false` остаётся на месте.
  - `test_upload_from_path_missing_or_oversized_fails_cleanly`: негативный кейс — несуществующий путь и ошибка 413 не блокируют `CoreWorker` и не паникуют.
  - `test_download_attachment_streams_and_cache_hit_skips_memory_read`: повторный `DownloadAttachment { save_path: None }` на cache-hit возвращает `Ready { local_path: Some(...) }` без повторного HTTP и без чтения `read_file` в `Vec<u8>`.
  - `test_decode_image_downscales_over_1600px_and_gif_fallback`: PNG `4000×3000` даунскейлится до ≤ 1600 px по длинной стороне и помещается в 16 MiB `DecodedImageLru`, при этом на диске в `AttachmentCache` лежит оригинал; слишком большой многокадровый GIF откатывается на 1-й кадр или `AttachmentLoadState::Failed` (никогда не «пустой `Ready`»).
  - `test_trim_memory_moderate_and_critical_preserves_pinned`: `Moderate` и `Critical` освобождают незакреплённые записи, оставляя `pinned_image_ids` и `pinned_avatar_ids`.
  - `test_clear_media_cache_updates_bytes_counter`: `ClearMediaCache` очищает дисковый кэш в `spawn_blocking` и обнуляет `snapshot.media_cache_bytes`.
  - `test_logout_during_call_with_hanging_server_completes_within_4s`: `axum` держит `/calls/leave` и `/auth/logout` 15 с; `Logout` завершается за < 4 с (таймауты по 3 с), очищает локальную сессию и кэш.

- [ ] **Step 2: Проверить красный прогон**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-core --test android_streaming_cache`

- [ ] **Step 3: Реализовать потоковые вложения, даунскейл, `TrimMemory`, `ClearMediaCache` и таймауты `Logout`**
  - При `delete_source = true` удалять файл и при успехе, и при ошибке/отмене по `session_epoch`.

- [ ] **Step 4: Запустить тесты**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-core --test android_streaming_cache`

- [ ] **Step 5: Commit**
  - `git add crates/rudis-core && git commit -m "feat(core): add streaming attachments, image downscale, TrimMemory, and bounded Logout"`

---

### Task 6: `rudis-text` (отключение `NotoColorEmoji.ttf` на Android) и `rudis-ui` (`reset_gpu` + `mirror`/`YuvI420` в `VideoTexturePool`)

**Объём:** результатов 2 · тестов 5 · вход ~22k · дифф ~220 строк
**Агенты:** implementer `ds-low` · reviewer `ds-low`
**Снимки:** нет
**Зависит от:** Task 2, Task 3

**Files:**
- Modify: `crates/rudis-text/src/text/emoji_raster.rs` (см. карту `rudis-media-ui-map.md`, п. 10: явно `#[cfg(target_os = "android")]` → пустой `Vec::new()` в `system_emoji_candidates()`, убедиться что `BitmapEmojiRaster::bundled_only()` не трогает `/system/fonts/NotoColorEmoji.ttf`)
- Modify: `crates/rudis-ui/src/avatar_cache.rs` (см. `rudis-media-ui-map.md`, п. 13: добавить `pub fn reset_gpu(&mut self)` — очищает `textures` и `pending_frees`, не трогая `requested` и `pending_commands`)
- Modify: `crates/rudis-ui/src/call_panel_overlay.rs` (см. `rudis-media-ui-map.md`, п. 12: добавить `pub fn reset_gpu(&mut self)` в `VideoTexturePool`; поддержать в `bind_frame` / `render_participant_tile` загрузку `frame.yuv_i420` через `DrawList::upload_yuv_i420` + `DrawList::yuv_image` и инверсию `[u0, u1] → [u1, u0]` при `frame.mirror == true`)

**Interfaces:**
- Consumes: `UiVideoFrame { mirror, yuv_i420 }` (Task 3), `DrawList::{upload_yuv_i420, yuv_image}` (Task 2).
- Produces:
  - `AvatarTextureCache::reset_gpu(&mut self)`
  - `VideoTexturePool::reset_gpu(&mut self)`
  - `VideoTexturePool::draw_frame(&mut self, list: &mut DrawList, rect: Rect, frame: &UiVideoFrame, uv: [f32; 4], radius: f32, alpha: f32)` (единый хелпер для десктопа и `mobile/`, поддерживающий и RGBA, и I420, и `frame.mirror`).

- [ ] **Step 1: Написать unit-тесты в `avatar_cache.rs`, `call_panel_overlay.rs`, `emoji_raster.rs`**
  - `test_avatar_cache_reset_gpu_clears_textures_and_pending_frees_keeps_requested`.
  - `test_video_pool_reset_gpu_forces_reupload_on_same_version`: после `reset_gpu()` тот же `UiVideoFrame` с неизменным `version` снова эмитит `UploadTexture` / `UploadYuvI420`.
  - `test_video_pool_draw_frame_yuv_and_mirror`: при `frame.yuv_i420.is_some()` эмитит `UploadYuvI420` + `QuadKind::YuvI420`, а при `frame.mirror == true` меняет `u0` и `u1` местами.
  - `test_video_pool_draw_frame_rgba_fallback`: при `yuv_i420 == None` работает существующий RGBA-путь.
  - `test_bundled_only_emoji_raster_skips_system_candidates`.

- [ ] **Step 2: Проверить красный прогон**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-text -p rudis-ui --lib`

- [ ] **Step 3: Реализовать правки в `emoji_raster.rs`, `avatar_cache.rs`, `call_panel_overlay.rs`**

- [ ] **Step 4: Запустить тесты**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-text -p rudis-ui --lib`

- [ ] **Step 5: Commit**
  - `git add crates/rudis-text crates/rudis-ui && git commit -m "feat(ui): add reset_gpu and YUV/mirror video rendering support"`

---

## Группа B — Мобильный UI (`crates/rudis-ui/src/mobile/`, 120 FPS движок из `rlaude` + 6 экранов O1)

### Task 7: Каркас `crates/rudis-ui/src/mobile/` — перенос жестов/инерции, виртуализации `Window<I>`, стека экранов и layer-scoped `ime.rs` из `rlaude`

**Объём:** результатов 3 · тестов 7 · вход ~38k · дифф ~850 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high — high: task review mobile core engine interfaces`
**Снимки:** нет
**Зависит от:** Task 3, Task 6

**Files:**
- Create: `crates/rudis-ui/src/mobile/gesture.rs` (перенос и адаптация `/home/reyan/projects/rlaude/crates/app-ui/src/touch.rs` + `scroll.rs`: `VelocityTracker` 32 сэмпла / 100 мс / пауза 40 мс, `OverScroller` 100-точечный сплайн `SCROLL_FRICTION = 0.015`, `INFLEXION = 0.35`, pinch-to-zoom, long-press, sheet drag)
- Create: `crates/rudis-ui/src/mobile/window.rs` (перенос `/home/reyan/projects/rlaude/crates/app-ui/src/window.rs`: виртуализированная лента `Window<I>` в окне `[y0 - 2*vh, y1 + 2*vh]` + `pin = vh`, сохранение `height_px: u32`)
- Create: `crates/rudis-ui/src/mobile/stack.rs` (`ScreenId`: `Auth`, `Chats`, `Chat(Uuid)`, `Call`, `Settings`, `MediaViewer`; оверлеи `Scrim`, `BottomSheet` с мёртвой зоной 400 мс, `ContextMenu`, `Toast`; обработка `Back`)
- Create: `crates/rudis-ui/src/mobile/ime.rs` (`ImeFieldSpec`, `ImeLayer`, layer-scoped владение `EditText`, стабильный набор `Auth` с `AutofillHint`, фиксация `last_ime_height_px` 320 dp, подъём пикера над IME при фокусе его поля поиска)
- Create: `crates/rudis-ui/src/mobile/mod.rs` (`MobileUi`, `MobileOutput`, `MobileOrientation { Portrait, LandscapeAllowed }`, `ShellEffect`, `MobileInsets`, единый `on_gpu_lost(&mut self, text: &mut TextSystem)`, диспетчер с заглушками экранов для Tasks 8–10)
- Modify: `crates/rudis-ui/src/lib.rs` (добавить `pub mod mobile;`)

**Interfaces:**
- Consumes: `Arc<AppStateSnapshot>`, `CoreCommand`, `AvatarTextureCache`, `VideoTexturePool`, `TextSystem`, `DrawList`.
- Produces:
  - `MobileUi::new() -> Self`
  - `MobileUi::frame(&mut self, ctx: &mut MobileFrameCtx) -> MobileOutput` (возвращает `commands: Vec<CoreCommand>`, `shell_effects: Vec<ShellEffect>`, `ime_fields: Vec<ImeFieldSpec>`, `next_frame_ms: Option<u32>` — `None` в покое = 0 FPS, `Some(33)` для спиннеров, `Some(0)` при fling/видео, `orientation: MobileOrientation`)
  - `MobileUi::on_touch(&mut self, event: TouchInput)`
  - `MobileUi::on_insets(&mut self, insets: MobileInsets)`
  - `MobileUi::on_ime_text(&mut self, field_id: u32, text: String, action_submit: bool)`
  - `MobileUi::on_back(&mut self) -> bool` (false = свернуть/выйти из Activity)
  - `MobileUi::on_gpu_lost(&mut self, text: &mut TextSystem)`.

- [ ] **Step 1: Написать unit-тесты в `gesture.rs`, `window.rs`, `stack.rs`, `ime.rs`**
  - `test_velocity_tracker_zeroes_after_40ms_pause` и `test_overscroller_monotonic_deceleration_integer_px`.
  - `test_pinch_zoom_clamps_scale_and_pan`.
  - `test_window_evicts_outside_2vh_and_preserves_heights`.
  - `test_bottom_sheet_400ms_deadzone_blocks_accidental_dismiss_and_back_pops_overlay_first`.
  - `test_ime_layer_scoped_hides_chat_composer_when_sheet_or_viewer_on_top`.
  - `test_ime_auth_exposes_stable_autofill_fields_and_picker_search_rises_above_ime`.
  - `test_mobile_ui_idle_returns_zero_fps_redraw_none`: в покое без анимаций `next_frame_ms == None`.

- [ ] **Step 2: Проверить красный прогон**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui --lib mobile`

- [ ] **Step 3: Реализовать `mobile/{gesture,window,stack,ime,mod}.rs` и подключить в `lib.rs`**
  - Вся математика скролла и координат округлена в целые пиксели; `WORK_BUDGET_NS = 2_000_000` на раскладку окна ленты.

- [ ] **Step 4: Запустить тесты**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui --lib mobile`

- [ ] **Step 5: Commit**
  - `git add crates/rudis-ui/src/mobile crates/rudis-ui/src/lib.rs && git commit -m "feat(ui): add mobile 120fps gesture/scroll/window/stack/IME engine"`

---

### Task 8: Мобильные экраны `Auth` и `Chats` (O1) + шторка «Новое ЛС / Новая группа»

**Объём:** результатов 3 · тестов 6 · вход ~32k · дифф ~780 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** `auth_default`, `auth_corrupted_mandatory`, `chats_o1_call_active`, `new_group_sheet`
**Зависит от:** Task 7

**Files:**
- Create: `crates/rudis-ui/src/mobile/auth.rs`
- Create: `crates/rudis-ui/src/mobile/chats.rs` (включая шторку «Новое ЛС / Новая группа»)
- Modify: `crates/rudis-ui/src/mobile/mod.rs` (подключить `auth` и `chats` вместо заглушек)

**Interfaces:**
- Consumes: `MobileUi`, `NavStack`, `ImeFieldSpec`, `active_group_banner_summary`, `draw_user_avatar`, `rudis_draw::palette` (`BG_PANEL`, `BTN_NEUTRAL`), `docs/superpowers/specs/assets/stage3-android/01-auth.png`, `02-chats.png`.
- Produces: готовые экраны `Auth` и `Chats` (O1, без нижней панели вкладок) + шторка «Новое ЛС / Новая группа».

- [ ] **Step 1: Написать тесты в `mobile/auth.rs` и `mobile/chats.rs`**
  - `test_auth_invite_field_hidden_on_login_and_when_not_required`.
  - `test_auth_renders_corrupted_secret_and_mandatory_update_banners`.
  - `test_chats_o1_has_no_bottom_tab_bar_and_avatar_opens_settings`.
  - `test_chats_active_call_green_banner_and_group_tree_caps_at_6_plus_n`.
  - `test_chats_dm_incoming_call_accept_button_emits_shell_preflight_effect`.
  - `test_new_group_sheet_owns_ime_fields_and_creates_group`.

- [ ] **Step 2: Проверить красный прогон**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui --lib mobile`

- [ ] **Step 3: Реализовать `auth.rs` и `chats.rs` строго по O1-макетам (`01-auth.png`, `02-chats.png`)**
  - Все действия запуска/принятия звонка («Войти», «Принять») эмитят `ShellEffect::RequestCallJoin { .. }` для pre-flight проверки разрешений `RECORD_AUDIO`/`CAMERA` до отправки `CoreCommand`.

- [ ] **Step 4: Запустить тесты**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui --lib mobile`

- [ ] **Step 5: Commit**
  - `git add crates/rudis-ui/src/mobile && git commit -m "feat(ui): implement mobile Auth and Chats (O1) screens"`

---

### Task 9: Мобильный экран `Chat`, пикер `Гифки | Стикеры | Эмодзи`, `MediaViewer` и шторка «Участники / Поиск»

**Объём:** результатов 3 · тестов 7 · вход ~36k · дифф ~900 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** `chat_feed_composer`, `picker_gifs_stickers_emoji`, `media_viewer_zoom`, `chat_search_sheet`
**Зависит от:** Task 7

**Files:**
- Create: `crates/rudis-ui/src/mobile/chat.rs` (лента сообщений в `Window<I>`, composer, reply bar, «↓ Вниз», typing, шторка «Участники и поиск по чату»)
- Create: `crates/rudis-ui/src/mobile/picker.rs` (вкладки `Гифки | Стикеры | Эмодзи`, дебаунс поиска 300 мс, `Powered by KLIPY`, режим «Реакция»)
- Create: `crates/rudis-ui/src/mobile/media_viewer.rs` (просмотр фото/GIF с pinch-to-zoom, свайп вниз / `×`, «Сохранить в Загрузки»)
- Modify: `crates/rudis-ui/src/mobile/mod.rs` (подключить `chat`, `picker`, `media_viewer`)

**Interfaces:**
- Consumes: `Window<I>`, `parse_message_blocks`, `is_message_grouped`, `EMOJI_CATALOG`, `docs/superpowers/specs/assets/stage3-android/03-chat.png`, `04-picker.png`.
- Produces: экраны `Chat`, `GifEmojiPicker`, `MediaViewer`, шторка «Участники / Поиск по чату».

- [ ] **Step 1: Написать тесты в `chat.rs`, `picker.rs`, `media_viewer.rs`**
  - `test_chat_single_left_stream_grouping_5min_and_no_read_checkmarks`.
  - `test_chat_jump_to_bottom_button_no_counter_and_reply_bar`.
  - `test_picker_gifs_has_categories_trends_favorites_and_klipy_footer`.
  - `test_picker_stickers_has_trends_and_search_without_categories_or_favorites`.
  - `test_picker_emoji_reaction_mode_shows_only_emoji_tab`.
  - `test_media_viewer_pinch_zoom_swipe_dismiss_and_save_to_downloads_effect`.
  - `test_chat_search_sheet_owns_ime_field_and_jumps_to_message_seq`.

- [ ] **Step 2: Проверить красный прогон**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui --lib mobile`

- [ ] **Step 3: Реализовать `chat.rs`, `picker.rs`, `media_viewer.rs` по макетам `03-chat.png`, `04-picker.png`**
  - Сохранять `pinned_image_ids` и `pinned_avatar_ids` видимого окна ленты для передачи в `CoreCommand::TrimMemory`.

- [ ] **Step 4: Запустить тесты**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui --lib mobile`

- [ ] **Step 5: Commit**
  - `git add crates/rudis-ui/src/mobile && git commit -m "feat(ui): implement mobile Chat, GifEmojiPicker, and MediaViewer"`


### Task 10: Мобильные экраны `Call` (с `LIVE`, `мс`, `⋯`, `O2` landscape) и `Settings` (O1)

**Объём:** результатов 2 · тестов 6 · вход ~34k · дифф ~820 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** `call_live_grid`, `call_live_fullscreen_landscape`, `call_more_sheet`, `settings_o1`
**Зависит от:** Task 6, Task 7

**Files:**
- Create: `crates/rudis-ui/src/mobile/call.rs` (OLED `#1F2129`, шапка `↓` / чат / `● MM:SS · N мс` / аудиовыход / смена камеры, карточка `● LIVE · Экран <Имя>` + полноэкранный режим с pinch-to-zoom и `MobileOrientation::LandscapeAllowed`, сетка участников с `VideoTexturePool::draw_frame` для RGBA/I420+`mirror`, док 6 кнопок, шторка `⋯` с громкостью и разбивкой `Вы → сервер · Участник → сервер`)
- Create: `crates/rudis-ui/src/mobile/settings.rs` (O1 без нижней панели, `← Настройки`, профиль + переход гостя, `АУДИО И ВИДЕО`, `УВЕДОМЛЕНИЯ И ЧАТ`, `ПАМЯТЬ И АККАУНТ` с `media_cache_bytes` и «Очистить» / «Выйти», версия)
- Modify: `crates/rudis-ui/src/mobile/mod.rs` (подключить `call` и `settings`)

**Interfaces:**
- Consumes: `VideoTexturePool::draw_frame`, `route_ping_ms`, `format_route_breakdown_line`, `format_self_rtt_line`, `MobileOrientation`, `docs/superpowers/specs/assets/stage3-android/05-call.png`, `06-settings.png`.
- Produces: готовые экраны `Call` (включая `O2` landscape для полноэкранного `LIVE`/видео) и `Settings`.

- [ ] **Step 1: Написать тесты в `call.rs` и `settings.rs`**
  - `test_call_fullscreen_live_requests_landscape_other_screens_portrait` (`O2`).
  - `test_call_camera_toggle_emits_select_devices_front_back`.
  - `test_call_renders_route_ping_ms_without_p2p_label_and_more_sheet_breakdown`.
  - `test_call_dock_camera_button_emits_shell_preflight_permission_effect`.
  - `test_settings_o1_has_no_bottom_tab_bar_and_triggers_clear_media_cache_and_logout`.
  - `test_settings_guest_shows_upgrade_account_card`.

- [ ] **Step 2: Проверить красный прогон**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui --lib mobile`

- [ ] **Step 3: Реализовать `call.rs` и `settings.rs` по макетам `05-call.png`, `06-settings.png`**
  - В `call.rs` на полноэкранном просмотре `LIVE` или видео-участника выставлять `MobileOutput::orientation = MobileOrientation::LandscapeAllowed`, на всех остальных экранах — `Portrait`.

- [ ] **Step 4: Запустить тесты**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-ui --lib mobile`

- [ ] **Step 5: Commit**
  - `git add crates/rudis-ui/src/mobile && git commit -m "feat(ui): implement mobile Call (LIVE/landscape) and Settings (O1) screens"`

---

## Группа C — Rust Android-крейт (`crates/rudis-android`) и Kotlin/Gradle-оболочка (`android/`)

### Task 11: `crates/rudis-android` — ядро хоста (`RudisCoreHost`, `AndroidStateStorage`, `AndroidSecretStore`, `AndroidMediaEngine`, `AudioPipelineState`, JNI-протокол)

**Объём:** результатов 3 · тестов 8 · вход ~44k · дифф ~920 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high — high: task review concurrency JNI boundaries`
**Снимки:** нет
**Зависит от:** Task 1, Task 3, Task 4, Task 5

**Files:**
- Modify: `Cargo.toml` (добавить `crates/rudis-android` в `workspace.members` и `jni = "0.21"` в `workspace.dependencies`)
- Create: `crates/rudis-android/Cargo.toml` (`crate-type = ["cdylib", "rlib"]`; `jni` и `libc` только под `target_os = "android"` или `jni` общий, чистая логика компилируется на Linux для `cargo test`)
- Create: `crates/rudis-android/src/storage.rs` (`AndroidStateStorage` с атомарным temp+rename и `resolve_path`, `AndroidSecretStore` через трейт-мост с `SecretStoreError::Corrupted`)
- Create: `crates/rudis-android/src/media.rs` (`AndroidMediaEngine` с изоляцией `call_session_id: AtomicU64`, pre-join кэшем, полным автоматом `refresh_token` в `CONNECTED`/`RECONNECTING`/`DISCONNECTED`, переключением камеры `set_camera_enabled(true, dev)` при смене `"front"`/`"back"`, каноническими `DeviceId`, ping-pong видеослотами `YuvI420Frame`/RGBA с ресайклом `Arc<[u8]>`, `AudioPipelineState` поверх `rudis_denoise::FeEngineSlot` + `VoiceGate` + атомик `desired_webrtc_ns`)
- Create: `crates/rudis-android/src/protocol.rs` (парсер UTF-8 `byte[]` JNI-событий, валидация границ видео/аудио буферов `1 <= w,h <= 1920`, `frames <= 4800`, валидация UUID `participant.identity`)
- Create: `crates/rudis-android/src/lib.rs` (`RudisCoreHost` в `OnceLock`, `AndroidNotificationSink`, публичные модули)

**Interfaces:**
- Consumes: `rudis_core::{CoreRuntime, CoreRuntimeConfig, traits::*}`, `rudis_denoise::{FeEngineSlot, VoiceGate, GateMode}`.
- Produces:
  - `RudisCoreHost` (владеет `CoreRuntime`, `AndroidMediaEngine`, `AndroidStateStorage`, `AndroidSecretStore`, `AudioPipelineState`, `session_epoch: AtomicU64`)
  - `AndroidMediaEngine` (реализует `MediaEngine` + методы приёма коллбэков от Kotlin: `on_room_event`, `on_video_frame_yuv`, `on_video_frame_rgba`, `on_audio_process_frame`, `on_leave_ack`, `desired_webrtc_ns() -> bool`)
  - `protocol::parse_shell_event(bytes: &[u8]) -> Result<ShellEvent, ProtocolError>`.

- [ ] **Step 1: Написать тесты (на Linux через `rlib`, без мока `rudis-denoise`)**
  - `test_android_state_storage_atomic_write_and_resolve_path` + чтение повреждённого/отсутствующего файла.
  - `test_media_engine_drops_stale_call_session_id_across_join_leave_join`: события, видео и аудио от старого `call_session_id` отбрасываются.
  - `test_media_engine_prejoin_cache_and_camera_switch_on_active_call`: `set_camera_enabled(true, Some("back"))` при уже включённой `"front"` отправляет `switchCamera`.
  - `test_media_engine_refresh_token_state_machine`: ветки `CONNECTED` / `RECONNECTING` / `DISCONNECTED` (в т.ч. возврат `Err(OperationFailed)` при сбое реконнекта).
  - `test_media_engine_ignores_non_uuid_participant_identity_and_uses_canonical_devices`.
  - `test_audio_pipeline_non_blocking_try_lock_16khz_skip_and_5_slow_frames_fallback`: проверяет `desired_webrtc_ns` атомик и passthrough при занятом слоте.
  - `test_video_frame_yuv_buffer_validation_and_arc_recycle`: валидные I420-размеры сохраняют `YuvI420Frame` + `mirror`, при `strong_count == 1` буфер переиспользуется.
  - `test_protocol_negative_inputs`: невалидный UTF-8, битый JSON, неизвестный тип события, `w = 0`, `w = 1921`, `len != w*h*4`, `frames = 4801` → чистая ошибка без паники.

- [ ] **Step 2: Проверить красный прогон**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-android`

- [ ] **Step 3: Реализовать `crates/rudis-android` (`storage.rs`, `media.rs`, `protocol.rs`, `lib.rs`)**
  - В `Cargo.toml` убедиться, что `make check` / `make clippy` / `make test` на Linux остаются зелёными.

- [ ] **Step 4: Запустить тесты и clippy**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-android && flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo clippy -p rudis-android --all-targets -- -D clippy::all`

- [ ] **Step 5: Commit**
  - `git add Cargo.toml Cargo.lock crates/rudis-android && git commit -m "feat(android): add rudis-android host core, media engine, storage, and JNI protocol"`

---

### Task 12: `crates/rudis-android` — `egl.rs` (из `rlaude`), `UiSession`, `AndroidEmojiRaster` и `#[cfg(target_os = "android")]` JNI-точки входа

**Объём:** результатов 3 · тестов 4 · вход ~40k · дифф ~820 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high — high: task review unsafe JNI EGL lifecycle`
**Снимки:** нет
**Зависит от:** Task 6, Task 10, Task 11

**Files:**
- Create: `crates/rudis-android/src/egl.rs` (перенос `/home/reyan/projects/rlaude/crates/app-android/src/egl.rs`: `dlopen` `libEGL.so`/`libGLESv2.so`/`libandroid.so`, `gl-prewarm` с `EGL_KHR_surfaceless_context` + `EGL_WINDOW_BIT` + `eglMakeCurrent(NO_SURFACE, NO_CONTEXT)`, синхронный fallback при `EGL_BAD_MATCH`, `eglSwapInterval(1)`)
- Create: `crates/rudis-android/src/ui_session.rs` (`UiSession` с поколением `activityGen`, владеет `EglState`, `Option<GlExecutor>`, `TextSystem`, `MobileUi`, `AvatarTextureCache`, `VideoTexturePool`; `UiWaker` со слабой/атомарной привязкой к текущей `Activity`; `on_surface_destroyed` → `MobileUi::on_gpu_lost`)
- Create: `crates/rudis-android/src/emoji.rs` (`AndroidEmojiRaster`: композиция `BitmapEmojiRaster::bundled_only()` + JNI-вызов `EmojiBridge.rasterize(cluster, sizePx) -> ByteArray` с premultiplied RGBA)
- Create: `crates/rudis-android/src/jni_entry.rs` (`#[cfg(target_os = "android")]`, `#[unsafe(no_mangle)]` `JNI_OnLoad` с однократным `rustls::crypto::ring::default_provider().install_default()`, все 4 потоковых домена JNI: `nativeInitHost`, `nativePrewarm`, `nativeAttachActivity`/`nativeDetachActivity`, `nativeSurfaceCreated`/`Changed`/`Destroyed`, `nativeTouch`, `nativeFrame`, `nativeSetInsets`, `nativeEvent`, `nativeVideoFrameYuv`, `nativeVideoFrame`, `nativeAudioProcessFrame`, `nativeDesiredWebRtcNs`)
- Modify: `crates/rudis-android/src/lib.rs` (подключить `egl`, `ui_session`, `emoji`, `jni_entry`)

**Interfaces:**
- Consumes: `RudisCoreHost` (Task 11), `MobileUi` (Tasks 7–10), `BitmapEmojiRaster::bundled_only()` (Task 6).
- Produces: полный `librudis_android.so` с JNI-контрактом для `dev.rudis.app.*`.

- [ ] **Step 1: Написать тесты `UiSession` и `AndroidEmojiRaster` (компилируемые на Linux)**
  - `test_ui_session_activity_gen_drops_stale_detach_and_waker_noop_when_detached`.
  - `test_ui_session_surface_destroyed_calls_on_gpu_lost_without_gl_calls`.
  - `test_android_emoji_raster_uses_bundled_first_and_fallback_closure_on_miss`.
  - `test_android_emoji_raster_handles_empty_or_malformed_bridge_bytes_without_panic` (негативный кейс).

- [ ] **Step 2: Проверить красный прогон**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-android`

- [ ] **Step 3: Реализовать `egl.rs`, `ui_session.rs`, `emoji.rs`, `jni_entry.rs`**
  - В `nativeAudioProcessFrame` (RT аудио-поток): строго zero-alloc, zero-JNI-вызовов, `DirectByteBuffer` указатель через `get_direct_buffer_address`/`capacity`, проверка границ `frames <= 4800 && frames * 2 <= cap`.
  - В `nativeVideoFrameYuv`: чтение 3 плоскостей из `DirectByteBuffer` (или 3 `DirectByteBuffer`), копирование в ресайкленный ping-pong `Arc<[u8]>` слота + `UiWaker::wake()`.

- [ ] **Step 4: Проверить сборку и тесты на Linux И кросс-компиляцию `aarch64-linux-android`**
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-android`
  - Run: `flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 CC_aarch64_linux_android=/opt/android-sdk/ndk/28.2.13676358/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android30-clang AR_aarch64_linux_android=/opt/android-sdk/ndk/28.2.13676358/toolchains/llvm/prebuilt/linux-x86_64/bin/llvm-ar CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=/opt/android-sdk/ndk/28.2.13676358/toolchains/llvm/prebuilt/linux-x86_64/bin/aarch64-linux-android30-clang cargo check --target aarch64-linux-android -p rudis-android`
  - Expected: `PASS` на Linux + чистый `cargo check --target aarch64-linux-android`.

- [ ] **Step 5: Commit**
  - `git add crates/rudis-android && git commit -m "feat(android): add EGL prewarm, UiSession, AndroidEmojiRaster, and JNI entrypoints"`

---

### Task 13: Android Gradle-каркас, `AndroidManifest.xml`, `proguard-rules.pro` и скрипт сборки `android/build.sh`

**Объём:** результатов 2 · тестов 2 · вход ~24k · дифф ~420 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** нет
**Зависит от:** Task 12

**Files:**
- Create: `android/settings.gradle.kts`, `android/build.gradle.kts`, `android/app/build.gradle.kts` (`compileSdk = 35`, `minSdk = 30`, `targetSdk = 35`, `abiFilters += "arm64-v8a"`, `packaging { jniLibs { useLegacyPackaging = false } }`, `isMinifyEnabled = true`, `isShrinkResources = true`, зависимость `io.livekit:livekit-android:2.32.0`, `org.jetbrains.kotlinx:kotlinx-coroutines-android`, копирование `Inter-Regular.otf` в `assets/fonts/`)
- Create: `android/app/proguard-rules.pro` (`-keep` для всех классов/методов `dev.rudis.app.*` с JNI-вызовами и `livekit.org.webrtc.**` / `io.livekit.android.**`)
- Create: `android/app/src/main/AndroidManifest.xml` (`allowBackup="false"`, `dataExtractionRules` в `res/xml/data_extraction_rules.xml`, `extractNativeLibs="false"`, разрешения из §3.2, `MainActivity` с `configChanges="orientation|screenSize|screenLayout|smallestScreenSize|keyboardHidden"`, `CallForegroundService` с `foregroundServiceType="microphone|camera"` и `stopWithTask="false"`, `FilesProvider`)
- Create: `android/build.sh` (единый скрипт сборки `librudis_android.so` с `-C link-arg=-Wl,-z,max-page-size=16384`, копирование в `jniLibs/arm64-v8a/`, `./gradlew :app:assembleRelease`, вывод размеров APK/`.so`, обязательная авто-проверка `readelf -l` `p_align == 0x4000` для всех `.so` внутри APK и `zipalign -c -P 16 -v 4`, self-check `--check-env`)

**Interfaces:**
- Consumes: `crates/rudis-android` (`librudis_android.so`), `crates/rudis-text/assets/fonts/Inter-Regular.otf`.
- Produces: рабочий Gradle-проект и скрипт `android/build.sh` с автоматической проверкой 16 KB alignment.

- [ ] **Step 1: Создать Gradle-файлы, `proguard-rules.pro`, `AndroidManifest.xml`, `data_extraction_rules.xml` и `android/build.sh`**
  - В `android/build.sh` предусмотреть переиспользование `flock /tmp/rudis-cargo-build.lock` (уважать `RUDIS_CARGO_LOCKED=1`), автопоиск `$ANDROID_HOME`/`$ANDROID_SDK_ROOT` и NDK `28.2.13676358` (или новейшего в `$SDK/ndk/`), а также флаг `--rust-only` для быстрой итерации.

- [ ] **Step 2: Проверить синтаксис и сборку `librudis_android.so` с 16 KB page size**
  - Run: `bash -n android/build.sh && ./android/build.sh --rust-only`
  - Expected: `librudis_android.so` собран, `readelf -l android/app/src/main/jniLibs/arm64-v8a/librudis_android.so` показывает `LOAD` с `Align 0x4000`.

- [ ] **Step 3: Commit**
  - `git add android && git commit -m "build(android): add Gradle project, manifest, R8 rules, and build.sh with 16KB checks"`

---

### Task 14: Kotlin-оболочка UI/IME/Keystore (`RudisApp`, `MainActivity`, `Fields`, `KeystoreBridge`, `SystemFontsBridge`, `EmojiBridge`)

**Объём:** результатов 3 · тестов 3 · вход ~42k · дифф ~900 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high — high: task review security Keystore permissions lifecycle`
**Снимки:** нет
**Зависит от:** Task 12, Task 13

**Files:**
- Create: `android/app/src/main/java/dev/rudis/app/RudisApp.kt` (`Application`-scope: `System.loadLibrary("rudis_android")`, `nativeInitHost(filesDir, cacheDir, osVersion)`, владение `NetworkCallback` со снятием при `is_suspended()` и игнором первичного `onAvailable`, без ссылок на `Activity`)
- Create: `android/app/src/main/java/dev/rudis/app/MainActivity.kt` (перенос логики `rlaude/android/java/dev/rlaude/app/MainActivity.java`: чистая `android.app.Activity`, `SurfaceView` `RGBX_8888`, `setDecorFitsSystemWindows(false)`, `WindowInsetsAnimation.Callback`, `Choreographer` 0/30/120 FPS с дедупликацией `framePosted`, `MotionEvent` с `getHistorySize()` и наносекундами, `OnBackInvokedCallback` API 33+ / `onBackPressed` API 30–32, `!isChangingConfigurations` в `onStop`, `onTrimMemory`, pre-flight gate `RECORD_AUDIO`/`CAMERA`/`BLUETOOTH_CONNECT`/`POST_NOTIFICATIONS`, переключение `requestedOrientation` по `MobileOrientation` для `O2`)
- Create: `android/app/src/main/java/dev/rudis/app/Fields.kt` (перенос `rlaude/Fields.java`: пул `EditText` поверх `SurfaceView`, шрифт `Inter-Regular.otf`, layer-scoped синхронизация, `AUTOFILL_HINT_USERNAME`/`PASSWORD` на `Auth`, защита IME composing / Backspace, автовысота `44..144 dp`)
- Create: `android/app/src/main/java/dev/rudis/app/KeystoreBridge.kt` (перенос `rlaude/KeystoreKey.java`: AES-256-GCM в `AndroidKeyStore`, приватный файл `0600`, удаление файла И alias `keyStore.deleteEntry(alias)` при `AEADBadTagException`/`KeyPermanentlyInvalidatedException` → код ошибки `Corrupted`)
- Create: `android/app/src/main/java/dev/rudis/app/SystemFontsBridge.kt` (перенос `rlaude/SystemFontsBridge.java`, фильтр тяжёлых `.ttc` > 15 МБ)
- Create: `android/app/src/main/java/dev/rudis/app/EmojiBridge.kt` (перенос `rlaude/EmojiBridge.java`: `Canvas`/`Paint` → premultiplied RGBA `ByteArray`)

**Interfaces:**
- Consumes: JNI entrypoints из Task 12 (`nativeInitHost`, `nativePrewarm`, `nativeAttachActivity`, `nativeFrame`, `nativeTouch`, `nativeSetInsets`, `nativeEvent`).
- Produces: базовое Android-приложение с UI, IME, Keystore, системными шрифтами, эмодзи и `O2` landscape.

- [ ] **Step 1: Реализовать 6 Kotlin-файлов в `android/app/src/main/java/dev/rudis/app/`**
  - Для вызовов, относящихся к `PickersBridge` / `MediaBridge` / `LiveKitBridge` (Tasks 15–16), объявить чистые интерфейсы-делегаты в `RudisApp`, которые подключат Tasks 15 и 16.
  - В `MainActivity.onStop()`: при `isChangingConfigurations == true` НЕ вызывать `SetAppForeground(false)` и НЕ выключать камеру; при реальном уходе в фон — синхронно остановить камеру + `SetCameraEnabled(false)` + понизить FGS до `MICROPHONE` + `SetAppForeground(false)`.

- [ ] **Step 2: Написать JVM unit-тесты Gradle (`android/app/src/test/java/dev/rudis/app/`) для чистой логики `MainActivity` pre-flight / `NetworkCallback` фильтрации / `O2` ориентации**

- [ ] **Step 3: Проверить компиляцию Kotlin и JVM unit-тесты**
  - Run: `cd android && ./gradlew :app:testDebugUnitTest :app:compileReleaseKotlin`
  - Expected: `BUILD SUCCESSFUL`.

- [ ] **Step 4: Commit**
  - `git add android && git commit -m "feat(android): add RudisApp, MainActivity, Fields, Keystore, Fonts, and Emoji bridges"`

---

### Task 15: Kotlin-оболочка медиа, пикеров и уведомлений (`PickersBridge`, `MediaBridge`, `FilesProvider`, `AndroidNotificationSink`)

**Объём:** результатов 2 · тестов 2 · вход ~28k · дифф ~520 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** нет
**Зависит от:** Task 14

**Files:**
- Create: `android/app/src/main/java/dev/rudis/app/PickersBridge.kt` (перенос `rlaude/Pickers.java`: `ACTION_PICK_IMAGES` на API 33+ / `ACTION_OPEN_DOCUMENT` на API 30–32, потоковое копирование `ContentResolver` в `cacheDir/uploads/` с проверкой `max_attachment_bytes`, отброс опоздавших коллбэков по `session_epoch`, очистка всей папки `cacheDir/uploads/` при `LoggedOut`/`SessionRevoked`)
- Create: `android/app/src/main/java/dev/rudis/app/MediaBridge.kt` (перенос `rlaude/MediaBridge.java`: `saveToDownloads` в `MediaStore.Downloads` с `IS_PENDING = 1 → 0`, `ClipboardManager`)
- Create: `android/app/src/main/java/dev/rudis/app/FilesProvider.kt` (перенос `rlaude/FilesProvider.java`)
- Create: `android/app/src/main/java/dev/rudis/app/AndroidNotificationSink.kt` (внутрипроцессные звуки через `SoundPool` и системный рингтон входящего звонка с `AudioAttributes`, уважающий DND/беззвучный режим и не конфликтующий с `AudioFocus` звонка)
- Modify: `android/app/src/main/java/dev/rudis/app/RudisApp.kt` и `MainActivity.kt` (подключить `PickersBridge`, `MediaBridge`, `AndroidNotificationSink`)

**Interfaces:**
- Consumes: `RudisApp`, `MainActivity` (Task 14), `CoreCommand::UploadAttachmentFromPath` (Task 5).
- Produces: потоковый выбор фото/файлов, сохранение в `Downloads`, буфер обмена, внутрипроцессные звуки и рингтон.

- [ ] **Step 1: Реализовать `PickersBridge.kt`, `MediaBridge.kt`, `FilesProvider.kt`, `AndroidNotificationSink.kt` и подключить в `RudisApp`/`MainActivity`**

- [ ] **Step 2: Добавить JVM unit-тесты для `session_epoch` фильтрации и лимита `max_attachment_bytes` в `PickersBridge`**

- [ ] **Step 3: Проверить сборку и тесты**
  - Run: `cd android && ./gradlew :app:testDebugUnitTest :app:compileReleaseKotlin`

- [ ] **Step 4: Commit**
  - `git add android && git commit -m "feat(android): add PickersBridge, MediaBridge, FilesProvider, and NotificationSink"`

---

### Task 16: Kotlin-оболочка звонков (`CallForegroundService`, `AudioOutputObserver`, `LiveKitBridge` `2.32.0`) + сборка R8 release APK

**Объём:** результатов 3 · тестов 3 · вход ~42k · дифф ~780 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-high — high: task review concurrency LiveKit FGS audio`
**Снимки:** нет
**Зависит от:** Task 14, Task 15

**Files:**
- Create: `android/app/src/main/java/dev/rudis/app/CallForegroundService.kt` (старт из видимой `Activity` в `try/catch (SecurityException | ForegroundServiceStartNotAllowedException)` → при ошибке вернуть `Unavailable`; начальный тип `MICROPHONE | CAMERA` при `with_video == true` и выданной `CAMERA`, иначе `MICROPHONE`; понижение до `MICROPHONE` при выключении камеры / `onStop`; кнопки уведомления «Микрофон» и «Выйти» → `RudisApp` / `RudisCoreHost`)
- Create: `android/app/src/main/java/dev/rudis/app/AudioOutputObserver.kt` (перечисление аудиовыходов через `AudioManager.getDevices(GET_DEVICES_OUTPUTS)` до звонка без создания LiveKit, маппинг в канонические ID `"speaker"`, `"earpiece"`, `"wired"`, `"bluetooth"` / `"bluetooth:<key>"`)
- Create: `android/app/src/main/java/dev/rudis/app/LiveKitBridge.kt` (`io.livekit:livekit-android:2.32.0`: ленивый `LiveKit.create()` только в `join_room`, `disableAudioPrewarming = true`, `setUseHardwareNoiseSuppressor(false)`, `AudioSwitchHandler`, `AudioFocus` с mute+playout mute и восстановлением, `AudioProcessorInterface` с проверкой `sampleRateHz`/`numChannels`/`numBands` → `nativeAudioProcessFrame` + out-of-band coroutine для `desired_webrtc_ns`, `RemoteAudioTrack.setVolume`, полный автомат `refresh_token` без `Room.release()` на сетевом `Disconnected`, `Track.getRTCStats()` раз в 2 с, `VideoSink` с ping-pong `DirectByteBuffer` I420 → `nativeVideoFrameYuv` (`O3`, `try/finally { i420.release() }`), `LocalVideoTrack.switchCamera()`, `mirror = (facing == FRONT)`, явный `leave_room` → `disconnect + release + stopForeground` + ack в Rust)
- Modify: `android/app/src/main/java/dev/rudis/app/RudisApp.kt` (подключить `CallForegroundService`, `AudioOutputObserver`, `LiveKitBridge`)

**Interfaces:**
- Consumes: `AndroidMediaEngine` JNI callbacks (Tasks 11–12), `RudisApp` (Task 14).
- Produces: полностью собираемый R8 release APK `android/app/build/outputs/apk/release/app-release-unsigned.apk` (или подписанный debug-ключом для `adb`).

- [ ] **Step 1: Реализовать `CallForegroundService.kt`, `AudioOutputObserver.kt`, `LiveKitBridge.kt` и подключить в `RudisApp.kt`**
  - В `AudioProcessorInterface.processAudio`: никогда не вызывать JNI-переключение WebRTC NS с RT-потока; проверять `sampleRateHz == 48000 && numChannels == 1 && numBands == 1` перед передачей в `FastEnhancer`, иначе fail-safe пропуск и `desired_webrtc_ns = true`.
  - В `VideoSink.onFrame`: в `try/finally { i420.release() }` упаковывать плотные плоскости `Y/U/V` (с учётом `stride` и `rotation`, downscale ≤ 1920 px / ≤ 1280 px в сетке) в ping-pong `DirectByteBuffer` и вызывать `nativeVideoFrameYuv(sessionId, slot, w, h, mirror, colorSpace, directBuf)`.

- [ ] **Step 2: Добавить JVM unit-тесты для канонического маппинга `AudioOutputObserver` и автомата `refresh_token` (чистая логика переходов)**

- [ ] **Step 3: Прогнать полную релизную сборку `android/build.sh` и обязательные проверки 16 KB alignment**
  - Run: `./android/build.sh`
  - Expected: R8 release APK собран, размеры APK и `librudis_android.so` выведены, `readelf -l` подтвердил `p_align == 0x4000` для КАЖДОЙ `.so` внутри APK (включая `libjingle_peerconnection_so.so` из LiveKit), `zipalign -c -P 16 -v 4` вернул exit code 0.

- [ ] **Step 4: Commit**
  - `git add android && git commit -m "feat(android): add CallForegroundService, AudioOutputObserver, and LiveKitBridge 2.32.0"`

---

## Группа D — E2E приёмка (`rudis-headless`, DB E2E, CI `android-apk` `O1`, визуальный осмотр PNG и `adb` на телефоне)

### Task 17: Мобильные E2E-сцены в `rudis-headless` (`824×1830 @ 2.0`, `GpuLost`, 120 FPS) + DB E2E тест

**Объём:** результатов 2 · тестов 6 · вход ~34k · дифф ~680 строк
**Агенты:** implementer `ds-low-agentic` · reviewer `ds-low`
**Снимки:** `mobile_auth`, `mobile_chats_o1`, `mobile_chat`, `mobile_picker`, `mobile_call_live`, `mobile_call_landscape`, `mobile_settings`, `mobile_gpu_lost`
**Зависит от:** Task 5, Task 8, Task 9, Task 10

**Files:**
- Create: `crates/rudis-headless/src/mobile_scenes.rs` (сцены `824×1830 @ 2.0` и `1830×824 @ 2.0` для всех 6 экранов O1 + шторки на реальном `CoreRuntime` против локального `axum` harness + тест `GpuLost` с пересозданием `HeadlessGl` + `GlExecutor` и `MobileUi::on_gpu_lost` с попиксельным сравнением текста, эмодзи, аватара, фото-вложения и I420 видео-слота без смены `frame.version` + тест 0 FPS в покое и 120 Гц `OverScroller` fling)
- Modify: `crates/rudis-headless/src/lib.rs` и `crates/rudis-headless/src/main.rs` (зарегистрировать `--scene mobile-*` и `--scene mobile-all`)
- Modify: `crates/rudis-server/tests/e2e_core_server.rs` (добавить `#[ignore]` DB-тест `test_android_background_suspend_streaming_and_logout` против реального `rudis-server` + Postgres)

**Interfaces:**
- Consumes: `MobileUi` (Tasks 7–10), `CoreRuntimeConfig::for_android` (Task 3–5), `HeadlessRenderer` / `HeadlessGl`.
- Produces: автоматический регрессионный набор мобильных UI-сцен + PNG в `/tmp/rudis-stage3-ui/` + DB E2E тест.

- [ ] **Step 1: Реализовать `mobile_scenes.rs` и подключить в `rudis-headless/src/{lib,main}.rs`**
  - В тесте `GpuLost`: отрендерить сцену с текстом, эмодзи, аватаром, картинкой-вложением и I420 видео-слотом → сохранить буфер `before` → уничтожить `HeadlessGl` + `GlExecutor` → вызвать `MobileUi::on_gpu_lost(&mut text)` → создать новый `HeadlessGl` + `GlExecutor` → отрендерить тот же кадр без смены `frame.version` → сверить `before == after` попиксельно!

- [ ] **Step 2: Добавить DB E2E тест `test_android_background_suspend_streaming_and_logout` в `crates/rudis-server/tests/e2e_core_server.rs`**

- [ ] **Step 3: Запустить мобильные headless-тесты и снять PNG всех экранов**
  - Run: `LIBGL_ALWAYS_SOFTWARE=1 flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo test -p rudis-headless mobile`
  - Run: `LIBGL_ALWAYS_SOFTWARE=1 flock /tmp/rudis-cargo-build.lock env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=4 RUST_TEST_THREADS=4 nice -n 19 ionice -c 3 cargo run -p rudis-headless -- --scene mobile-all --out /tmp/rudis-stage3-ui`
  - Expected: все тесты зелёные, в `/tmp/rudis-stage3-ui/` сохранены PNG всех экранов (`824×1830` и `1830×824`).

- [ ] **Step 4: Commit**
  - `git add crates/rudis-headless crates/rudis-server/tests/e2e_core_server.rs && git commit -m "test(headless): add Stage 3 mobile E2E scenes, GpuLost test, and server DB test"`

---

### Task 18: CI джоба `android-apk` (`O1`) в `.github/workflows/ci.yml` + `Makefile` + финальная проверка и нативная приёмка по `adb`

**Объём:** результатов 2 · тестов 2 · вход ~20k · дифф ~140 строк
**Агенты:** implementer `ds-low` · reviewer `ds-low`
**Снимки:** визуальный осмотр всех PNG из `/tmp/rudis-stage3-ui/` главной сессией
**Зависит от:** Task 16, Task 17

**Files:**
- Modify: `.github/workflows/ci.yml` (добавить третью джобу `android-apk` на `ubuntu-24.04`: Rust stable + target `aarch64-linux-android`, Android SDK/NDK `28.2.13676358` + build-tools `35.0.0`, кэш Cargo/Gradle, запуск `./android/build.sh` с проверками `readelf -l` и `zipalign -c -P 16 -v 4`, запуск `LIBGL_ALWAYS_SOFTWARE=1 cargo test -p rudis-headless mobile`, upload APK artifact)
- Modify: `Makefile` (добавить цель `android-apk` → `./android/build.sh`)

**Interfaces:**
- Consumes: `android/build.sh` (Task 13, Task 16), `rudis-headless` mobile tests (Task 17).
- Produces: зелёный CI-пайплайн `android-apk`, полный локальный `make ci-local`, визуально проверенные PNG и протокол нативной приёмки на телефоне по `adb`.

- [ ] **Step 1: Добавить джобу `android-apk` в `.github/workflows/ci.yml` и цель `android-apk` в `Makefile`**

- [ ] **Step 2: Прогнать полные локальные гейты (`make ci-local`, `make test-server-db`, `make android-apk`)**
  - Run: `make ci-local`
  - Run: `make test-server-db` (при поднятом Postgres / `DATABASE_URL`)
  - Run: `make android-apk`

- [ ] **Step 3: Визуальная проверка PNG глазами (главная сессия)**
  - Открыть через `read_file` каждый PNG из `/tmp/rudis-stage3-ui/` (`auth`, `chats_o1`, `chat`, `picker`, `call_live`, `call_landscape`, `settings`, `gpu_lost`) и сверить с утверждёнными O1-макетами `docs/superpowers/specs/assets/stage3-android/`.

- [ ] **Step 4: Нативная приёмка на реальном Android-телефоне по `adb` (при подключённом устройстве)**
  - Установка R8 release APK (`adb install -r`), вход на реальный сервер (`homesrv` или локальный стенд), замер `adb shell dumpsys gfxinfo dev.rudis.app` (p99 ≤ 8.33 мс на 120 Гц, 0 кадров в покое), `adb shell dumpsys meminfo dev.rudis.app` (idle → звонок+видео+`LIVE` → +10 с после выхода), проверка микрофона, переключения динамик/Bluetooth, `FastEnhancer`, камеры фронт/тыл, `LIVE` + поворот в landscape (`O2`), `CallForegroundService`, `Don't keep activities` и свайп из Recents.

- [ ] **Step 5: Commit**
  - `git add .github/workflows/ci.yml Makefile && git commit -m "ci(android): add android-apk job with 16KB alignment and mobile headless checks"`
