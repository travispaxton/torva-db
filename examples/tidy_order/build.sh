#!/bin/sh
set -e
cd "$(dirname "$0")"

target=${CARGO_TARGET_DIR:-rust/target}
cargo build --release --target wasm32-unknown-unknown --manifest-path rust/Cargo.toml
wasm-tools component new "$target/wasm32-unknown-unknown/release/tidy_order.wasm" \
    -o rust/tidy_order.wasm

uv run tvc torva/tidy_order.py --wit torva/orders.wit -o torva/tidy_order.wasm
