# Celeste conversation architecture

Design decisions, December 2026. This is a direction for the APIs, not a claim that every entry point exists. The first server-backed voice demo is documented in [celeste-voice](../crates/celeste-voice/README.md).

## Choose by ownership and lifetime

| Entry point | Who owns the conversation? | Tools | Status |
| --- | --- | --- | --- |
| Completion | Caller supplies messages for one model inference | Caller handles any model-requested calls | Existing |
| Transcription / synthesis | No conversation; audio ↔ text | None | Standalone HTTP APIs deferred |
| Turn | One bounded server agent run, no retained conversation | Explicit server tools | Existing |
| Realtime | One controlling application; server runs the agent and holds history for the connection | None by default; explicit client callbacks or reviewed web | Text and optional audio; automatic or manual dispatch |
| Chat | Server; durable, discoverable across authorized clients | Server web tools only initially | Deferred |
| Workspace session | Server; durable, discoverable across authorized clients | Server directory tools, web tools and optional workers | Existing; shared workspace instructions planned |

**Attaching a client never adds permissions, instructions or tools to a shared conversation.** No union of the capabilities of currently open apps. Clients can render the same file reference differently, attach selected text to an explicit user message, or offer native navigation without changing the agent. Shared means server-owned state available to authorized clients, not public access. The current server is authenticated loopback only; secure mobile transport and device authorization are separate work.

## Chats and Workspaces

- **Chat** is a standalone persistent conversation. No workspace, hidden default workspace, filesystem tools, shell, directory fallback, project instruction discovery or indirect file access through workers. Explicit user attachments are input, not a grant to open their source directory. Start with a general prompt and `web_fetch` / `web_search` when configured. Reuse thread history, streaming, approvals, titles and compaction where useful. The public interface can hide the main thread. `celeste chat` (the existing terminal UI) is not this new API.
- **Workspace** identifies a canonical directory and groups related sessions. It is not restricted to source code: a campaign folder, research archive or book is equally valid. New workspaces should require a real directory; legacy unbound records need an explicit migration decision, not an implicit grant of access. Optional named workspace instructions should be editable across clients, distinct from on-disk project instructions. No automatic sharing of conversational history between sessions.
- **Session** belongs to a workspace and contains a main thread and optional branches. Resource availability, authorization and enforcement are different: a directory makes directory tools possible; the server still constructs and validates the toolbox, applies approvals and enforces the sandbox. Instructions cannot grant authority. Neither an iOS UI nor bEd executes tools for a shared session.
- A future “continue in workspace” action should create a new session with explicitly copied context, not silently promote a Chat to an agent with filesystem authority. No storage or workspace migration is required for voice.

## Realtime and embedded applications

An app may be both a normal client of shared sessions and the owner of private interactions. For example, bEd can display a persistent session, request a stateless inline completion, and host a panel-specific assistant. Closing the panel ends that assistant, not the coding session. The phone needs no knowledge of bEd's selection, buffers or tools.

A realtime connection owns one ephemeral agent. The server maintains ordered in-memory history, model rounds, cancellation, and tool-call/result pairing. The client does not replay history. Disconnect tears down the conversation and its pending work. No automatic persistence, resume, attachment by a second client, background scheduler or unsolicited agent activity. No workspace, persistent thread registration, or implicit coding prompt.

### High-level Rust assistant

`Client::assistant()` is a text-first SDK wrapper over the same connection, not another server resource. See the [automatic editor tool example](../crates/celeste-client/examples/assistant.rs). Enable `celeste-client`’s `audio` feature for native duplex devices. Use the low-level API below for manual tool routing or externally supplied audio.

```rust
let mut assistant = client.assistant()
    .instructions("Help the user understand the selection.")
    .tool(selection_tool)
    .server_tool(ServerTool::WebFetch)
    .connect().await?;
let editor = assistant.handle();
let mut events = assistant.subscribe();
let mut activity = editor.watch_state();
editor.set_context("language", "Rust").await?;
editor.say("Explain the selected code.").await?;
```

