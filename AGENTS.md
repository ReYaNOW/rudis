# Rudis — project rules

Rudis is a native, cross-platform messenger and voice/video application (Windows, Linux, macOS, and later Android) built with a pure Rust backend, shared Rust client core, custom OpenGL UI, and LiveKit for voice, video, and screen sharing.

## Roadmap

- **Stage 0 (Foundation):** workspace scaffold, `rudis-platform`, `rudis-desktop`, `rudis-headless`, build/packaging/RSS scripts, docs, and quality gates.
- **Stage 1 (Core Desktop + Server + LiveKit):** Windows/Linux/macOS client, Rust backend server, LiveKit voice/video — DMs, group chats, attachments, voice calls, and webcam video.
- **Stage 2 (Screen Share):** screen sharing with game/application audio capture.
- **Stage 3 (Android):** native Android client sharing the Rust core and OpenGL renderer.

- **End of milestone/goal/release-worthy changes:** when closing a milestone, stage, `Goal-Anchor`, or any user-facing/server change where updating releases or production makes sense, check live GitHub Releases and `homesrv` production state, note if either lags behind `main`, and explicitly offer to deploy `homesrv` and/or cut a new release tag (do not deploy to prod or cut a release without user confirmation).

## Build, test, and hard gates

- **Never commit red tests or unformatted code to `main`.** Before every commit on `main`, all four hard gates must pass:
  - `make fmt` (and `make fmt-check` clean; workspace stays rustfmt-clean with `edition = "2024"`)
  - `cargo check --workspace --all-targets` (`make check`)
  - `cargo test --workspace` (`make test`)
  - `cargo clippy --workspace --all-targets -- -D clippy::all` (`make clippy`, matches CI strictness)
- **Before every `git push` to `main`, run the full local Linux CI mirror (`make ci-local`)**: `fmt-check`, `check`, strict `clippy` (`-D clippy::all`), `clippy-windows` (`x86_64-pc-windows-gnu --all-targets` for `rudis-platform`, `rudis-text`, `rudis-core`, `rudis-ui`, `rudis-desktop --no-default-features` when target is installed), `test` (with `LIBGL_ALWAYS_SOFTWARE=1`), `headless-smoke`, `test-server-db` when `DATABASE_URL` is set, and packaging self-tests (`build_macos.py`, `build_windows.py`). Narrow `-p <crate>` checks never substitute for the full workspace pre-push gate. (`rudis-rtc` Windows/macOS and macOS `#[cfg(target_os = "macos")]` branches require native SDKs and are verified by CI `desktop-os`.)
- **Branch integration via PR squash merge:** Always merge feature/topic branches into `main` through a GitHub Pull Request using **squash merge** (`gh pr merge --squash`); do not merge branches into `main` with merge commits or direct branch merges.
- **macOS GitHub CI queue cancellations:** If the `macOS (macos-latest)` CI job on the **latest run for the ref** (not superseded by a newer push via `concurrency.cancel-in-progress: true`) finishes as `cancelled` (with empty steps) and you are 100% certain you did not cancel it yourself, it timed out waiting in the GitHub macOS runner queue — simply rerun it (`gh run rerun <run_id> --failed`, or `gh run rerun <run_id> --job <job_id>` if GitHub rejects `--failed` for `cancelled`) when macOS CI needs to pass.
- **Keep toolchain parity with CI:** CI installs latest `dtolnay/rust-toolchain@stable` (a stale local `stable` misses newer `clippy::all` lints). Check `rustup check` (or compare `rustc --version` with the `Install Rust toolchain` step of the latest CI log) and run under the matching version via `RUSTUP_TOOLCHAIN=<ci-version> make ci-local` or `rustup update stable`.
- **Server DB tests (`make test-server-db`):** Linux CI runs `make test-server-db` unconditionally on every push. Locally it is mandatory (with `DATABASE_URL` set; fails non-zero if unset) before committing or pushing changes to `crates/rudis-server/` (including `crates/rudis-server/migrations/`), `rudis-proto`, `rudis-media`, `rudis-core`, `rudis-platform`, `rudis-rtc`, `Cargo.toml`, or `Cargo.lock`.
- During iteration, run narrow checks (`cargo check -p <crate>`, `cargo test -p <crate>`) before running the full workspace gate.
- **Parallel tracks and build hygiene:**
  - In a parallel wave, implementing agents do not run `cargo test --workspace` or `cargo build --workspace`; use narrow `cargo check -p <crate>` and `cargo test -p <crate>` during the wave (full workspace gates run on integration to `main`).
  - Keep a single owner per wave for `Cargo.toml`, `Cargo.lock`, and `migrations/`.
  - `rudis-desktop` supports `cargo check -p rudis-desktop --no-default-features` for fast UI iteration without WebRTC (once the `rtc` feature is added).
