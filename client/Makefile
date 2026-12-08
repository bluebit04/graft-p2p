HOST := $(shell rustc -vV | sed -n 's/^host: //p')
ROOT := $(abspath ..)
BIN_DIR := src-tauri/binaries

.PHONY: sidecar check-ui dev

# Linux/NVIDIA/Wayland: baked into the binary too; export here for child tools.
export __NV_DISABLE_EXPLICIT_SYNC ?= 1

sidecar:
	cargo build --release -p graft --manifest-path $(ROOT)/Cargo.toml
	mkdir -p $(BIN_DIR)
	cp -f $(ROOT)/target/release/graft $(BIN_DIR)/graft
	cp -f $(ROOT)/target/release/graft $(BIN_DIR)/graft-$(HOST)

check-ui:
	npm run build

# Usage: make dev
# Fallback if Error 71 persists: WEBKIT_DISABLE_DMABUF_RENDERER=1 make dev
dev: sidecar
	npm run tauri dev
