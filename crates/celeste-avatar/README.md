# Celeste Avatar

A small Bevy 0.20 talking portrait of Celeste, ported from
[`avatar_demos/ada.html`](../../avatar_demos/ada.html) and wired to the local
Celeste realtime voice assistant. The portrait is a procedural 2D scene (no
image or model assets): the vector art is painted at 336×372 with `tiny-skia`,
then a Bevy material shader turns it into the demo's 112×62 grid of 8×16 shade
characters. Fonts for the panel are embedded in the binary (Fira Sans / Fira
Mono, SIL OFL; licenses in `assets/`).

## Run

Start a current Celeste daemon with voice support and the speech models:

```sh
./install.sh --voice
```

Then build and run the avatar from the workspace root:

```sh
cargo run -p celeste-avatar --features bevy
```

On macOS, sign the executable so the system can attribute microphone access to the avatar instead of the terminal host:

```sh
sh crates/celeste-avatar/build-macos.sh
./target/debug/celeste-avatar
```

The demo uses the existing `celeste-client` audio attachment (macOS VoiceProcessingIO by default, raw audio elsewhere). On Linux, use raw audio and an external AEC/headset as with the voice demo; no Linux hardware test has been done yet.

### Without a daemon

```sh
# Standalone demo: loops a sample line silently and idles between lines.
cargo run -p celeste-avatar --features bevy -- --demo

# Mouth one line silently, then idle.
cargo run -p celeste-avatar --features bevy -- --say "Hello from the portrait."

# Start in a pose: any idle, mood, or held mouth shape.
cargo run -p celeste-avatar --features bevy -- --idle Sip
cargo run -p celeste-avatar --features bevy -- --mood Warm --hold AA
```

`--demo`, `--say`, `--idle` and `--hold` skip the voice worker. `--mood` works
in both live and standalone runs.

## Controls

| Input | Action |
|---|---|
| Move the mouse | Eyes and head follow the pointer; after 1.6 s she looks around on her own |
| Click **Idles** / `1`–`6` | Sip, Vape, Phone, Eye roll, Hair flip, Gum (click again to end) |
| Click **Mood** / `Z X C V B N` or `F1`–`F6` | Smize, Pout, Warm, Unbothered, Sad, Shook |
| Click **Hold a mouth shape** | Hold `m b p`, `f v`, `th`, `s z`, `sh ch`, `ee`, `eh`, `ah`, `oh`, `oo` |
| **Auto idles** / `I` | Do idles on her own between lines |
| **Vector scene** / `G` | Toggle between the shade-block grid and the raw 336×372 vector scene underneath |
| `Space` | Mute/unmute the microphone |
| `P` | Pause/resume local playback |
| `S` / `F12` | Save `celeste-avatar-<n>.png` in the current directory |
| `Esc` | Quit and close the conversation |

Triggering an idle or a held shape while she is speaking interrupts local
playback, matching the web demo's `stop()` behaviour. The status line shows
listening, thinking, speaking, mute, pause, tool use and connection errors.
The caption under the portrait highlights the word currently being spoken;
the panel shows a short transcript tail.

## Flags

- `--no-web` — do not request `web_search` / `web_fetch` from the server.
- `--raw` — use raw CPAL devices instead of macOS VoiceProcessingIO.
- `--demo` — run without a daemon and loop a silently mouthed sample line.
- `--say <text>` — run without a daemon and mouth `<text>` once.
- `--scene` — start with the raw vector scene view instead of the block grid.
- `--mood <Smize|Pout|Warm|Unbothered|Sad|Shook>` — starting mood.
- `--idle <Sip|Vape|Phone|Eye roll|Hair flip|Gum>` — start an idle (standalone).
- `--hold <PP|FF|TH|SS|CH|EE|EH|AA|OH|OO>` — hold a mouth shape (standalone).
- `--screenshot <path>` — capture the Bevy window after a short startup delay,
  write a PNG, and exit. Example:
  `./target/debug/celeste-avatar --demo --screenshot target/avatar-shot.png`.

The live demo connects to the local daemon using `Client::local()` and the
same server-owned speech settings as the voice demo. It uses
`.reasoning(Reasoning::Low)` and no client tools. No audio is recorded to disk
and no conversation is persisted.

## What is ported from `ada.html`

- **Portrait and props** — the scene graph, head projection, hair, face,
  eyes, lips, ring light, can, vape, phone, bubble, smoke rings/puffs, and the
  exact shade-block masks, grain, ink lifting and character-grid math.
