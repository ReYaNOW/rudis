# UI stacks for a native AI-coding-agent chat client (Android first, Linux desktop later)

State as of 2026-11-13. Every factual claim carries a URL. Lines marked "вывод:" are inferences
not verified by a source or on a device. "не найдено" = searched, no source found within the
~40-request budget; it does NOT mean the thing does not exist.

Requirements (owner, by priority): (a) UI fully testable without human and without a device:
headless Linux, scenario tests, screenshots readable by an AI agent, code written by AI;
(b) stable 144 fps scrolling/animation; (c) 0 frames when idle, low RAM, fast cold start, small APK.

---

## 1. Per-candidate findings (items 1–9)

### 1.1 Jetpack Compose (Kotlin UI) + Rust core via UniFFI/JNI

1. Android readiness: it is the platform toolkit; IME/selection/insets/a11y/lifecycle/FCM/foreground
   service/share intent are native Android APIs. вывод: no bridging needed for any of the listed
   Android features; not re-verified per feature in this session. Compose 1.11 (Apr 2026) added
   trackpad events, double/triple-click selection, desktop-style context menus in text fields
   (https://developer.android.com/blog/posts/whats-new-in-the-jetpack-compose-april-26-release, via search summary only — page not opened).
2. High refresh: Compose 1.9 added `Modifier.preferredFrameRate(Float | FrameRateCategory)`,
   analogous to `View.setRequestedFrameRate()`; ARR (Android 15 QPR1+) defaults most content to
   "Normal" (~60 Hz) and boosts on touch, fling, animations
   (https://developer.android.com/develop/ui/views/animations/adaptive-refresh-rate).
   Measured: Pixel 9 Pro, Android 17, 120 Hz pinned (`preferredRefreshRate=120f` +
   `requestedFrameRate=120f`), heavy synthetic loads: Compose 92.8 fps (grid), 98.0 (deep),
   60.7 (feed), 48.7 (ticker); "Nobody holds 120 fps on these loads"
   (https://github.com/samoylenkodmitry/Cranpose/issues/809). This is a stress benchmark, not a chat feed.
3. Idle: ARR doc says a View votes only if it requires redrawing
   (https://developer.android.com/develop/ui/views/animations/adaptive-refresh-rate).
   вывод: Compose renders through the View/Choreographer pipeline, so no frames while idle unless an
   infinite animation runs; not measured.
4. Start/RAM/APK: Compose is an unbundled library, loaded and JIT-interpreted at launch, which
   "can slow the app on startup"; Baseline Profiles give ~30% faster code execution from first launch
   (https://developer.android.com/develop/ui/compose/performance/baseline-profiles).
   Emulator PSS of the Compose benchmark app: 44–67 MB (https://github.com/samoylenkodmitry/Cranpose/issues/809).
   APK size: не найдено.
5. Headless/tests: Roborazzi runs Compose screenshot tests on the JVM via Robolectric Native Graphics,
   no emulator; `onNodeWithTag(...).performClick()` + `captureRoboImage()`; Gradle tasks
   record/compare/verify; writes a machine-readable JSON UI-tree sidecar "for tools and AI agents";
   AI image assertion modules; Compose Desktop variant without Robolectric, but goldens are per-platform
   (https://github.com/takahirom/roborazzi/). Same UI code as on device: yes (Robolectric runs the
   Android build of the composables). Compose 1.11 made v2 testing APIs default
   (search summary of the Apr '26 blog, not opened).
6. Text: не найдено in this session (markdown/highlight libraries for Compose not checked).
   Streaming chat in LazyColumn: known pitfalls are scroll races with recomposition and unstable
   params (search summaries only, no primary source opened) — вывод: solvable, but needs care.
7. Linux desktop: via Compose Multiplatform (see 1.2) — XWayland only.
8. License: Apache-2.0 — вывод: from general knowledge, not re-checked this session.
9. Risk: lowest — first-party Google toolkit. AI code quality: вывод: largest public corpus of all
   candidates after Flutter; not measured.
   UniFFI/JNI for the Rust core: не проверено в этой сессии (budget).

### 1.2 Compose Multiplatform (JetBrains)

1. Android: identical to Jetpack Compose (CMP uses Jetpack Compose on Android) — вывод.
2–4. Android: as 1.1. Desktop: Skiko renderer.
5. Tests: Roborazzi supports Compose Desktop target, 4–6x faster than Robolectric, per-platform goldens
   (https://github.com/takahirom/roborazzi/).
7. Linux/Wayland: "Compose for Desktop cannot render on the native Wayland toolkit at all"; XWayland is
   the default; WLToolkit crashes with `IllegalStateException: Can't lock DrawingSurface`; verified on
   CMP 1.11.1 / Skiko 0.144.6 (https://github.com/Vyxs/compose-desktop-starter). Releases: 1.10.0
   (Jan 2026), 1.11.x exists (search summary of https://blog.jetbrains.com/kotlin/2026/01/compose-multiplatform-1-10-0/, not opened).
9. Risk: low on Android, medium on Linux (XWayland, blurry fractional scaling reported — search summary only).

### 1.3 Flutter (Impeller)

1. Android input: Flutter's Android text input plugin is mature enough that Slint copied its model
   for composing regions (https://github.com/slint-ui/slint/pull/14216). Native UI (permission
   dialogs, notifications) cannot be driven by `integration_test`; `patrol` needed
   (https://docs.flutter.dev/testing/overview).
2. High refresh: recurring "capped at 60 Hz on 120 Hz displays" reports on Xiaomi/Samsung/OnePlus;
   #192600 (Sep 2026) closed as duplicate of #160952, no fix in thread; workaround
   `android:appCategory` / requesting display mode in `MainActivity`
   (https://github.com/flutter/flutter/issues/192600). Impeller jank on some Rockchip devices led to a
   Vulkan block-list entry (search summary of https://github.com/flutter/flutter/issues/183510, not opened).
3. Idle: не найдено.
4. Start/RAM/APK: не найдено (no published numbers opened).
5. Headless: widget tests run in a simplified environment, quick; integration tests need a device/emulator
   (https://docs.flutter.dev/testing/overview). Goldens via `matchesGoldenFile`, `flutter test
   --update-goldens`; default test font "Ahem" shows squares; goldens differ across OSes/Flutter versions
   (https://api.flutter.dev/flutter/flutter_test/matchesGoldenFile.html). Same widget code as on device: yes.
6. Text: не найдено in this session.
7. Linux desktop: не найдено in this session.
8–9. License/risk: вывод: BSD-3, Google; large corpus — not re-checked.

### 1.4 Slint (Rust, .slint DSL)

1. Android: 1.15 (Feb 2026) added safe-area insets and virtual-keyboard position/size
   (https://slint.dev/blog/slint-1.15-released). Android IME was reworked only on 2026-11-07:
   PR #14216 merged; before it, "gesture typing and suggestions didn't work with some keyboards",
   composed word followed the cursor; composing underline still a draft (#14291); SwiftKey issue #9240
   still open; selection menu/handles (#14290) merged (https://github.com/slint-ui/slint/pull/14216).
   Notifications/FCM/share intent: не найдено (вывод: needs own JNI/Java glue).
2. High refresh / frame pacing on Android: не найдено.
3. Idle rendering: не найдено (no source opened).
4. Start/RAM/APK: не найдено.
5. Headless/tests: testing backend with `ElementHandle` lookup by accessible label/id, clicks;
   `SLINT_BACKEND=headless` with software or Skia rasterizer; crate is internal and must be pinned
   `=x.y.z` (search summary of https://docs.rs/i-slint-backend-testing/latest/i_slint_backend_testing/,
   not opened). Embedded MCP server (Jul 2026): lists windows, element trees, accessibility props,
   clicks/drags/key events, screenshots; "You can run the MCP with SLINT_BACKEND=headless, including
   screenshots, without a display server" (https://slint.dev/blog/slint-and-AI-MCP). Same .slint UI code
   as on Android: вывод: yes (single DSL), not verified.
6. Text: 1.14 unified text layout on Fontique/Parley; 1.16 swash rasterization (search summary for 1.14;
   https://slint.dev/blog/slint-1.16-released for 1.16). Markdown/code highlight widgets: не найдено.
7. Linux desktop: Slint's main target; 1.16 also LinuxKMS (https://slint.dev/blog/slint-1.16-released).
   Wayland quality: не найдено.
8. License: Royalty-free license "Permits use in proprietary desktop, mobile, and web applications at no
   cost. Use in embedded systems is excluded", condition: disclose use (AboutSlint widget or badge); or
   GPLv3; or commercial (https://github.com/slint-ui/slint/blob/master/LICENSE.md). A third-party doc
   claims mobile is excluded — contradicts the primary LICENSE.md; primary taken.
9. Risk: medium. Release cadence 1.14 (Oct 2025) → 1.15 (Feb 2026) → 1.16 (Apr 2026) → 1.18.1 seen
   (https://slint.dev/blog/slint-1.16-released; search summaries). Android text input is the youngest part.

### 1.5 Makepad (Rust, Splash script)

1. Android: built via `cargo makepad android` (https://github.com/makepad/makepad). Text selection on
   mobile is desktop-style click-and-drag, "very nonstandard"; IME "not truly native"; native selection
   handles API not used by widgets; fix "requires a serious re-engineering of makepad's TextInput"
   (https://github.com/project-robius/robrix/issues/1185, opened 2026-10-22, open).
2. 120/144 Hz: не найдено. 3. Idle: не найдено (README only says "GPU-accelerated 2D and 3D rendering").
4. Start/RAM/APK: не найдено (https://github.com/makepad/makepad has none).
5. Headless: не найдено. README mentions "AI automation inside Studio to control and inspect UI"
   (https://github.com/makepad/makepad); 2.0 book describes an agent loop push-code → render → screenshot
   over WebSocket to a live Canvas (https://zhanghandong.github.io/makepad-2.0-book/ch01-what-is-makepad.html).
   Third-party tools found need a live desktop/window (search summary only).
6. Text: не найдено. 7. Linux: OpenGL; X11+Wayland deps listed (https://github.com/makepad/makepad).
8. License: MIT (https://github.com/makepad/makepad).
9. Risk: high. 2.0 released 2026-02-12 replacing `live_design!` with Splash scripting VM
   (https://zhanghandong.github.io/makepad-2.0-book/ch01-what-is-makepad.html) — breaking change;
   `main` re-pointed about weekly, no releases (https://github.com/makepad/makepad).
   вывод: little public training data for Splash → weak AI codegen.

### 1.6 egui

1. Android: native Android soft keyboard/IME still incomplete; 0.36 "Autocomplete, autocorrect and IMEs
   now work correctly on iOS and android (on eframe web)!" — web only
   (https://github.com/emilk/egui/releases). Latest 0.37.0 (Oct 2026, colored emoji) (same URL).
5. Headless: egui_kittest — AccessKit-tree-based tests, snapshot updates, drag-and-drop helpers, mp4
   recording (0.37), fails tests on unnamed input widgets (https://github.com/emilk/egui/releases).
2,3,4,6,7: не найдено in this session. 9: immediate mode — вывод: hard to make "art"-level smooth
   custom animation/large virtualized markdown; not verified.

### 1.7 Iced

1. Android/mobile: no entries in 0.14.0 notes (https://github.com/iced-rs/iced/releases/tag/0.14.0).
3. "Reactive rendering" (#2662) (same URL). 5. "Headless mode testing" (#2698), "First-class end-to-end
   testing" (#3059), headless iced_wgpu (#2857) (same URL). 7. `x11`/`wayland` feature flags (#2869).
   IME support (#2777) desktop. 2,4,6,8,9: не найдено / not needed — no Android, excluded.

### 1.8 Xilem / Masonry + Vello

1. Android backend `masonry_android_view` "is not yet generally usable"
   (https://github.com/linebender/xilem/tree/main/masonry). Masonry has a testing harness feature
   (same URL). Rest: не найдено. Excluded (no Android).

### 1.9 Dioxus Native (Blitz)

"Blitz is still considered a 'work in progress'", "We have not focused on performance", Android not
mentioned for Native (https://dioxuslabs.com/blog/release-070/). Testing/headless for Blitz: not
mentioned (same URL). 0.8 still alpha (search summary). Excluded.

### 1.10 GPUI (Zed)

No official Android backend; third-party `gpui-mobile`: Android arm64 API 26+, wgpu Vulkan/GLES, IME via
custom `GpuiInputActivity`; accessibility, lifecycle, frame rate not mentioned
(https://github.com/itsbalamurali/gpui-mobile). Excluded (unofficial port).

### 1.11 Extra: Cranpose (Rust re-implementation of Compose on wgpu)

On Pixel 9 Pro at 120 Hz it is behind Jetpack Compose on grid/deep (86–90 vs 93–98 fps); on emulator
~2x CPU/frame and 1.4–2.2x memory of Compose (https://github.com/samoylenkodmitry/Cranpose/issues/809).
Not a candidate yet; useful as an independent Compose benchmark.

---

## 2. Rating under (a)–(c)

| # | Stack | (a) headless tests | (b) 144 Hz | (c) idle/RAM/start/APK | Android input | Risk |
|---|---|---|---|---|---|---|
| 1 | Jetpack Compose + Rust core (later CMP for Linux) | strong: Roborazzi/Robolectric JVM, clicks + PNG + JSON tree | API exists (preferredFrameRate); heavy loads <120 fps measured | idle ok (вывод); JVM start cost, BP −30%; PSS 44–67 MB bench | native, best | low (Android), Linux=XWayland |
| 2 | Slint | strong: headless backend + MCP with screenshots | не найдено | вывод: native Rust, likely small; numbers не найдено | IME reworked 2026-11-07, underline WIP | medium |
| 3 | Flutter | good: widget tests + goldens; integration needs device | known 60 Hz cap issues on OEMs | не найдено | mature plugin | low; Dart, 2 langs with Rust |
| 4 | egui | strong (kittest) | не найдено | не найдено | native IME incomplete | medium |
| 5 | Makepad | не найдено headless | не найдено | не найдено | not native (selection, IME) | high |
| 6–9 | Iced, Xilem, Dioxus Native, GPUI | Iced/Masonry have harness | — | — | no (official) Android | excluded |

Main argument for / against:
- Compose: for — native IME/selection/a11y/FCM for free and the only one with proven no-device
  interaction+screenshot tests on the same Android code; against — JVM cold start and RAM, and nobody
  (incl. Compose) holds 120 fps on heavy synthetic loads (Cranpose #809); Linux desktop only via XWayland.
- Slint: for — Rust single codebase Android+Linux, headless MCP made for AI agents; against — Android
  text input just rewritten (Nov 2026), no published Android perf numbers, testing crate unstable/pinned.
- Flutter: for — mature mobile text input and goldens; against — 60 Hz cap reports on OEM devices, Dart
  + Rust FFI, goldens per-OS and fonts "Ahem" by default.
- Makepad: for — GPU-native, MIT, AI loop; against — mobile text selection/IME explicitly non-native and
  "nightmare" to fix; no headless found; Splash 2.0 breaking change.
- egui: for — kittest; against — immediate-mode and no native Android IME.

## 3. Recommendation

вывод (not device-verified): finalists are
1. **Jetpack Compose UI + Rust core via UniFFI** (Android now; Compose Multiplatform for Linux later,
   accepting XWayland) — wins (a) and Android input outright; (b)/(c) to be proven on device.
2. **Slint** — single Rust codebase and best agent-oriented headless tooling; the risk is Android text
   input maturity and unknown frame pacing.

Rejected for this app: Makepad (non-native mobile text input, no headless), egui (no native Android IME),
Iced/Xilem/Dioxus Native/GPUI (no official Android). Flutter is a fallback if both finalists fail.

## 4. Decisive one-day probe (on the Snapdragon 8 Elite, 144 Hz)

Build the same screen in both finalists: virtualized feed of 2 000 messages (markdown, 30% code blocks
with highlighting, a 5 000-line tool output, a diff), one message streaming at 50 tokens/s, input field.
Measure (thresholds are proposals — вывод):
1. Frame pacing during scripted fling (`adb shell input swipe` loop) while streaming: Perfetto
   FrameTimeline / `dumpsys gfxinfo framestats` — janky frames ≤ 1%, p99 frame ≤ 6.9 ms, actual
   display rate 144 Hz (`dumpsys SurfaceFlinger` / Perfetto display mode track).
2. Idle: 10 s with no input and no stream → 0 new buffers queued by the app (Perfetto
   SurfaceFlinger/BufferQueue track), display drops out of 144 Hz.
3. Cold start: `adb shell am start -W` TotalTime median of 10 runs ≤ 350 ms (Compose with Baseline Profile).
4. Memory: `dumpsys meminfo` PSS after loading the 2 000-message feed ≤ 120 MB.
5. APK (arm64 release, R8/strip): ≤ 15 MB.
6. IME pass/fail by hand-off script: Gboard Russian with autocorrect and swipe typing, composing
   underline, long-press select + handles + copy in the feed, SwiftKey.
7. Headless: the same screen test on Linux CI (no GPU, no display) produces PNG + element tree, runs a
   tap+type scenario; wall time per test ≤ 5 s.
Pick the finalist that passes 1, 2, 6, 7; tie-break on 3–5.

## 5. Not verified (budget ~40 requests reached)

UniFFI Kotlin bindings state; Slint Android frame pacing, idle behavior and APK/RAM numbers; Flutter
Linux/Wayland, APK/start numbers; Makepad idle/120 Hz; egui/Makepad markdown/highlight widgets; Compose
APK size; Compose markdown libraries; accessibility on Slint/Makepad Android; FCM/foreground service
integration effort for Rust stacks.

## 6. Counted pages (URL → fact → conclusion)

- https://developer.android.com/develop/ui/views/animations/adaptive-refresh-rate → Compose 1.9 `preferredFrameRate`, ARR, votes only on redraw → supports Compose (b)/(c).
- https://github.com/samoylenkodmitry/Cranpose/issues/809 → Compose 48–98 fps at 120 Hz on heavy loads; PSS 44–67 MB → limits Compose (b); refutation partly found.
- https://developer.android.com/develop/ui/compose/performance/baseline-profiles → library JIT start cost, BP ~30% → limits Compose (c).
- https://github.com/takahirom/roborazzi/ → JVM screenshot+interaction tests, JSON tree for agents → supports Compose (a).
- https://github.com/Vyxs/compose-desktop-starter → no native Wayland on CMP 1.11.1 → limits CMP Linux.
- https://slint.dev/blog/slint-1.15-released → safe area + virtual keyboard area → Slint Android basics.
- https://slint.dev/blog/slint-1.16-released → renderer changes, no Android items → Slint Android maturity unclear.
- https://slint.dev/blog/slint-and-AI-MCP → headless MCP with screenshots → supports Slint (a).
- https://github.com/slint-ui/slint/blob/master/LICENSE.md → royalty-free covers mobile with attribution → Slint license OK.
- https://github.com/slint-ui/slint/pull/14216 → Android IME rework merged 2026-11-07, underline WIP → limits Slint Android input.
- https://github.com/flutter/flutter/issues/192600 → 60 Hz cap on OEM devices, no fix → limits Flutter (b).
- https://docs.flutter.dev/testing/overview → widget tests vs device-only integration tests → Flutter (a) partial.
- https://api.flutter.dev/flutter/flutter_test/matchesGoldenFile.html → goldens, per-OS differences → Flutter (a) caveat.
- https://github.com/makepad/makepad → MIT, cargo makepad android, no headless/size data → Makepad gaps.
- https://github.com/project-robius/robrix/issues/1185 → non-native mobile selection/IME → rejects Makepad.
- https://zhanghandong.github.io/makepad-2.0-book/ch01-what-is-makepad.html → 2.0 on 2026-02-12, Splash VM → Makepad churn risk.
- https://github.com/emilk/egui/releases → IME fixes web-only, kittest features → egui (a) yes, Android input no.
- https://github.com/iced-rs/iced/releases/tag/0.14.0 → headless testing, reactive rendering, no Android → excludes Iced.
- https://github.com/linebender/xilem/tree/main/masonry → Android "not yet generally usable" → excludes Xilem.
- https://dioxuslabs.com/blog/release-070/ → Blitz WIP, perf not focused → excludes Dioxus Native.
- https://github.com/itsbalamurali/gpui-mobile → unofficial Android port → excludes GPUI.

Покрытие: запросы — Makepad Android 2026; Slint 1.14/1.15; Compose requestedFrameRate 120Hz; Slint testing
headless; Slint license mobile; Slint Android IME; Makepad Android IME; Flutter Impeller 120Hz jank; Flutter
60Hz stuck; CMP 1.10/1.11; Roborazzi; egui Android IME; Xilem Android; Dioxus Native Android; iced 0.14;
GPUI Android; CMP Wayland; Compose LazyColumn streaming jank (problem); Makepad headless. Опровержение:
найдено частично — Compose не держит 120 fps на тяжёлых синтетических нагрузках (Cranpose #809), Compose
Desktop без нативного Wayland (compose-desktop-starter); для чат-ленты не измерено.
