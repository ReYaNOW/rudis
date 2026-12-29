# DIR — checkout path (current directory by default; override for worktrees).
DIR ?= .
TARGET ?= $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),$(DIR)/target)

.PHONY: fmt fmt-check check clippy test headless-smoke build-desktop rss

fmt:
	cargo fmt --all --manifest-path $(DIR)/Cargo.toml

fmt-check:
	cargo fmt --all --check --manifest-path $(DIR)/Cargo.toml

check:
	cargo check --workspace --all-targets --manifest-path $(DIR)/Cargo.toml

clippy:
	cargo clippy --workspace --all-targets --manifest-path $(DIR)/Cargo.toml

test:
	cargo test --workspace --manifest-path $(DIR)/Cargo.toml

headless-smoke:
	cargo run --manifest-path $(DIR)/Cargo.toml -p rudis-headless -- /tmp/rudis-stage0-smoke.png

build-desktop:
	cargo build --release --manifest-path $(DIR)/Cargo.toml -p rudis-desktop

rss:
	python3 $(DIR)/scripts/measure_rss.py $(TARGET)/release/rudis-desktop
