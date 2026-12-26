#!/bin/sh
# Run from the workspace root. Keep model downloads out of the source tree.
set -eu
server_only=false
smart_only=false
case ${1:-} in
    --server) server_only=true; shift ;;
    --smart-turn) smart_only=true; shift ;;
esac
root=${1:-target/voice-models}
mkdir -p "$root"
cd "$root"
smart_turn() {
    model=smart-turn-v3.2-cpu.onnx
    revision=f766f81d3cfdf7737ac64aad813d91bbfd56bf93
    hash=2bb026316b14a660486a75b1733cd3fbab8c2fd0314dc9af7be49f8cca967e4f
    if [ -f "$model" ]; then
        printf '%s  %s\n' "$hash" "$model" | shasum -a 256 -c -
    else
        tmp=$(mktemp "${model}.XXXXXX")
        trap 'rm -f "$tmp"' EXIT
        if [ -n "${CELESTE_MODEL_CACHE:-}" ] && [ -f "$CELESTE_MODEL_CACHE/$model" ]; then
            cp "$CELESTE_MODEL_CACHE/$model" "$tmp"
        else
            curl -fL --retry 2 -o "$tmp" "https://huggingface.co/pipecat-ai/smart-turn-v3/resolve/$revision/$model"
        fi
        printf '%s  %s\n' "$hash" "$tmp" | shasum -a 256 -c -
        mv "$tmp" "$model"
    fi
}
smart_turn
if [ "$smart_only" = true ]; then exit 0; fi
fetch() {
    file=${1##*/}
    if [ ! -f "$file" ] && [ -n "${CELESTE_MODEL_CACHE:-}" ] && [ -f "$CELESTE_MODEL_CACHE/$file" ]; then
        file=$CELESTE_MODEL_CACHE/$file
    fi
    if [ ! -f "$file" ]; then
        curl -fL --retry 2 -o "$file.part" "https://github.com/k2-fsa/sherpa-onnx/releases/download/$1"
        mv "$file.part" "$file"
    fi
    printf '%s  %s\n' "$2" "$file" | shasum -a 256 -c -
    case "$file" in
        *.tar.bz2) tar xjf "$file" ;;
        */*) cp "$file" "${file##*/}" ;;
    esac
}
fetch asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2 a2bc508667e1016024d4a335627c1f3d866a0b9e70a2279fed299b18e756e3d1
fetch asr-models/silero_vad.onnx 9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6
fetch tts-models/sherpa-onnx-supertonic-3-tts-int8-2026-05-11.tar.bz2 82fa96f91c4ef8abaae3a14a3f4153facf88bed821d1f7331cec2700f432c427
if [ "$server_only" = true ]; then exit 0; fi
fetch asr-models/sherpa-onnx-streaming-zipformer-en-2023-06-26.tar.bz2 639e25b578e9e997131402199419c13a941f8e4e198e2da1ce57dbf5cf401282
fetch tts-models/lexicon-en-us.txt 8b67ae549a465eee78f92ecb74644ad90c3c58ce65f19c68baf85878a10ef73a
fetch tts-models/kokoro-en-v0_19.tar.bz2 912804855a04745fa77a30be545b3f9a5d15c4d66db00b88cbcd4921df605ac7
