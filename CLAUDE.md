See [AGENTS.md](AGENTS.md) for all Rudis project rules, invariants, and roadmap.

## Key verification commands

Run these hard gates before every commit on `main`:

- `make fmt` — format the workspace (`edition = "2024"`)
- `make fmt-check` — verify formatting without modifying files
- `make check` — `cargo check --workspace --all-targets`
- `make clippy` — `cargo clippy --workspace --all-targets`
- `make test` — `cargo test --workspace`
- `make test-server-db` — run `rudis-server` DB integration tests (`--ignored`, requires `DATABASE_URL`; fails if unset), required in addition to the four base gates before committing server code to `main`

Parallel tracks and narrow builds:

- In a parallel wave, implementing agents run narrow `cargo check -p <crate>` and `cargo test -p <crate>` instead of `cargo test --workspace` / `cargo build --workspace`.
- Keep a single owner per wave for `Cargo.toml`, `Cargo.lock`, and `migrations/`.
- `cargo check -p rudis-desktop --no-default-features` — fast UI iteration without WebRTC (once the `rtc` feature is added).

UI, build, and runtime checks:

- `make headless-smoke` — render a smoke PNG via `rudis-headless` to `/tmp/rudis-stage0-smoke.png` (visual UI verification requires opening PNGs at `2560x1440` scale `1.333` by eye)
- `make build-desktop` — release build of `rudis-desktop`
- `make rss` — measure idle RSS of release `rudis-desktop` via `scripts/measure_rss.py`
- `python3 scripts/build_windows.py --self-test` — verify Windows packaging script
- `python3 scripts/build_macos.py --self-test` — verify macOS packaging script