- `.tool()` registers a `celeste_core::Tool`. `.executor()` registers an existing `ToolExecutor`; `.shared_executor()` accepts an `Arc<dyn ToolExecutor>`. Duplicate names and reserved server names are rejected before connecting. Only text results/errors cross the wire. Tool implementations must check arguments and obtain consent before acting. The server does not send its conversation history to local tools.
- The background task owns the socket, dispatches calls without event polling and propagates cancellation via `ToolContext`. Tools should yield, honor cancellation and avoid blocking the async runtime. Cancellation cannot undo completed actions. Dropping the `Assistant` owner stops the connection even if cloned handles remain; `close().await` waits for the driver to exit.
- `AssistantHandle` is clonable and exposes commands, `tools()`, `state()` and `watch_state()`. Successful command sends indicate a socket write; watch `AssistantEvent::Done`, `Interrupted` or `Error` for outcomes. The owner has its own `next()` cursor. `subscribe()` creates another cursor for future events. Subscribers share a bounded 256-event backlog; `Lagged(n)` indicates missed events, not a stalled assistant. Use the watch channel for current activity, not transcript reconstruction.

### Attaching audio

```rust
let mut assistant = client.assistant()
    .server_tool(ServerTool::WebSearch)
    .voice()
    .connect().await?;
let audio = assistant.start_audio().await?;
assistant.speak("Ready.").await?;
```

`.voice()` requests audio input and output but does not open the microphone. `start_audio()` waits for permission and device startup on a dedicated thread. Keep the `AudioHandle` alive. `mute()` / `unmute()` substitute silence for microphone input; `pause()` / `resume()` hold and release local playback without muting the microphone or pausing the server. Buffering is bounded, so use `interrupt()` rather than pausing a long response indefinitely. Drop the guard to stop devices and interrupt the current response, or close the assistant to stop everything. Reattach before requesting another spoken response.

`AssistantEvent::Done` means the server finished transmission. `PlaybackFinished` means the renderer drained. The SDK sends `Played` independently of event observation. Use `start_audio_with(AudioOptions { timings: true, ..Default::default() })` to enable `Timing` reports. The [voice demo](../crates/celeste-voice/src/demo.rs) uses this API and an optional in-memory `--notes` executor. The hardware layer is `celeste-audio` with its `devices` feature. It has no model, agent or network dependencies; speech inference stays on the server.

### Low-level realtime API

`Client::realtime(RealtimeOptions)` opens the authenticated `/v1/realtime` socket, sends `Open` and waits for `Ready`. Text-only mode is the default and builds without native speech libraries. Both audio flags are independent. Only requested audio loads speech resources. The original `Start` and `StartTracked` voice handshakes remain available.

See the [two-turn editor example](../crates/celeste-client/examples/realtime.rs). `Voice::split()` gives a sender (`say`, `interrupt`, `respond`, `audio`, raw `send`) and receiver (`next`, `state`). New input interrupts an active response; wait for `Done` to follow up without interrupting. Keep consuming events while handling slow tools. Playback remains device-owned, not part of `RealtimeState::is_idle()`.

