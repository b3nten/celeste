# celeste-voice

## Server-backed demo

Run from the workspace root. The demo has no model or voice selectors. It talks to the regular local Celeste daemon, not a second server. The daemon loads the speech models on first use, shares them across up to four concurrent connections, and keeps separate turn detection and agent history per socket. No raw audio or conversation is saved to the session database.

```sh
# Once, including Smart Turn v3.2 (~627 MB total download):
sh crates/celeste-voice/models.sh --server
cargo build -p celeste --features voice
# macOS: sign the microphone client each time it's rebuilt
sh crates/celeste-voice/build-macos.sh demo
# Linux instead: cargo build -p celeste-voice --features demo --bin celeste-voice-demo
```

For an installed server, `./install.sh --voice` builds the voice-enabled release, installs the fixed packs in the configuration directory (reusing verified downloads from `target/voice-models`), and restarts the daemon. Finish active work first. Plain `./install.sh` installs a non-voice build and stops the daemon. The demo does not autostart the daemon.

For development, start the voice-enabled daemon in a separate terminal. If a non-voice build is already running, finish any active work before stopping it with `target/debug/celeste server down`. Use the voice-enabled binary below instead of a previously installed `celeste`. Set `FIREWORKS_API_KEY` in the daemon environment or register `fireworks-ai` via the provider CLI. The demo uses the default `accounts/fireworks/routers/deepseek-v4p1-flash-1214-ultrafast` router and requests **low** reasoning. Compare with `--reasoning off --timings` on the same prompt. This is a demo preference, not a change to the SDK default. The standalone `celeste-voice chat` harness still uses Off.

```sh
target/debug/celeste server run
```

In a second terminal:

```sh
# For search, register a DeepSeek key once if not already configured:
target/debug/celeste provider add deepseek
target/debug/celeste-voice-demo --web
```

The demo prints the actual tools on connection. `--web` opts into server-reviewed `web_fetch` for public URLs and, with a registered DeepSeek key, `web_search` and DeepSeek-backed fetch. Changes take effect on reconnect. The stateless reviewer must allow each call; a denial, request for human confirmation, or unavailable reviewer fails closed. Tool events indicate a request, not proof of success. Omit both `--web` and `--notes` for no tools. There is no filesystem, shell, worker or editor access. The mic streams to localhost, transcripts and model context go to Fireworks, and web queries/URLs can leave the machine and incur costs. Use `--meter` for levels or `--audio raw` for headphones. Ctrl-C disconnects and discards conversation state.

The server looks in `voice-models` under its Celeste configuration directory, then in `target/voice-models` beside development builds. For an installed daemon use `sh crates/celeste-voice/models.sh --server /path/to/config/voice-models`. The demo client needs neither model files nor Sherpa. It uses `celeste-client` with the optional `audio` feature, which uses `celeste-audio` for device I/O, native macOS echo cancellation, playback markers and streaming Rust sample-rate conversion. Embedding macOS apps must provide `NSMicrophoneUsageDescription` and be signed appropriately.

### Local notes demo

```sh
target/debug/celeste-voice-demo --notes --web --timings
```

Ask “Make a note to test interruption handling”, then “List my notes” and “Delete note one”. The client executes `create_note`, `list_notes` and `delete_note` in memory. Notes disappear when the demo exits, but the transcripts and tool results (including note text) are sent to the model. `--web` is independent and optional.

### Speech rendering

The default assistant shares [Celeste’s persona](../../assets/persona.md) with workspace chat. To adjust it locally, append preferences in `persona.md` in the Celeste config directory. Copy [the spoken style](../../assets/voice.md) to `voice.md` in that directory to edit delivery independently. Reconnect the demo after editing; no rebuild is needed. The prompt encourages conversational pacing, direct answers and genuine questions, while allowing detailed answers when requested. Spoken style is added only for audio output. It doesn't replace an application's own instructions.