- **Idles** — Sip, Vape, Phone, Eye roll, Hair flip and Gum, with the demo's
  keyframes, easing, prop smoothing, smoke emission and automatic scheduling
  between lines.
- **Moods** — Smize, Pout, Warm, Unbothered, Sad and Shook, eased into the
  brow/lid/tilt/pout parameters.
- **Mouse look** — pointer movement updates the gaze for 1.6 s using the same
  normalization as the web page; otherwise random glances, head drift and
  blinks take over. Idles temporarily override gaze/head targets as in the JS.
- **Speaking with the mouth** — `speech.rs` ports the demo's spelling-to-viseme
  rules (`sounds`) and timed `plan`, including the dictionary, silent-e rule,
  digit expansion and punctuation pauses. Mouth shapes, closing on `PP`,
  leaning toward the next sound, and the 5-words-before/5-after caption window
  all follow the JS clock.
- **Not in the app UI** — the web demo's browser TTS voice picker, rate slider,
  typed-line box, copy-frame button and `.:-=+#%@` character ramp. The desktop
  app takes speech from the realtime assistant instead, and the shader draws
  the shade blocks directly as 8×16 pixel masks (no glyph/text drawing). The
  `mode` uniform leaves room for a pixel-art cell style later.

### How live lip-sync is timed

The real TTS voice has no word-boundary events, so the plan clock is steered
by the playback RMS from `celeste-client`:

- When audio is voiced and the plan is in a gap, the clock speeds up (1.9×).
- When audio is silent mid-word, the clock waits (0.35×).
- When both agree, it runs at the baseline rate; pauses advance slowly.
- `PlaybackFinished` teaches a `pace` factor from the actual response duration
  versus the planned duration, which is reused on later lines.
- If the plan has no words yet (text still streaming) or runs out before the
  audio ends, a generic mouth driven by the smoothed level keeps moving.

Silent lines (`--demo`, `--say`) use a plain wall-clock plan, like the web
demo's "mouth it silently" mode, and stop on their own when the plan ends.

## How it works

- `canvas.rs` — a thin Canvas2D-shaped state wrapper over `tiny-skia`
  (transform stack, clipping mask, line caps/joins, fills/strokes, linear and
  radial gradients, arcs, rounded rects). It exists only to paint the vector
  scene; it does not draw characters.
- `draw.rs` — port of the demo's `draw()`, `eye()`, `mouth()` and `props()`.
- `portrait.rs` — simulation state (pose, idles, moods, mouse look, blink,
  grain), the speech follower and the CPU character-grid rasterizer (the
  reference for tests and `examples/poses.rs`).
- `speech.rs` — viseme planner (`sounds`, `plan`, `SHAPES`, `LEN`).
- `grid.rs` + `shaders/grid.wgsl` — the Bevy `Material2d` and WGSL fragment
  shader that does the 112×62 grid pass on the GPU: 18 scene texel loads per
  cell, luminance/grain/quantization, then the 8×16 shade-block mask painted
  procedurally in ink/background colors. No glyph atlas or text drawing.
  `params.mode` selects the view: `0` is the block grid, `1` is the raw vector
  scene (bilinear upsample, toggled with **Vector scene** / `G`), and `2+` is
  reserved for adding a pixel-art cell style later in the same shader.
- `app.rs` — Bevy shell, UI panel/caption, keyboard/mouse input, screenshot
  handling and the dedicated Tokio voice worker thread. Bevy never blocks on
  the network, microphone or audio callback.
- `examples/poses.rs` — headless renderer for poses, moods, mouth shapes and
  idles; optionally diffs the 336×372 scene against reference PNGs produced by
  `avatar_demos/ada.html` in a browser.

`bevy` is an optional feature, so normal workspace builds do not compile the
rendering stack. `build.rs` embeds `Info.plist` for the macOS microphone
permission.

## Testing

```sh
cargo test -p celeste-avatar --lib
cargo run -p celeste-avatar --example poses -- target/ada_ref
```

`poses` writes `ours_<scenario>.scene.png` (336×372 scene) and
`ours_<scenario>.png` (896×992 CPU grid). If `target/ada_ref/<scenario>.scene.png`
references exist (from `ada.html` via a headless browser), it prints mean/max
pixel differences and writes heatmaps. On the rest pose the CPU scene matches
the browser reference to ~0.65/255 mean absolute channel difference; the
remaining differences are anti-aliasing on thin strokes and gradient dithering.
The Bevy window path (shader + UI) has been run on macOS Metal and captured
with `--screenshot`; live microphone/speaking still needs a real voice session.
