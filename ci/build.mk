# Trial for #1137: runs in the builder, with the workspace as /build and the commit in
# /build/source, and builds trial/ in place of kwin-mcp and its tests.
SHELL := /usr/bin/bash
.SHELLFLAGS := -euo pipefail -c
export CARGO_HOME := /build/cargo
export CARGO_TARGET_DIR := /build/target
export CARGO_TERM_COLOR := never
to := /build/programs

.PHONY: programs check
programs:
	cargo build --manifest-path trial/Cargo.toml
	mkdir -p $(to)/tests $(to)/source
	cp /build/target/debug/key_trial $(to)/tests/
	cp trial/72-kwin-mcp-key.rules $(to)/source/
	for run in 1 2 3 4 5; do echo "key_trial::chrome_$$run"; echo "key_trial::firefox_$$run"; done > /build/cases

check:
	cargo clippy --manifest-path trial/Cargo.toml
