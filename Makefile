# DIR — checkout path (current directory by default; override for worktrees).
DIR ?= .
TARGET ?= $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),$(DIR)/target)
LIBGL_ALWAYS_SOFTWARE ?= 1
CARGO_BUILD_JOBS ?= 4
RUST_TEST_THREADS ?= 4
SERVER_DB_TEST_THREADS ?= 2
CARGO_LOCK_FILE ?= /tmp/rudis-cargo-build.lock
HAS_FLOCK := $(if $(CI),,$(shell command -v flock >/dev/null 2>&1 && echo 1))
HAS_IONICE := $(if $(CI),,$(shell command -v ionice >/dev/null 2>&1 && echo 1))
CARGO_NICE := nice -n 19 $(if $(HAS_IONICE),ionice -c 3,)

ifneq ($(CI),)
LOCKED_RUN :=
else ifeq ($(RUDIS_CARGO_LOCKED),1)
LOCKED_RUN := env CARGO_BUILD_JOBS=$(CARGO_BUILD_JOBS) RUST_TEST_THREADS=$(RUST_TEST_THREADS) $(CARGO_NICE)
else ifeq ($(HAS_FLOCK),1)
LOCKED_RUN := flock $(CARGO_LOCK_FILE) env RUDIS_CARGO_LOCKED=1 CARGO_BUILD_JOBS=$(CARGO_BUILD_JOBS) RUST_TEST_THREADS=$(RUST_TEST_THREADS) $(CARGO_NICE)
else
LOCKED_RUN := env CARGO_BUILD_JOBS=$(CARGO_BUILD_JOBS) RUST_TEST_THREADS=$(RUST_TEST_THREADS) $(CARGO_NICE)
endif
CARGO_RUN := $(strip $(LOCKED_RUN) cargo)

HOMESRV_DRY_RUN_FLAG = $(if $(filter 1 true yes,$(DRY_RUN)),--dry-run,)

.NOTPARALLEL:
.PHONY: fmt fmt-check check clippy clippy-windows test test-server-db test-db-up test-db-down test-db-status test-db-clean test-e2e-rtc test-e2e-rtc-degraded headless-smoke ci-local build-desktop android-apk rss homesrv-status homesrv-deploy homesrv-restart homesrv-publish-release homesrv-backup homesrv-config

fmt:
	cargo fmt --all --manifest-path $(DIR)/Cargo.toml

fmt-check:
	cargo fmt --all --check --manifest-path $(DIR)/Cargo.toml

check:
	$(CARGO_RUN) check --workspace --all-targets --manifest-path $(DIR)/Cargo.toml

clippy:
	$(CARGO_RUN) clippy --workspace --all-targets --manifest-path $(DIR)/Cargo.toml -- -D clippy::all

clippy-windows:
	@if rustup target list --installed 2>/dev/null | grep -qx 'x86_64-pc-windows-gnu'; then \
		$(CARGO_RUN) clippy --manifest-path $(DIR)/Cargo.toml --target x86_64-pc-windows-gnu --all-targets -p rudis-platform -p rudis-text -p rudis-core -p rudis-ui -p rudis-desktop --no-default-features -- -D clippy::all && \
		$(CARGO_RUN) clippy --manifest-path $(DIR)/Cargo.toml --target x86_64-pc-windows-gnu --all-targets -p rudis-rtc --no-default-features --features screen-capture -- -D clippy::all -D warnings; \
	else \
		echo "WARN: x86_64-pc-windows-gnu target is not installed (run: rustup target add x86_64-pc-windows-gnu); skipped clippy-windows" >&2; \
	fi

test:
	LIBGL_ALWAYS_SOFTWARE=$(LIBGL_ALWAYS_SOFTWARE) $(CARGO_RUN) test --workspace --manifest-path $(DIR)/Cargo.toml

test-db-up:
	"$(DIR)/scripts/test_db.sh" up

test-db-down:
	"$(DIR)/scripts/test_db.sh" down

test-db-status:
	"$(DIR)/scripts/test_db.sh" status

test-db-clean:
	"$(DIR)/scripts/test_db.sh" clean

test-server-db:
	@db_url="$$DATABASE_URL"; \
	if [ -z "$$db_url" ]; then \
		if "$(DIR)/scripts/test_db.sh" is-ready; then \
			db_url="$$("$(DIR)/scripts/test_db.sh" url)"; \
			echo "INFO: using local test Postgres ($$db_url)" >&2; \
		else \
			echo "ERROR: DATABASE_URL is not set and local test Postgres is not running (run: make test-db-up)" >&2; \
			exit 1; \
		fi; \
	fi; \
	DATABASE_URL="$$db_url" HTTP_PROXY= HTTPS_PROXY= ALL_PROXY= http_proxy= https_proxy= all_proxy= NO_PROXY=127.0.0.1,localhost,::1 no_proxy=127.0.0.1,localhost,::1 $(CARGO_RUN) test --manifest-path $(DIR)/Cargo.toml -p rudis-server -- --ignored $(if $(CI),,--test-threads=$(SERVER_DB_TEST_THREADS))

