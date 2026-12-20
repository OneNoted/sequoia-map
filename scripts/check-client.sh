#!/usr/bin/env bash
set -euo pipefail

packages=(--locked -p sequoia-client -p sequoia-claims-client -p sequoia-browser-map -p sequoia-map-engine)
if [[ ${1:-} == --prepare ]]; then
  cargo check "${packages[@]}" --target wasm32-unknown-unknown
  cargo test "${packages[@]}" --no-run
else
  cargo fmt --all --check
  cargo clippy "${packages[@]}" --target wasm32-unknown-unknown -- -D warnings
  cargo test "${packages[@]}"
fi
