#!/usr/bin/env bash
# Prove the platform-neutral crates still build for Linux; nothing else would catch a macOS-only
# call in core.
# A container, not `rustup target add`, because rusqlite's `bundled` SQLite needs a real Linux
# toolchain.
# First run is slow; registry and target are cached in volumes.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
IMAGE="${CXTASKS_LINUX_IMAGE:-rust:1-bookworm}"

exec docker run --rm \
  -v "$REPO":/repo \
  -v cxtasks-linux-target:/target \
  -v cxtasks-linux-registry:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target \
  -w /repo \
  "$IMAGE" \
  cargo check -p cxtasks-core -p cxtasks-server --all-targets --locked "$@"