- Run `make fmt` instead of bare `cargo fmt` when operating from worktrees (`make -f <repo>/Makefile fmt DIR=<checkout>`).
- Never silence clippy warnings with `#[allow(...)]` or disable lints to bypass a gate; fix the root cause.

## Visual UI verification (mandatory)

Any feature or bugfix touching visible UI is done **only when both checks pass**:

1. **Automated headless checks:** cover the touched flows and states in `rudis-headless` tests.
2. **Visual inspection by eye (PNG):** render every touched screen and state (empty/filled, long text, hover/pressed, open dialogs, neighbouring panels) to PNG via `rudis-headless` at **`2560x1440` scale `1.333`**, and **open each PNG as an image** in the main session or a vision-capable agent.
   - Verify nothing is shifted, clipped, overlapped, pushed against a border, or off its row baseline, and that spacing, alignment, and colours match the surrounding UI.
   - A green test or a text-only agent's "looks fine" is **not** visual verification.
   - Include the PNG output path/folder in the final report.

## Performance and resource budgets

- **240 FPS desktop UI:** scrolling, typing, and animations must stay within the 4.17 ms p99 frame budget; frequent interactive actions (hover, click, switch chat, search keystroke, panel toggle) should complete in ≤ 70 ms input-to-frame.
- **Minimal idle RSS and CPU before a call:** the media/LiveKit engine stays dormant until a call is joined. Track desktop idle RSS with `make rss` (`python3 scripts/measure_rss.py`).
- **Degraded-network resilience:** voice and video must remain stable under packet loss, jitter, and bandwidth drops without freezing the UI thread.
- **Render hot paths:**
  - No disk I/O, blocking syscalls, or network calls on the render/UI thread.
  - No large per-frame allocations; reuse buffers with `.clear()`.
  - Do not mix rendering with persistent state mutation outside explicit cache patterns.

## Platform, safety, and rendering invariants

- **Platform boundary (`rudis-platform`):**
  - Route all OS-specific paths, user secrets, atomic state persistence, clipboard, native dialogs, and managed child processes (`ManagedChild`, `run_command_output`) through `rudis-platform`.
  - Never use raw `fs::write` for state files; always persist via atomic sibling-temp replacement in `rudis-platform`.
  - Never call `std::process::Command::{spawn,output,status}` or `std::env::{set_var,remove_var}` outside `rudis-platform` (enforced by `clippy.toml`).
  - Keep OS-specific crates and system calls behind target gates; missing optional capabilities degrade cleanly without restart loops or log spam.
- **Rust safety:**
  - No `.unwrap()` or `.expect()` in production paths (allowed in tests only). Prefer `if let`, `match`, `Option`/`Result`, `saturating_*`, `clamp`, and bounds checks.
  - Do not swallow or hide user-relevant errors.
- **Pixel-stable text rendering:**
  - Round scroll offsets, row positions, and baselines before drawing.
  - Never accumulate fractional baselines (`cy += N * s`); use rounded steps such as `(N * s).round()` and draw from integer baselines.
  - Editable inputs must share one rounded baseline helper for text, selection rectangles, and cursor rectangles.
- **OpenGL context profiles:**
  - macOS: OpenGL 4.1 Core only.
  - Windows: OpenGL 4.1 Core with fallback to OpenGL 3.3 Core.
  - Linux: OpenGL 4.1 Core → OpenGL 3.3 Core → GLES 3.0.
  - Keep GLES and desktop GLSL shader preambles distinct.
- **Code shape and maintainability:**
  - Keep source files under 1500 lines; split by behavior, state, or render responsibility rather than arbitrary line ranges.
  - Prefer small, surgical changes; no speculative abstractions or unrelated refactors.
  - Reuse existing helpers rather than duplicating logic.
  - Release packaging lives in `scripts/build_windows.py` and `scripts/build_macos.py` (with shared helpers in `scripts/build_common.py`).
  - Keep reusable operational, diagnostic, and verification scripts (e.g., `adb` device smoke/perf checks, RSS/DB/E2E runners, packaging) permanently in `scripts/` rather than `/tmp/`; reserve `/tmp/` for ephemeral logs, screenshots, and throwaway outputs. In `adb` scripts, filter logs by timestamp (`adb logcat -T`) instead of clearing the device buffer with `adb logcat -c`.

## Reference docs

- `docs/facts/rust-tls.md` — TLS/rustls notes.
- `docs/facts/rust-runtime.md` — Rust async/runtime choices.
- `docs/facts/ui-stacks.md` — UI/rendering stack facts.
- `docs/facts/palette.md` — colour palette notes.
- `docs/superpowers/specs/` and `docs/superpowers/plans/` — design specs and implementation plans.
