See [AGENTS.md](AGENTS.md) for all Rudis project rules, invariants, and roadmap.

## Key verification commands

Run these hard gates before every commit on `main`:

- `make fmt` — format the workspace (`edition = "2024"`)
- `make fmt-check` — verify formatting without modifying files
- `make check` — `cargo check --workspace --all-targets`
- `make clippy` — `cargo clippy --workspace --all-targets -- -D clippy::all` (matches CI strictness)
- `make test` — `cargo test --workspace` (runs with `LIBGL_ALWAYS_SOFTWARE=1`)
- `make test-server-db` — run `rudis-server` DB integration tests (`--ignored`, requires `DATABASE_URL`; fails if unset); runs unconditionally on Linux CI and is required locally before committing/pushing changes to `crates/rudis-server/` (including `crates/rudis-server/migrations/`), `rudis-proto`, `rudis-media`, `rudis-core`, `rudis-platform`, `rudis-rtc`, `Cargo.toml`, or `Cargo.lock`

Before every `git push` to `main`:

- `make ci-local` — full local mirror of Linux CI checks (`fmt-check`, `check`, strict `clippy`, `clippy-windows` for `x86_64-pc-windows-gnu --all-targets` when installed, `test`, `headless-smoke`, `test-server-db` when `DATABASE_URL` is set, and packaging self-tests). Run under a Rust version matching CI's `stable` (verify via `rustup check` or the latest CI log; use `RUSTUP_TOOLCHAIN=<ci-version> make ci-local` or `rustup update stable`). Narrow `-p <crate>` checks never replace this gate; `rudis-rtc` Windows/macOS and macOS `#[cfg]` branches are still verified on CI.

Parallel tracks and narrow builds:

- In a parallel wave, implementing agents run narrow `cargo check -p <crate>` and `cargo test -p <crate>` instead of `cargo test --workspace` / `cargo build --workspace`.
- Keep a single owner per wave for `Cargo.toml`, `Cargo.lock`, and `migrations/`.
- `cargo check -p rudis-desktop --no-default-features` — fast UI iteration without WebRTC (once the `rtc` feature is added).

Build and test resource hygiene:

- Run heavy `cargo`/`make` commands under `nice -n 19 ionice -c 3` with `CARGO_BUILD_JOBS=4` and `RUST_TEST_THREADS=4` (or `--test-threads=4` for direct `cargo test` binaries; raise `CARGO_BUILD_JOBS` only on explicit user request).
- Intermediate build artifacts go through the global Cargo `build-dir = "/media/Storage/cargo-build/{workspace-path-hash}"` (configured in `~/.local/share/cargo/config.toml`), while final binaries live in `<repo>/target/`. Do not export `CARGO_TARGET_DIR` and do not wrap builds in `/tmp/rudis-cargo-build.lock` (each worktree has its own isolated `build-dir`).
- When starting a build in a new worktree, warm its `build-dir` first with `cargo-warm-worktree <main> <worktree>` (instant btrfs reflink copy, 0 extra disk space).
- Keep consistent fast-link debug flags across waves: `CARGO_PROFILE_DEV_DEBUG=line-tables-only`, `CARGO_PROFILE_TEST_DEBUG=line-tables-only`, and `RUSTFLAGS="-C link-arg=-fuse-ld=mold"`.
- Force software Mesa rendering (`LIBGL_ALWAYS_SOFTWARE=1`) for `rudis-headless` and all EGL tests so host GPU workloads are not disturbed.

UI, build, and runtime checks:

- `make headless-smoke` — render a smoke PNG via `rudis-headless` to `/tmp/rudis-stage0-smoke.png` (visual UI verification requires opening PNGs at `2560x1440` scale `1.333` by eye)
- `make build-desktop` — release build of `rudis-desktop`
- `make rss` — measure idle RSS of release `rudis-desktop` via `scripts/measure_rss.py` (reads `./target` by default, or pass an explicit binary path)
- `python3 scripts/build_windows.py --self-test` — verify Windows packaging script
- `python3 scripts/build_macos.py --self-test` — verify macOS packaging script
