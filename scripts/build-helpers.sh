#!/usr/bin/env bash
# Build cxtasks-mcp / cxtasks-runner and stage them for Tauri's `externalBin`: since they moved to
# `cxtasks-core`, Tauri no longer bundles them by itself (gotcha #5).
# `externalBin` resolves `<path>-<target-triple>` and strips the triple when copying to
# Contents/MacOS/.
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO"

TRIPLE="$(rustc -vV | awk '/^host:/{print $2}')"
OUT="$REPO/src-tauri/binaries"
mkdir -p "$OUT"

cargo build --release -p cxtasks-core --bin cxtasks-mcp --bin cxtasks-runner

for b in cxtasks-mcp cxtasks-runner; do
  src="$REPO/target/release/$b"
  [ -f "$src" ] || { echo "missing $src" >&2; exit 1; }

  # Guard gotcha #35: an embedded __info_plist would make any notification abort these binaries.
  if otool -l "$src" | grep -q __info_plist; then
    echo "REFUSING: $b carries an embedded __info_plist (gotcha #35)" >&2
    exit 1
  fi

  cp -f "$src" "$OUT/$b-$TRIPLE"
done

echo "staged cxtasks-mcp / cxtasks-runner for $TRIPLE"
