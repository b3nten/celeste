# Mistral voice feasibility

Research date: 2026-12-24. Sources are Mistral's current public docs:

- [Audio Speech API](https://docs.mistral.ai/api/endpoint/audio/speech)
- [Speak in realtime](https://docs.mistral.ai/studio/audio/text-to-speech/speak-in-realtime)
- [Stream speech](https://docs.mistral.ai/studio/audio/text-to-speech/stream-speech)
- [Audio formats and limits](https://docs.mistral.ai/studio/audio/specs-and-limits/audio-formats)
- [Pricing](https://docs.mistral.ai/inference/pricing)
- [Voice Agents](https://docs.mistral.ai/studio/audio/voice-agents)

## Short answer

**Yes, Mistral's TTS is tenable as an optional server-side voice backend, but not as a drop-in replacement for the whole Celeste pipeline.** The closest fit is the realtime TTS WebSocket, which accepts streamed text deltas and returns streamed audio. It would replace Supertonic only; Silero, Smart Turn, Parakeet, Fireworks, agent history and client tools remain unchanged.

Mistral's **Voice Agents** product is a different thing: a managed realtime microphone/STT/LLM/TTS pipeline. Adopting it would move the agent loop, turn detection, history and tool orchestration out of Celeste Server, so it is not compatible with the architecture we chose for this project.

## Realtime TTS: what it supports

Endpoint:

```text
wss://api.mistral.ai/v1/audio/speech/realtime?model=voxtral-mini-tts-3-0
Authorization: Bearer <MISTRAL_API_KEY>
```

The documented lifecycle is:

1. Server sends `session.created`.
2. Client sends `session.update` to select a voice and audio format.
3. Client sends `input_text.append` deltas; the server may return `speech.audio.delta` before the text is complete.
4. Client sends `input_text.flush` to finish one generation.
5. Server sends `speech.audio.done`; the next `append` starts another generation on the same connection.
6. `input_text.end` drains and closes the connection.

Fields documented for the session include `voice`, `ref_audio` (voice cloning), `language`, `voice_locale`, `streaming_mode` (`responsive` or `long_form`), `response_format`, `expressiveness` (1.0–4.0), and `phoneme_hints`.

| Item | Current documented behavior |
|---|---|
| Models | `voxtral-mini-tts-3-0` and `voxtral-mini-tts-3-1` (public preview) |
| Text input | Incremental deltas on the realtime WebSocket; complete text on `POST /v1/audio/speech` |
| Audio output | `pcm`, `wav`, `mp3`, `flac`, `opus`; docs state **mono, 24 kHz** |
| Voices | Preset or saved voice IDs; 3.1 documents 43 preset voices, 39 languages and 50+ dialects |
| Expressiveness | Numeric 1.0–4.0; 3.1 also documents emotion, pace and pause tags |
| Latency | No fixed millisecond SLA/number in the docs. Measure time to first `speech.audio.delta`, then add network and playback buffering. |
| Pricing | $13 per million characters for 3.0 and 3.1 (about $0.013 per 1,000 characters) |
| Auth | Mistral API key in the `Authorization` header |
| Cancellation | The docs describe `flush`, `end`, errors and closing the connection; they do **not** document a per-generation cancel event. Verify interruption behavior with a real key before relying on it. |

The REST API (`POST /v1/audio/speech`, `stream: true`) is simpler but takes complete text and returns SSE audio deltas. It is useful for a latency probe, but the realtime WebSocket is the better architectural fit for a streaming LLM.

## Fit with Celeste

```text
Current:
  mic → Silero → Smart Turn → Parakeet → Fireworks → renderer/chunker → Supertonic → server playback

Optional Mistral TTS:
  mic → Silero → Smart Turn → Parakeet → Fireworks → renderer/chunker → Mistral realtime TTS → server playback
```

Things that would change:

- Add a server-owned TTS backend abstraction: local Supertonic (default) or Mistral.
- Keep the Mistral key on the server, sourced from the provider registry or `MISTRAL_API_KEY`; do not expose it to clients.
- Add a Mistral WebSocket session with reconnect/error handling, base64 audio decoding, and a 24 kHz → device-rate resampling path.
- Serialize or isolate generations per connection. One Mistral session supports sequential generations; concurrent responses need separate sessions or coordination.
- Make interruption explicit: stop forwarding/discard stale audio and either close/reconnect the Mistral session or verify that a new generation can safely supersede an interrupted one.
- Keep `ResponseAudio`’s playback markers and acknowledgements; Mistral’s `speech.audio.done` means “sent”, not “heard”.

Things that do **not** need to change:

- The client WebSocket protocol, audio capture/playback, Smart Turn, Parakeet, Fireworks, conversation history, client tool execution, or web-tool review.
- No Mistral Voice Agents dependency is needed for this experiment.

## Recommendation

1. **Keep local Supertonic as the default.** It is already fast, private, free per request, and gives us a stable baseline.
2. Add a **server-side optional Mistral TTS backend** only after a small benchmark confirms it is worthwhile. A standalone probe should measure, on the same machine and network:
   - connection setup time;
   - time from first text delta to first `speech.audio.delta`;
   - time from first audio delta to first audible playback (including resampling and buffering);
   - end-of-generation time and real-time factor;
   - interruption/discard behavior;
   - quality on the same short conversational prompts (voice 3 Supertonic vs Mistral voice).
3. Do not route through Mistral's managed Voice Agents API for this test. It would replace the Celeste-owned agent and tool architecture we deliberately built.

## Expected trade-offs

| | Local Supertonic | Mistral TTS |
|---|---|---|
| Network required | No | Yes |
| Cost | Local CPU only | $13 / M characters |
| Privacy | Text stays on local server | Speech text leaves the machine |
| Voices/expressiveness | Fixed voice 3, limited control | Many voices, expressiveness/tags, cloning options |
| Latency | Measured and predictable on this Mac | Network-dependent; no published fixed latency |
| Failure mode | Local process/model | Remote auth, rate limits, connection loss |
| Interruption | Local cancellation is straightforward | Needs explicit session/generation discard or reconnect |

The main open question is therefore **latency and subjective quality on Benton's network**, not whether the API can do what we need.
