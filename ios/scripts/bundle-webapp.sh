#!/bin/bash
# Xcode build phase: copy webapp/ into the app bundle as web/. Rebuilds the
# wasm engine (webapp/build.sh) when webapp/pkg is missing or older than the
# Rust crates it is built from.
set -euo pipefail

repo=$(cd "$SRCROOT/.." && pwd)
web=$repo/webapp
wasm=$web/pkg/canlog_bg.wasm
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"

if [[ ! -f $wasm ]] || [[ -n $(find "$repo/crates/canlog-wasm" "$repo/crates/canlog-dbc" "$repo/crates/canlog-analysis" \
    -newer "$wasm" -type f \( -name '*.rs' -o -name Cargo.toml \) -print -quit) ]]; then
  echo "building the wasm engine (webapp/build.sh)"
  if ! command -v wasm-pack >/dev/null; then
    echo "error: webapp/pkg is missing or stale and wasm-pack is not installed (cargo install wasm-pack)" >&2
    exit 1
  fi
  "$web/build.sh"
fi

dest="$TARGET_BUILD_DIR/$UNLOCALIZED_RESOURCES_FOLDER_PATH/web"
mkdir -p "$dest"
# no service worker in the app: the files are local already
rsync -a --delete --exclude build.sh --exclude sw.js --exclude '.*' "$web/" "$dest/"
