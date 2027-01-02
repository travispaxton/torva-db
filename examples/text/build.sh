#!/bin/sh
set -e
cd "$(dirname "$0")"

uv run tvc text.py -o text.wasm
