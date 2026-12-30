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

- `make ci-local` — full local mirror of Linux CI checks (`fmt-check`, `check`, strict `clippy`, `test`, `headless-smoke`, `test-server-db` when `DATABASE_URL` is set, and packaging self-tests). Run under a Rust version matching CI's `stable` (verify via `rustup check` or the latest CI log; use `RUSTUP_TOOLCHAIN=<ci-version> make ci-local` or `rustup update stable`). Narrow `-p <crate>` checks never replace this gate; Windows/macOS `#[cfg]` branches are still verified on CI.

Parallel tracks and narrow builds:

- In a parallel wave, implementing agents run narrow `cargo check -p <crate>` and `cargo test -p <crate>` instead of `cargo test --workspace` / `cargo build --workspace`.
- Keep a single owner per wave for `Cargo.toml`, `Cargo.lock`, and `migrations/`.
- `cargo check -p rudis-desktop --no-default-features` — fast UI iteration without WebRTC (once the `rtc` feature is added).

Build and test resource hygiene:

- Run every `cargo`/`make` command under `flock /tmp/rudis-cargo-build.lock nice -n 19 ionice -c 3` so at most one build or test run executes at a time (parallel workers only edit code and wait for the lock).
- Always export `CARGO_TARGET_DIR=/media/Storage/cargo-target` (even though `~/.local/share/cargo/config.toml` sets `target-dir`, `Makefile` and `scripts/run_e2e_rtc_degraded.sh` read only the env var and otherwise fall back to `./target`), `CARGO_BUILD_JOBS=4`, and `RUST_TEST_THREADS=4` (or `--test-threads=4` for direct `cargo test` binaries); never create per-worktree or in-repo `target/` directories (raise `CARGO_BUILD_JOBS` only on explicit user request).
- Keep consistent fast-link debug flags across waves: `CARGO_PROFILE_DEV_DEBUG=line-tables-only`, `CARGO_PROFILE_TEST_DEBUG=line-tables-only`, and `RUSTFLAGS="-C link-arg=-fuse-ld=mold"`.
- Force software Mesa rendering (`LIBGL_ALWAYS_SOFTWARE=1`) for `rudis-headless` and all EGL tests so host GPU workloads are not disturbed.

UI, build, and runtime checks:

- `make headless-smoke` — render a smoke PNG via `rudis-headless` to `/tmp/rudis-stage0-smoke.png` (visual UI verification requires opening PNGs at `2560x1440` scale `1.333` by eye)
- `make build-desktop` — release build of `rudis-desktop`
- `make rss` — measure idle RSS of release `rudis-desktop` via `scripts/measure_rss.py` (with `CARGO_TARGET_DIR=/media/Storage/cargo-target` exported; direct `python3 scripts/measure_rss.py` defaults to `./target`, so pass the explicit binary path if called directly)
- `python3 scripts/build_windows.py --self-test` — verify Windows packaging script
- `python3 scripts/build_macos.py --self-test` — verify macOS packaging script
