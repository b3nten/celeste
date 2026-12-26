#!/bin/sh
# Apple's linker signature doesn't bind the embedded microphone usage description.
set -eu
cd "$(dirname "$0")/../.."
case ${1:-local} in
    local) name=celeste-voice; feature=local ;;
    demo) name=celeste-voice-demo; feature=demo ;;
    *) echo 'Usage: build-macos.sh [local|demo]' >&2; exit 2 ;;
esac
cargo build -p celeste-voice --features "$feature" --bin "$name" --target-dir target
bin=target/debug/$name
# Cargo may hard-link the binary to its cache. Sign a separate inode.
tmp=$(mktemp -d target/debug/voice-sign.XXXXXX)
trap 'rm -rf "$tmp"' EXIT
cp "$bin" "$tmp/$name"
codesign --force --sign - "$tmp/$name"
codesign --verify --strict -R='info[NSMicrophoneUsageDescription] exists' "$tmp/$name"
mv -f "$tmp/$name" "$bin"
