#!/bin/sh
set -e
cd "$(dirname "$0")"

for name in trigger after_trigger typed_trigger insert_trigger class class_trigger; do
    target=${CARGO_TARGET_DIR:-$name/target}
    cargo build --release --target wasm32-unknown-unknown --manifest-path $name/Cargo.toml
    wasm-tools component new "$target/wasm32-unknown-unknown/release/$name.wasm" \
        -o $name/trigger.wasm
done
