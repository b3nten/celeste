#!/bin/sh
# Launch chat with WebRTC AEC via PipeWire-Pulse or PulseAudio. Requires
# pactl and the ALSA pulse plugin. Run from the workspace root with chat flags.
set -eu
bin=${CELESTE_VOICE_BIN:-target/debug/celeste-voice}
test -x "$bin" || { echo "Build $bin with --features local first" >&2; exit 1; }
command -v pactl >/dev/null || { echo 'Install pactl to use echo cancellation' >&2; exit 1; }

# Resolve both physical endpoints before creating the virtual pair.
input=$(pactl get-default-source)
output=$(pactl get-default-sink)
source=celeste_mic_$$
sink=celeste_speaker_$$
tmp=$(mktemp -d "${TMPDIR:-/tmp}/celeste-aec.XXXXXX")
module=
child=
cleanup() {
    trap - EXIT INT TERM HUP
    if [ -n "$child" ]; then
        kill -TERM "$child" 2>/dev/null || :
        wait "$child" 2>/dev/null || :
    fi
    if [ -n "$module" ]; then pactl unload-module "$module" || :; fi
    rm -rf -- "$tmp"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP
module=$(pactl load-module module-echo-cancel aec_method=webrtc \
    source_master="$input" sink_master="$output" source_name="$source" sink_name="$sink")
wait_for() {
    left=50
    until pactl list short "$1" | awk -v name="$2" '$2 == name { found=1 } END { exit !found }'; do
        left=$((left - 1))
        if [ "$left" -eq 0 ]; then echo "Missing AEC device: $2" >&2; exit 1; fi
        sleep 0.1
    done
}
wait_for sources "$source"
wait_for sinks "$sink"

# CPAL opens ALSA's "default" PCM on Linux. Override it for this child only;
# sending the TTS to the paired sink is what supplies the echo reference.
cat >"$tmp/asound.conf" <<EOF
pcm.!default {
    type asym
    playback.pcm { type pulse device "$sink" }
    capture.pcm { type pulse device "$source" }
}
ctl.!default { type pulse }
EOF
echo "WebRTC echo cancellation: $input / $output" >&2
ALSA_CONFIG_PATH="${ALSA_CONFIG_PATH:-/usr/share/alsa/alsa.conf}:$tmp/asound.conf" \
PULSE_SOURCE="$source" PULSE_SINK="$sink" \
    "$bin" chat --audio raw "$@" <&0 &
child=$!
status=0
wait "$child" || status=$?
child=
exit "$status"
