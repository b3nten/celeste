#!/bin/sh
set -eu
cd "$(dirname "$0")"
case "$*" in
    '') cargo build --release -p celeste ;;
    --voice)
        cargo build --release -p celeste --features voice
        # An installed daemon cannot rely on the checkout or Cargo's target directory.
        models=${XDG_CONFIG_HOME:-$HOME/.config}/celeste/voice-models
        CELESTE_MODEL_CACHE="$PWD/target/voice-models" sh crates/celeste-voice/models.sh --server "$models"
        ;;
    *) echo 'Usage: ./install.sh [--voice]' >&2; exit 2 ;;
esac
mkdir -p "$HOME/.bin"
bin=$HOME/.bin/celeste
if [ -d "$bin" ]; then echo "$bin is a directory" >&2; exit 1; fi
tmp=$(mktemp "$HOME/.bin/.celeste.XXXXXX")
trap 'rm -f "$tmp"' EXIT
install -m 755 target/release/celeste "$tmp"
mv -f "$tmp" "$bin"
"$bin" server down
if [ "${1:-}" = --voice ]; then "$bin" server up; fi
echo installed