- Advertise tools and instructions in `RealtimeOptions`. Only the server's registered model resolver handles explicit model selection. Speech engines stay fixed. A `ToolCall` includes a server-issued `request` ID separate from the provider call ID. Reply via `respond(request, Ok(text))` or `respond(request, Err(reason))`; the server resumes automatically. `ToolCancel` requests best-effort cancellation. Calls time out after 30 seconds. Ignore late work, never replay uncertain operations. The client must check arguments and authorize execution. Server web names are reserved.
- `set_context(key, value)` replaces a JSON value; `remove_context(key)` deletes it. `inform(text)` keeps the last 16 app updates (4 KiB each). `clear_context()` removes both. There are at most 64 keys (128 bytes each) and 32 KiB combined. Each model round, including after tool results, receives the current snapshot as labelled untrusted data outside the system prompt. Updates initiate no inference and are not appended to the transcript. Clearing context cannot erase information already quoted in responses or sent to a provider.
- `notify(text)` starts a labelled application turn and records the response. `speak(text)` requires audio output, emits `VerbatimStarted` and streams the supplied text through TTS without invoking the agent or adding to history. Each accepts up to 16 KiB. These actions wait in order (up to eight pending) while a user is speaking, a tool or model is active, or playback awaits acknowledgement. `interrupt()` discards queued actions; a new user turn has priority. Clients must send `Played` after rendering each segment to release queued work. Command errors arrive on the event stream.
- Request server tools individually with `RealtimeOptions::default().server_tool(ServerTool::WebFetch).server_tool(ServerTool::WebSearch)`. Both are optional and server-reviewed. `Voice::tools()` reports the effective set, including client callbacks. An unavailable search tool never grants fetch as a fallback. The demo CLI’s `--web` requests both. There is no SDK web toggle or workspace tool access.
- A controller can inspect or steer a coding thread through explicitly authorized actions. Interrupting speech must not cancel the underlying coding task. Completed tool calls/results are facts even when playback is interrupted. Generated text and delivered speech are distinct. The demo keeps committed agent history and marks the last fully rendered segment on interruption; it cannot tell which words in a partial segment were heard.

## Voice is a modality

Capture, echo cancellation and physical playback belong on the device. Inference and provider credentials belong on the server. Fixed speech choices: Silero VAD, Smart Turn v3.2, Parakeet TDT 0.6B v3 and Supertonic 3 voice 3. The default LLM is Fireworks DeepSeek Flash UltraFast. Both realtime client APIs accept independent `.model(ModelConfig)` and `.reasoning(Reasoning)` preferences. Explicit reasoning wins over the model preference; otherwise the fallback is Off. The demo explicitly selects Low. No negotiated model/voice catalog in the demo. Keep inference lazy and shared, with independent VAD, turn buffers, queues and cancellation per connection. The old standalone model audition binary is a test harness, not the client API.

The first endpoint is `WS /v1/realtime`, now shared by the SDK and low-level client. Later one-shot speech APIs can share the speech service; a one-shot voice turn can be composed rather than adding a second agent loop.

## Realtime roadmap

The server-backed demo is the baseline for conversational feel. Phases 1 and 2 are implemented: the SDK-backed demo received positive live feedback on Apple Silicon macOS. That check predates the Phase 3 speech changes and does not cover Linux hardware. Checked items below are implemented; unchecked items are planned. None requires implementing persistent Chats or changing workspace storage.

### 1. Make interruptions and history reliable

- [x] Distinguish model completion, per-segment synthesis, transmission and playback. `Done` means end of transmission. In `StartTracked` mode the device returns `Played` for each `SegmentEnd` only after the render callback consumes its marker.
- [x] On interruption, stop playback and reject stale audio. Preserve final user input and completed tool calls/results. Mark the response interrupted and distinguish delivered speech from unplayed text in subsequent model context. Cancelling speech must not undo or repeat an action.
- [x] Expose activity milestones for speech onset, text generation, phrase queueing, synthesis, first audio transmission and pending tools. The demo displays response-relative server timestamps with `--timings`.
- [x] Add transcription activity and consolidate overlapping activity into SDK state. The client tracks actual playback. A single state enum cannot represent listening while speaking or a tool running during an acknowledgement.
- [x] Extend the demo’s `--timings` with server-side durations for endpointing, transcription, inference queue waits, first visible text, first speakable chunk, synthesis, tool review/execution and first audio sent. Correlate by response ID with client playback, dropped frames and underruns.
- [x] Test partial rendering, stale audio, interruption during transmission and after `Done`, and cancellation during generation after a completed tool. Verify the next model request preserves tool history and distinguishes the acknowledged prefix from unconfirmed speech.
- [x] Exercise delayed tools, disconnects during execution and slow consumers with simulated playback.

### 2. Make realtime agents embeddable

