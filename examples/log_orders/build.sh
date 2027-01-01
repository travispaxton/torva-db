#!/bin/sh
set -e
cd "$(dirname "$0")"

target=${CARGO_TARGET_DIR:-rust/target}
cargo build --release --target wasm32-unknown-unknown --manifest-path rust/Cargo.toml
wasm-tools component new "$target/wasm32-unknown-unknown/release/log_orders.wasm" \
    -o rust/log_orders.wasm

uv run tvc torva/log_orders.py --wit ../orders.wit -o torva/log_orders.wasm