Model text streams unchanged to the transcript. A separate renderer prepares the TTS input before phrase chunking. For example, `**API**: 12ms.` becomes `A P I: 12 milliseconds.` It reads Markdown link labels instead of destinations, shortens common bare HTTP(S) URLs to the host, and refers to the transcript instead of reciting fenced code blocks. These are English heuristics, not a full Markdown parser or a privacy filter. `assistant.speak(...)` skips the renderer; its text is still chunked and pronounced by the synthesizer. The standalone model harness remains a separate baseline.

After restarting the updated server, run `target/debug/celeste-voice-demo --timings`. Try “How do I make chocolate?” followed by “Give me the full recipe.” Then ask “Repeat exactly: the API took 120ms at 44.1kHz.” Compare the printed units with the spoken version. Check that the opener still sounds natural and that interrupting a longer response still works.

### Wire contract

`Client::realtime(RealtimeOptions { audio_input: true, audio_output: true, ..Default::default() })` performs the authenticated loopback upgrade and `Open`/`Ready` handshake at `/v1/realtime`. The demo uses `Client::assistant().voice()` and `start_audio_with()` to manage that connection and the devices automatically. Legacy `StartTracked` and `Start` (no tracking) remain supported without extended metrics. Split the connection and upload 512-sample 16 kHz mono frames concurrently with reading `VoiceEvent`s. JSON controls and the binary PCM16 little-endian codecs live in `celeste_protocol::voice`. Output is mono 44.1 kHz with a u64 little-endian response ID preceding each frame. `SpeechStarted` stops local playback even if the server already sent `Done` (end of transmission, not playback). Discard interrupted IDs. See [architecture decisions](../../docs/conversations.md) for deferred features.

In tracked mode, `SegmentEnd { id, segment }` follows each phrase's PCM. Return `Played { id, segment }` in order, starting at 1 per response, **only after** the audio callback has rendered the entire segment. If audio was dropped, do not acknowledge that or subsequent segments of the response. The server ignores duplicate and stale acknowledgements and rejects gaps. It tracks playback past `Done`. On interruption, the next model request includes a labelled note identifying only the confirmed prefix. The original assistant messages and tool results stay intact. Device rendering is an estimate of delivery, not proof the user heard the audio.

Run `target/debug/celeste-voice-demo --web --timings` for a consolidated report after playback drains or is interrupted. Endpoint latency estimates trailing samples after Silero’s detected speech segment, not physical microphone latency. Server milestones are relative to response start; web tool durations include approval review. Synthesis queue time includes waiting behind earlier phrases and for the shared model lock. RTF is inference time divided by generated audio duration. Client callback timing and end-of-speech to playback are estimates. Underruns indicate starvation during expected output, not proof of an audible gap. Rebuild the server and demo together when switching to `Open`.

For a text-only example of client tools, run `cargo run -p celeste-client --example realtime` against a current daemon. This sends two questions and a synthetic editor selection to the configured Fireworks model (billable); no voice feature or microphone is required.

The hardware-free loopback test uses the full `models.sh` packs (including the prerecorded WAV), a temporary server and a scripted model: `cargo test -p celeste-server --features voice --test voice -- --ignored`.

## Standalone developer harness

English speech probes and experimental Fireworks voice chat. Run from the workspace root on Apple Silicon macOS:

```sh
sh crates/celeste-voice/models.sh
sh crates/celeste-voice/build-macos.sh
target/debug/celeste-voice listen --silence-ms 400
target/debug/celeste-voice speak --voice 0 --speed 1.0 'Hello, how are you?'
```

On macOS, use the build script after source changes. It signs the executable locally and verifies the microphone usage description. A plain Cargo rebuild can replace the signed binary. Use `listen --meter` to inspect input levels.