test-e2e-rtc:
	@test -n "$$DATABASE_URL" || (echo "ERROR: DATABASE_URL is not set" >&2; exit 1)
	@test -n "$$LIVEKIT_URL" || test -x "$$LIVEKIT_BIN" || command -v livekit-server >/dev/null 2>&1 || (echo "ERROR: set LIVEKIT_URL, LIVEKIT_BIN, or install livekit-server in PATH" >&2; exit 1)
	$(CARGO_RUN) build --manifest-path $(DIR)/Cargo.toml -p rudis-rtc --bin rudis-media-worker
	HTTP_PROXY= HTTPS_PROXY= ALL_PROXY= http_proxy= https_proxy= all_proxy= NO_PROXY=127.0.0.1,localhost,::1 no_proxy=127.0.0.1,localhost,::1 RUDIS_MEDIA_WORKER_BIN=$(abspath $(TARGET))/debug/rudis-media-worker $(CARGO_RUN) test --manifest-path $(DIR)/Cargo.toml -p rudis-server --features e2e-rtc --test e2e_rtc_call e2e_rtc_video_call_and_cleanup -- --ignored --exact --nocapture --test-threads=1

test-e2e-rtc-degraded:
	DIR=$(abspath $(DIR)) $(DIR)/scripts/run_e2e_rtc_degraded.sh

headless-smoke:
	LIBGL_ALWAYS_SOFTWARE=$(LIBGL_ALWAYS_SOFTWARE) $(CARGO_RUN) run --manifest-path $(DIR)/Cargo.toml -p rudis-headless -- /tmp/rudis-stage0-smoke.png

ci-local: fmt-check check clippy clippy-windows test headless-smoke
	@if [ -n "$$DATABASE_URL" ] || "$(DIR)/scripts/test_db.sh" is-ready; then \
		$(MAKE) -f $(firstword $(MAKEFILE_LIST)) DIR=$(DIR) test-server-db; \
	else \
		echo "WARN: DATABASE_URL is unset and local test Postgres is not running; skipped make test-server-db (run: make test-db-up; always runs on Linux CI)" >&2; \
	fi
	python3 $(DIR)/scripts/build_macos.py --self-test
	python3 $(DIR)/scripts/build_windows.py --self-test
	python3 $(DIR)/scripts/build_manifest.py --self-test
	python3 $(DIR)/scripts/homesrv_deploy.py --self-test
	@if [ -f "$(DIR)/scripts/test_homesrv_ops.py" ]; then \
		python3 -m unittest discover -s "$(DIR)/scripts" -p "test_homesrv_ops.py"; \
	else \
		echo "WARN: $(DIR)/scripts/test_homesrv_ops.py not found; skipped unittest" >&2; \
	fi

homesrv-status:
	python3 $(DIR)/scripts/homesrv_deploy.py status $(HOMESRV_DRY_RUN_FLAG) $(ARGS)

homesrv-deploy:
	python3 $(DIR)/scripts/homesrv_deploy.py deploy $(HOMESRV_DRY_RUN_FLAG) $(ARGS)

homesrv-restart:
	python3 $(DIR)/scripts/homesrv_deploy.py restart $(HOMESRV_DRY_RUN_FLAG) $(ARGS)

homesrv-publish-release:
	python3 $(DIR)/scripts/homesrv_deploy.py publish-release $(HOMESRV_DRY_RUN_FLAG) $(ARGS)

homesrv-backup:
	python3 $(DIR)/scripts/homesrv_deploy.py backup $(HOMESRV_DRY_RUN_FLAG) $(ARGS)

homesrv-config:
	python3 $(DIR)/scripts/homesrv_deploy.py config $(HOMESRV_DRY_RUN_FLAG) $(ARGS)

build-desktop:
	$(CARGO_RUN) build --release --manifest-path $(DIR)/Cargo.toml -p rudis-desktop -p rudis-rtc --bin rudis-desktop --bin rudis-media-worker

android-apk:
	$(LOCKED_RUN) env -u RUSTFLAGS "$(DIR)/android/build.sh"

rss:
	python3 $(DIR)/scripts/measure_rss.py $(TARGET)/release/rudis-desktop
