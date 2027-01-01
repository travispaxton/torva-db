#!/bin/sh
set -e
cd "$(dirname "$0")"

uv run tvc torva/check_avatar.py --wit torva/users.wit -o torva/check_avatar.wasm