The opt-in feature links Sherpa ONNX statically; its build script downloads a platform archive on first build. The setup script fetches and checks Silero, Parakeet TDT 0.6B v3 INT8, streaming English Zipformer, Supertonic 3, Kokoro English v0.19 and its pronunciation lexicon (~1.26 GB download, ~2.7 GB including archives). The default `target/voice-models` is removed by `cargo clean`. To keep models elsewhere, pass a directory to the script and use `celeste-voice --models DIR listen` or `speak`.

`listen` uses the default mic (grant your terminal microphone access). `listen` and `chat` default to local Parakeet, which transcribes once Silero detects a pause. Use `--stt zipformer` with either command for streaming recognition (`listen` prints provisional text prefixed with `…` to stderr). `listen --compare` runs both on the same audio, printing Zipformer’s result and finalization time to stderr, then Parakeet’s full decode time to stderr and final text to stdout. Zipformer does most work during speech, so its finalization time is not total compute time. Ctrl-C stops capture. `speak` synthesizes the complete text before playback and reports synthesis time excluding model load, device startup and playback. RTF below 1 means synthesis was faster than playback. No audio is saved or uploaded.

For a local comparison, add `--stream` to `speak`. It uses the same policy as server voice chat: start at the first natural pause after at least 32 characters and four words, with an 84-character fallback. Subsequent chunks can span up to 180 characters. Short replies flush when generation ends. Text preceding a tool call is flushed separately. First playback measures through the first output callback, not hardware latency. Listen for gaps or unnatural sentence breaks.

With `FIREWORKS_API_KEY` set, run `target/debug/celeste-voice chat`. Audio stays local, but final transcripts and the last 12 completed exchanges are sent to Fireworks. `chat` keeps the input and playback streams open across turns. Speech detection interrupts playback and cancels the model request; interrupted turns are not saved. Time to first text and first playback are measured from transcript finalization, excluding silence detection. `--model` overrides the Fireworks router ID.

### Smart Turn endpointing

The voice server and `listen --smart-turn` use the same pause policy. Speech onset still interrupts immediately. A pause first triggers local classification, not a model request. The server shares a classifier across connections and isolates audio and turn state per listener. `--timings` shows the final completion probability, classifier time (including lock wait), continuations and completion reason. If the pack fails to load, the server reports `Silero fallback` in timings and uses the prior 400 ms policy. A runtime classification error accepts the current Silero endpoint rather than losing the turn. Restart after adding a missing pack.

