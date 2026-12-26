#!/bin/sh
# Optional local TTS packs, separate from the default speech model install.
set -eu
root=${1:-target/voice-models}
mkdir -p "$root"
cd "$root"
fetch() {
    file=$1.tar.bz2
    if [ ! -f "$file" ]; then
        curl -fsSL --retry 2 -o "$file.part" "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/$file"
        printf '%s  %s\n' "$2" "$file.part" | shasum -a 256 -c -
        mv "$file.part" "$file"
    else
        printf '%s  %s\n' "$2" "$file" | shasum -a 256 -c -
    fi
    tar xjf "$file"
}
fetch sherpa-onnx-pocket-tts-int8-2026-01-26 f4da7c7bd465f7b91e89191487fe90504396a51d6f0bcf94d0787633e2657293
fetch kitten-mini-en-v0_8 518f9b130320f690d5b5476df77bde4215fca67773cda16710318e5081234b9d
fetch kokoro-int8-multi-lang-v1_1 259c9c8bc906d6078e4e0570421885dabb68b539c2f970fcbb890a58eeaf3e9c
