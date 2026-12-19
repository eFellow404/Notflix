#!/usr/bin/env bash
set -euo pipefail

export PATH="/home/lucash/.cargo/bin:$PATH"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

cargo build --target wasm32-unknown-unknown --release -p notflix-wasm --offline
mkdir -p static/wasm
wasm-bindgen \
  --target web \
  --no-typescript \
  --out-dir static/wasm \
  --out-name notflix_wasm \
  target/wasm32-unknown-unknown/release/notflix_wasm.wasm

ls -lh static/wasm/notflix_wasm.js static/wasm/notflix_wasm_bg.wasm