Use `listen --smart-turn` to test the classifier without starting a server or contacting an LLM. Regular `listen` and standalone `chat` retain their original Silero defaults. The server and full setup scripts include [Pipecat Smart Turn v3.2 CPU](https://huggingface.co/pipecat-ai/smart-turn-v3) (BSD-2-Clause, 8.7 MB, pinned revision and SHA-256). To add just the classifier to existing packs:

```sh
sh crates/celeste-voice/models.sh --smart-turn
sh crates/celeste-voice/build-macos.sh
target/debug/celeste-voice listen --smart-turn --audio native
# A more patient comparison, with a longer upper bound on silence:
target/debug/celeste-voice listen --smart-turn --audio native --turn-threshold 0.85 --turn-timeout-ms 2500
```

Linux: build the `local` binary as below and omit `--audio native`. For a custom model root pass it after `--smart-turn` in the setup script and use `--models DIR` before `listen`. The diagnostic requires Parakeet and cannot be combined with `--probe` or `--compare`.

Silero first detects a pause (`--silence-ms`, default 300 with Smart Turn). Smart Turn scores the last eight seconds of the current turn, left-padding shorter input and trimming samples after the Silero segment. A score at or above `--turn-threshold` (default 0.70) commits the turn. Otherwise the listener keeps the audio and waits. If you resume, the next pause is scored with the preceding context. A timeout (`--turn-timeout-ms`, default 2000 **total** ms of silence) or a 30-second buffer limit forces a final transcript. Parakeet runs once per committed turn, after classification, not concurrently in this diagnostic. A higher threshold waits more often but can delay complete questions.

Try a short question, a one-second thinking pause mid-request, and a trailing thought followed by silence. Look for `incomplete` → `Speech resumed` → one transcript on the second test. Keep the score and decision for false starts or unnecessary waits. Debug feature extraction is slower than release. To run the hardware-free model-backed tests use `cargo test --release -p celeste-voice --features smart-turn --lib turn:: -- --include-ignored --nocapture` with the full development packs installed. The `smart-turn` feature uses `rustfft` and `ort`/`ort-sys` with Sherpa’s static ONNX Runtime; it is included by `local` and the server’s `voice` feature, not the demo client.

## Speakerphone and echo cancellation

On macOS, `chat` defaults to native echo cancellation. Select the MacBook mic and speakers as the default devices, then run:

```sh
target/debug/celeste-voice chat --audio native --meter
```

This sends both playback and microphone audio through one Apple VoiceProcessingIO unit. `--meter` reports mic levels after processing and marks intervals that included playback. Start at moderate volume. Check that a long answer doesn't interrupt itself, then interrupt it out loud. No silent fallback: if the unit cannot start, use headphones and `--audio raw` (the default outside macOS). `listen` defaults to raw capture. To diagnose a missing turn, run `target/debug/celeste-voice listen --audio native --probe` and say a short sentence followed by silence. This compares the usual Silero boundaries with a six-second Parakeet decode from the same in-memory audio, without saving or uploading it. Repeat with `--audio raw` for a control. `--meter` logs speech start/end, peak and RMS; `--vad-threshold` adjusts onset sensitivity (default 0.55).

Linux (experimental): build with `cargo build -p celeste-voice --features local` and the ALSA development package installed. Use PipeWire-Pulse or PulseAudio with WebRTC `module-echo-cancel`, `pactl` and the ALSA Pulse plugin. With the physical devices selected as defaults, run from the workspace root:

```sh
sh crates/celeste-voice/linux-aec.sh --meter
```

The launcher starts `chat --audio raw` with a temporary paired echo-cancel source and sink exposed via a process-local ALSA config. The server performs cancellation; CPAL sees ordinary devices. Extra arguments go to `chat`. Set `CELESTE_VOICE_BIN` to use a different build. The module is unloaded on exit or Ctrl-C. Stop and restart chat if switching devices.

## Compare voices

`chat` and `speak` default to Supertonic voice 3. Other engines default to voice 0. After base setup, install the optional packs (~313 MB download) once. The archives are checksum-verified, and each model loads locally. Use the same model directory for both setup scripts.

```sh
sh crates/celeste-voice/voices.sh
target/debug/celeste-voice voices --list
target/debug/celeste-voice voices 'Hey, I found the problem. Want me to walk you through it?'
target/debug/celeste-voice voices --tts supertonic,pocket --all
target/debug/celeste-voice voices --tts kitten --voice 0,2,4
target/debug/celeste-voice voices --bench
target/debug/celeste-voice speak --tts supertonic --voice 2 --stream 'Hello, how are you?'
target/debug/celeste-voice chat --tts pocket --voice 1
```

`voices` plays the same line on voice 0 of each installed model. `--all` cycles every ID (use a filter: `kokoro-v1` alone has 103). Pocket uses the bundled English references Bria (0) and Loona (1). `--bench` synthesizes twice per selection without playback; the two lines measure whole-text generation, not time to first audio. Each engine loads once per audition, so later voices on the same engine may already be warm. `chat` and `speak --stream` use phrase-level synthesis across engines, not native token streaming.

## Tests

Run hardware-free tests including the bundled WAV and Kokoro model load after setup in the default directory:

```sh
cargo test -p celeste-voice --features local -- --include-ignored
cargo test -p celeste-audio --features devices
cargo test -p celeste-client --features audio
cargo test -p celeste-voice --features demo --bin celeste-voice-demo
```
