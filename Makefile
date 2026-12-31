# DIR — checkout path (current directory by default; override for worktrees).
DIR ?= .
TARGET ?= $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),$(DIR)/target)
LIBGL_ALWAYS_SOFTWARE ?= 1

.NOTPARALLEL:
.PHONY: fmt fmt-check check clippy clippy-windows test test-server-db test-e2e-rtc test-e2e-rtc-degraded headless-smoke ci-local build-desktop rss

fmt:
	cargo fmt --all --manifest-path $(DIR)/Cargo.toml

fmt-check:
	cargo fmt --all --check --manifest-path $(DIR)/Cargo.toml

check:
	cargo check --workspace --all-targets --manifest-path $(DIR)/Cargo.toml

clippy:
	cargo clippy --workspace --all-targets --manifest-path $(DIR)/Cargo.toml -- -D clippy::all

clippy-windows:
	@if rustup target list --installed 2>/dev/null | grep -qx 'x86_64-pc-windows-gnu'; then \
		cargo clippy --manifest-path $(DIR)/Cargo.toml --target x86_64-pc-windows-gnu --all-targets -p rudis-platform -p rudis-text -p rudis-core -p rudis-ui -p rudis-desktop --no-default-features -- -D clippy::all; \
	else \
		echo "WARN: x86_64-pc-windows-gnu target is not installed (run: rustup target add x86_64-pc-windows-gnu); skipped clippy-windows" >&2; \
	fi

test:
	LIBGL_ALWAYS_SOFTWARE=$(LIBGL_ALWAYS_SOFTWARE) cargo test --workspace --manifest-path $(DIR)/Cargo.toml

test-server-db:
	@test -n "$$DATABASE_URL" || (echo "ERROR: DATABASE_URL is not set" >&2; exit 1)
	HTTP_PROXY= HTTPS_PROXY= ALL_PROXY= http_proxy= https_proxy= all_proxy= NO_PROXY=127.0.0.1,localhost,::1 no_proxy=127.0.0.1,localhost,::1 cargo test --manifest-path $(DIR)/Cargo.toml -p rudis-server -- --ignored

test-e2e-rtc:
	@test -n "$$DATABASE_URL" || (echo "ERROR: DATABASE_URL is not set" >&2; exit 1)
	@test -n "$$LIVEKIT_URL" || test -x "$$LIVEKIT_BIN" || command -v livekit-server >/dev/null 2>&1 || (echo "ERROR: set LIVEKIT_URL, LIVEKIT_BIN, or install livekit-server in PATH" >&2; exit 1)
	cargo build --manifest-path $(DIR)/Cargo.toml -p rudis-rtc --bin rudis-media-worker
	HTTP_PROXY= HTTPS_PROXY= ALL_PROXY= http_proxy= https_proxy= all_proxy= NO_PROXY=127.0.0.1,localhost,::1 no_proxy=127.0.0.1,localhost,::1 RUDIS_MEDIA_WORKER_BIN=$(abspath $(TARGET))/debug/rudis-media-worker cargo test --manifest-path $(DIR)/Cargo.toml -p rudis-server --features e2e-rtc --test e2e_rtc_call e2e_rtc_video_call_and_cleanup -- --ignored --exact --nocapture --test-threads=1

test-e2e-rtc-degraded:
	DIR=$(abspath $(DIR)) $(DIR)/scripts/run_e2e_rtc_degraded.sh

headless-smoke:
	LIBGL_ALWAYS_SOFTWARE=$(LIBGL_ALWAYS_SOFTWARE) cargo run --manifest-path $(DIR)/Cargo.toml -p rudis-headless -- /tmp/rudis-stage0-smoke.png

ci-local: fmt-check check clippy clippy-windows test headless-smoke
	@if [ -n "$$DATABASE_URL" ]; then \
		$(MAKE) -f $(firstword $(MAKEFILE_LIST)) DIR=$(DIR) test-server-db; \
	else \
		echo "WARN: DATABASE_URL is unset; skipped make test-server-db (always runs on Linux CI)" >&2; \
	fi
	python3 $(DIR)/scripts/build_macos.py --self-test
	python3 $(DIR)/scripts/build_windows.py --self-test

build-desktop:
	cargo build --release --manifest-path $(DIR)/Cargo.toml -p rudis-desktop -p rudis-rtc --bin rudis-desktop --bin rudis-media-worker

rss:
	python3 $(DIR)/scripts/measure_rss.py $(TARGET)/release/rudis-desktop