- [x] Generalize the connection beyond the voice demo. Support text-only agents, text alongside microphone input, optional spoken output and application instructions. Keep speech model and voice selection internal to the server.
- [x] Implement client tool registration, call IDs, results, rejection, cancellation, timeouts and disconnect cleanup. Keep listening while calls are pending. Test duplicate and late replies, including uncertain side effects.
- [x] Add replaceable named context, silent updates, client-triggered notifications and verbatim speech without an LLM call. Keep application data distinct from user messages and instructions.
- [x] Provide the high-level `Assistant` builder, automatic local tool dispatch, background driver, clonable command handles, subscriptions and activity state. Keep the manual API available.
- [x] Extract client audio hardware support and replace the Sherpa resampler dependency on the client.
- [x] Add optional audio attachment to the high-level SDK and port the voice demo to it.

### 3. Improve conversational quality

- [x] Separate spoken presentation guidance from agent identity. When audio output is enabled, request a brief answer by default, with details when asked. Keep application instructions and web safety guidance independent.
- [x] Render model replies for speech before chunking. Common Markdown, URLs, code, units and technical terms have a spoken form. Keep provider text in the UI and agent history; playback markers refer to the rendered phrases. Explicit `speak()` bypasses this transformation. [Listening checks](../crates/celeste-voice/README.md#speech-rendering) are still needed for pronunciation and pacing.
- [x] Hybrid feedback for slow tools. The voice model may acknowledge a slow operation briefly. If a tool remains pending for two seconds with no speakable phrase queued, the server attempts one neutral “One moment.” per response. It is playback-only, not a model message or proof of success. Fast tools, text-only conversations and direct speech do not trigger the fallback. Tune the delay after listening tests.
- [ ] Evaluate soft interruptions: immediately pause or attenuate playback, then resume on a false positive or cancel on confirmed interruption. Test short commands such as “stop” alongside acknowledgements and coughs.
- [x] Integrate [Smart Turn v3.2](../crates/celeste-voice/README.md#smart-turn-endpointing) into realtime speech and the standalone diagnostic. Silero proposes a pause after 300 ms. Classify locally on up to eight seconds of audio; at 0.70 or above, commit. Otherwise retain audio across continuations until a complete turn, two seconds of total silence, or the 30-second buffer limit. Parakeet runs once after commitment. No word lists, speculative requests or changes to interruption onset.
- [ ] Compare the 300 ms live server setting with the successful 400 ms diagnostic on real thinking pauses and short answers. Keep sequential classification unless latency measurements justify speculative transcription.

### 4. Integrate with applications

- [ ] Support audio device changes and recovery. Validate Linux echo cancellation on hardware.
- [ ] Build a `celeste-chat` voice controller with explicitly scoped thread inspection, messaging and steering. Confirm that interrupting or disconnecting the controller leaves the coding agent running.
- [x] Port the [Ada talking portrait](../avatar_demos/ada.html) into the standalone [Bevy avatar](../crates/celeste-avatar/README.md): idles, moods, mouse look, viseme mouth shapes driven by the realtime voice, GPU shade-block grid pass, status, transcript and mute/pause controls. Keep its audio handling on the SDK; bEd integration remains separate.
- [ ] Integrate the avatar presentation and editor/panel tools into bEd, scoped to application-owned agents.

## Optional Mistral TTS experiment

See [Mistral voice feasibility](mistral-voice.md). Realtime Voxtral TTS can be an optional server-side replacement for Supertonic while preserving Celeste’s agent, Smart Turn, Parakeet and client-tool pipeline. The docs have no fixed latency number; measure on the target network before enabling it. Mistral Voice Agents are a separate managed pipeline and are not a drop-in fit.

Across phases, keep queues bounded, surface recoverable and terminal errors separately, and test slow consumers and disconnects. Use measured contention and memory pressure to decide when shared inference needs scheduling or idle eviction. Defer model swaps, GPU tuning, speculative LLM requests, wake words, remote audio transport and persistent voice sessions until there is a concrete need.
