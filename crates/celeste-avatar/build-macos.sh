#!/bin/sh
# Build the Bevy avatar demo and sign a separate copy so macOS TCC can attribute
# microphone access to it instead of the terminal host. Run from the workspace root.
set -eu
cd "$(dirname "$0")/../.."
cargo build -p celeste-avatar --features bevy --bin celeste-avatar --target-dir target
bin=target/debug/celeste-avatar
tmp=$(mktemp -d target/debug/avatar-sign.XXXXXX)
trap 'rm -rf "$tmp"' EXIT
cp "$bin" "$tmp/celeste-avatar"
codesign --force --sign - "$tmp/celeste-avatar"
codesign --verify --strict -R='info[NSMicrophoneUsageDescription] exists' "$tmp/celeste-avatar"
mv -f "$tmp/celeste-avatar" "$bin"
