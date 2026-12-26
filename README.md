# Celeste

Pick the smallest layer that owns the work you need. Only the server needs a running daemon; local completions and agents do not.

| Crate | Use it for |
| --- | --- |
| `celeste-core` | `Model`, `CompletionRequest`, streaming, messages, async `Tool` and `ToolExecutor` |
| `celeste-providers` | Typed inference providers, HTTP requests and streaming Responses / Chat Completions decoding |
| `celeste-agent` | One step, a bounded run, or a live conversation with a mailbox and supervisor |
| `celeste-media` | Optional image preparation from files, bytes or RGBA pixels for `celeste_core::Attachment` |
| `celeste-tools` | `Read`, `Write`, `Edit` and sandboxed `Bash`, all implementing `celeste_core::Tool` |
| `celeste-sandbox` | Restricted subprocess execution independent of the agent and model |
| `celeste-client` | Remote inference, persistent sessions, or an embedded text or voice assistant with local tools |
| `celeste-protocol` | Shared HTTP, SSE and WebSocket messages |
| `celeste-auth` | OS keychain access and Codex browser authentication |
| `celeste-server` | Provider registry, approvals, SQLite storage and live threads |
| `celeste-chat` | Ratatui chat client and multiline editor |
| `celeste-audio` | Optional device capture, echo cancellation, resampling and playback via `celeste-client`’s `audio` feature |
| `celeste-avatar` | [Bevy talking-portrait voice demo](crates/celeste-avatar/README.md), ported from `avatar_demos/ada.html` (opt-in `bevy` feature) |
| `celeste-voice` | [Server-backed voice demo and speech model setup](crates/celeste-voice/README.md) (optional `voice` feature on the server) |

[Conversation architecture](docs/conversations.md) records which features belong to workspaces, future persistent Chats, and connection-scoped realtime agents. [Mistral voice feasibility](docs/mistral-voice.md) summarizes an optional cloud TTS experiment.

## Try it

`celeste chat` and `celeste provider` start the local server when necessary. Running `celeste` with no subcommand is an alias for `celeste chat`. Register a provider using its models.dev ID. Enter the key at the hidden prompt, not on the command line.

```sh
cargo run -- provider add deepseek
cargo run -- provider list
cargo run -- provider models deepseek
cargo run -- chat --provider deepseek --model deepseek-flash --reasoning high
```

Choose a current model ID from the list. `--catalog-only` refreshes the catalog without replacing credentials. For automation use `--key-stdin` with a pipe from a secret manager. Provider registration requires network access to models.dev; the server caches model IDs and available context limits in SQLite for offline use. Chat shows the latest request’s context usage as a percentage of the model’s context limit when the limit is available, falling back to the raw token total otherwise. Registered secrets are stored in the server account's OS keychain, not SQLite or `config.ron`. Catalog availability does not imply adapter support or access to a model.

`provider models` and the `/model` picker show non-deprecated agent models with confirmed text input, text output, tool calling and reasoning. `celeste provider models mistral --details` shows limits and capabilities; add `--all` to include the rest of the catalog. Manually selected text models without reasoning are allowed. Models known to lack tool calling are for raw completions, not agent sessions or `celeste ask`. Models with incomplete metadata remain explicitly selectable. Refresh older registrations with `celeste provider add <id> --catalog-only` to populate the new metadata without changing credentials.

Both `celeste provider add` and `/provider add` accept only the supported providers below, including when using `--catalog-only`. In chat, type `/provider add mistral` and press Enter, then paste the key **only in the masked prompt**. `/provider add codex` opens browser sign-in instead. Use `/provider add` without an ID for a searchable picker. Registration doesn’t switch the active model; use `/model` to choose one.

| Provider ID | Protocol | Direct library credential |
|---|---|---|
| `openai` | Responses | `OPENAI_API_KEY` |
| `codex` | Responses (ChatGPT subscription) | Server only, after sign-in |
| `mistral` | Chat Completions | `MISTRAL_API_KEY` |
| `deepseek` | Chat Completions | `DEEPSEEK_API_KEY` |
| `openrouter` | Chat Completions | `OPENROUTER_API_KEY` or `OPEN_ROUTER_API_KEY` |
| `fireworks-ai` | Chat Completions | `FIREWORKS_API_KEY` |

For an OpenAI Codex subscription, use `provider add codex`. The CLI opens the browser for OpenAI sign-in on the loopback callback registered for Codex, then the server stores and refreshes the credential in the OS keychain. The `codex` provider uses the `openai` models.dev catalog and sends requests to the Codex backend with the Responses API; model availability depends on the subscription.

### Provider development

`ProviderId` selects a stateless `Provider` in `crates/celeste-providers/src/providers/`. Add a provider there, register it in `provider.rs`, and supply trusted defaults, capabilities, request construction and a fresh `StreamDecoder`. Compose `protocol::chat::Dialect` or reuse `protocol::responses` where appropriate. Shared protocol code does not switch on vendor IDs. HTTP connection pooling, credential resolution, timeouts, and retries are in `transport.rs`. Only explicit 429/503 rejections with short numeric `Retry-After` headers are retried, at most twice, before accepting a stream.

`cargo test -p celeste-providers` runs offline protocol, catalog and loopback HTTP tests. To opt into a billable three-completion test with synthetic tool results and serialized history (no filesystem access by the model), select one provider and model:

```bash
CELESTE_LIVE_PROVIDER=mistral CELESTE_LIVE_MODEL=mistral-small-latest \
  cargo test -p celeste-providers --test conformance -- --ignored
```

### Chat controls

Run `celeste -n` (or `celeste chat -n`) in the project directory to open a new session with an empty composer. Use `celeste -n "Review my changes"` to prefill the composer. Edit the draft or press Enter to send it.

Run `celeste chat` without `-n` to open the session list. The session list shows only sessions in the current workspace. Use `/workspaces` or click `✦ Celeste` in the header to switch workspaces. Up/Down selects a session, and Enter or Right opens its main thread. Left with an empty draft or `/back` returns to the list. Use `/new` to start a session in the active directory, or `/new Release notes` to give it a title instead of using automatic naming. Press X or D to delete the selected session and all its threads. Confirm with Y or cancel with N or Esc.

Each session has a main thread whose title appears in the session list. `/threads` opens the thread picker. Choose **+ New thread** for an empty conversation, Enter to switch, Ctrl-P to make the selection main, or Ctrl-D and then Y to delete it. Close other attachments and finish or cancel running work before deleting a thread. Deleting the main thread promotes the oldest remaining thread. Deleting the last thread leaves an empty session named `New session`.

Use `/fork` to ask a side question without interrupting a worker. It opens a new thread with a copy of the saved history, checkpoint and model settings at that instant. Later messages stay separate. Forks have the same workspace access as any other thread, and the files themselves are shared, not copied. Use `/threads` to switch back. Deleting the parent preserves the fork and its history.

Type `/title My project notes` to rename just the active thread without sending a message. A manual title survives restarts and always wins, even if automatic generation is still running. In an empty session, it names the future main thread.

Celeste shows a provisional title from each thread's own prompts. As soon as the first user prompt is saved, the server requests a short title in the background without waiting for the assistant's reply. It requests low reasoning regardless of the chat setting and sends only the first 2,048 characters of prompt text, without attachments, tools or the chat system prompt. For forks, both steps ignore inherited messages. The title request may incur a provider charge. If generation fails or is disabled, the title follows the first and latest substantive prompts.

Press `/` on the session list or Ctrl-K on either screen to browse commands. Each screen only suggests the commands it can run: the session list leaves out chat-only commands such as `/title`, `/fork`, `/compact`, `/threads`, `/status`, `/steer`, `/retry` and `/queue`. In chat, type `/` at the start of the last line or after whitespace on that line. Use arrows to navigate suggestions, Tab to complete a command name, Enter to run it, or Esc to keep the slash literal. Tab adds a space for commands that take arguments.

Enter runs one command **or** sends one message. A successful command removes only the command and its arguments, leaving earlier text in the original thread's draft. Invalid arguments keep the entire draft for correction. While a turn is running, a message guides the current turn by default, as does `/steer <text>`: generation stops and the guidance is added before the next round, while a tool call already in flight finishes before the guidance is applied. Use `/queue <text>` to queue a message for the next turn instead; it starts once the current turn finishes.

New threads, forks and sessions start with an empty composer. Switching back restores that thread's draft and undo history until you quit `celeste chat`.

| Draft | Result |
| --- | --- |
| `hello /title Fix /model selection` | Rename the active thread to `Fix /model selection` and keep `hello` unsent. |
| `/dump logs.ron` | Save the current thread snapshot, including full history and tool results, as readable RON. Use a new file in an existing workspace directory. Check for sensitive content before sharing. |
| `/compact Ignore the foo directory and keep the migration decisions` | Guide this checkpoint without sending a new chat message. |
| `hello /worker none` | Disable delegation and keep `hello` unsent. |
| `hello /worker deepseek:deepseek-flash` | Select a worker independently of the main model. |
| `/provider add mistral` | Add or replace the key from a masked prompt. Esc cancels before submission. |
| `/provider add mistral --catalog-only` | Refresh the model catalog without replacing credentials. |
| `hello /model deepseek:deepseek-flash` | Check the model with the server, then switch. Omit the provider to use the current one. |
| `hello /back baz` | Send the whole message because `/back` takes no arguments. |

Use `/theme` to choose **Heavenly Garden** (default), **Rose Cathedral**, or **Celestial Dream**. The terminal background stays unchanged. Celeste saves the selection locally in `theme` in its config directory.

Bare `/model` and `/worker` open the model and reasoning pickers. Each model appears as `provider • model` using the last segment of its ID; the full ID is still searchable. `/workers` shows running and idle workers in a thread. Unknown commands, paths, pasted commands and commands inside Markdown code are ordinary text. Type `\/title` to send a literal `/title`. Commands do not chain: an argument-taking command consumes the rest of the line.

`/workspaces`, `/sessions`, `/threads` and `/new` organize conversations. `/auto-approve` toggles automatic approval for this session, or for the next new session when used on the list. It starts **off**. Run `/auto-approve` again, or click the label in the header, to turn it off immediately. When on, approval-gated calls are sent to a reviewer model: it can allow the call, ask you explicitly (showing its reason), or deny it. Reviewer failures or malformed answers fall back to asking you.

Tool calls and reasoning start collapsed. Each tool row stays on one line: a colored status symbol (`✧` running or pending, `◇` under approval review, `✦` complete, `✕` failed, denied or cancelled), the tool name, and a preview of its target or command. Expanding a tool hides the preview and shows the details below its name. Reasoning rows show `☾ computing` while active and `✦ computing` once committed. Compaction has the same lifecycle style: a `✧ compact` row while running becomes `✦ compact` or `✕ compact`, with `/compact` instructions available when expanded. `/status` shows a pending status row until the report replaces it. Click a tool or compaction row to show its details. Click `☾ computing` or `✦ computing` to see up to 10 lines of reasoning. Use the mouse wheel over the reasoning to scroll through it. At either end, the wheel scrolls the chat. Click anywhere in an expanded entry to collapse it.

The thread's SQLite history is one ordered stream of messages and items: compaction start/end records, model configuration changes and `/status` request/report records. The model only sees the message projection; items never enter a completion request or count towards context. Model and reasoning changes appear as notices rather than transcript rows. Turn lifecycle and the latest outcome are lightweight thread state used for `/retry`, not transcript items. Forks copy the item stream and keep the last outcome, but clear any active turn.

`/compact` asks the current model to summarize earlier work without tools. Add optional instructions after the command to guide this summary only. The model sees the checkpoint and recent messages on future requests. Instructions guide the summary, not a deletion or a filter on the messages kept verbatim. The full transcript stays in chat and SQLite. While compaction runs, a pending `… compact` row is visible in the transcript. Esc cancels it without replacing the previous checkpoint.

Celeste also compacts automatically before a round approaches a known context limit. Compaction costs an extra model request, or more if the transcript must be processed in chunks. A failed summary leaves the previous context intact.

`/status` makes a separate model request using the latest saved conversation, not just the last completed turn. This includes the current turn's saved user prompt and completed tool rounds, but excludes streaming text and pending tool calls. The current checkpoint replaces the messages it covers. It shows a summary, completed and ongoing work, blockers and next steps. It cannot run tools, interrupt the main turn or add messages to its history. Its requested/received (or failed) records are part of the thread history, so the report stays in the chat, and the provider may charge for the additional request.

Queued and steering messages appear in a strip above the notice and composer. Click `[×]` on a row to drop it, or use bare `/queue` and select it with Delete/Enter. The server reports if an item has already started or been committed. Pending input is live server state and is lost on a server restart. `/retry` resumes the last cancelled, failed or interrupted turn from the saved history without duplicating the user prompt or rewinding tool results; clear pending messages first. A turn left open by a server restart is recorded as interrupted when the thread is next opened.

**Images:** In chat, press Ctrl-V to paste a screenshot from the system clipboard, or drop local PNG, JPEG, GIF or WebP files into the composer. Drops work when the terminal sends absolute paths as a bracketed paste; pasting a list of image paths works the same way. If you see plain paths rather than image labels, copy the image itself and press Ctrl-V. A terminal's own paste shortcut may only send text, and SSH may not provide access to your desktop clipboard.

Check the image labels in the draft before sending. Backspace removes a label. Enter sends the prepared bytes, **not a file reference**, and they are saved in thread history. Images can appear alone, between text, or in `/queue` and `/steer` arguments. Attachments share an 8 MiB limit per message after preparation. If the current model rejects an image, switch with `/model` and use `/retry`.

Enter submits. Ctrl-J inserts a newline. Select text with Shift and arrows or drag with the mouse. Pastes of four or more lines or over 1,024 bytes display as compact placeholders and expand when sent. Ctrl-C copies selected text while idle; during a turn it first cancels the turn with Ctrl-C again to quit. Ctrl-X cuts, Ctrl-V pastes and Ctrl-Z undoes. Esc cancels an active turn, `/reconnect` reattaches, and Ctrl-Q leaves chat immediately without stopping the server.

### Ask one question

`celeste ask` runs one agent turn through the local server, starting it if necessary. Register a provider first, then choose a model and reasoning level in the terminal picker. Enter saves the selection to `ask.ron` in Celeste’s config directory; Esc cancels. Ask never inherits chat preferences or falls back to environment credentials.

```sh
celeste ask --configure
celeste ask 'Where do we validate credentials?'
git diff | celeste ask 'Write a commit message' > message.txt
printf 'Explain Rust futures' | celeste ask
```

Piped text follows the instruction after a blank line, or supplies the entire prompt. Only the final answer goes to stdout, never drafts, tool output or usage. Errors go to stderr. No thread, workspace registration or conversation history is saved. The client loads `ask.md` on each invocation.

Ask uses the current directory as its workspace. It can read files, run Bash with a read-only workspace and private writable scratch, fetch public URLs and search the web when DeepSeek is registered. Bash itself has no network access. Workspace content may be sent to your model. Run from a project directory, not a parent of the server’s config directory.

`--unsandboxed` requests host Bash for that invocation. This can change files, access secrets and use the network. It requires `allow_unsandboxed_turns: true` in the server’s `config.ron` and a restart. This permission applies to **all authenticated turn clients**. Web and host calls undergo automatic review; requests that require human approval are denied, not left waiting on stdin.

### Server client API

Choose by lifetime. A completion runs one inference, a turn runs an agent loop without retaining history, and a session persists a conversation. For an app-owned conversation that lives only as long as its connection, use [the realtime assistant](#embed-a-realtime-assistant). All accept `ModelConfig`.

```rust
use celeste_client::{Client, Completion, ModelConfig, TurnRequest, TurnTool, WorkspaceConfig};
use celeste_core::{CompletionRequest, Message, Reasoning};

let client = Client::local()?;
let model = ModelConfig::new("deepseek", "deepseek-flash").with_reasoning(Reasoning::Low);

let completion = Completion::new(model.clone(), CompletionRequest::user("Explain futures"));
let answer = client.completion(completion).await?.finish().await?;

let mut turn = TurnRequest::new(model.clone(), Message::user("Explain this project"));
turn.workspace = Some(WorkspaceConfig::read_only(std::env::current_dir()?));
turn.tools = vec![TurnTool::Read, TurnTool::Bash];
turn.limits.max_rounds = Some(8);
let result = client.turn(turn).await?.finish().await?;

let mut session = client.session(model).await?;
session.say(Message::user("Let's plan a refactor")).await?;
```

`Completion::new` respects an explicit request reasoning setting over the model preference. `client.model(provider, name)` remains the `Model` adapter. For a custom system prompt or worker, pass `SessionOptions::from(model)` with the additional fields set to `client.session(...)`. `client.create(options)` remains an alias.

### Embed a realtime assistant

`client.assistant()` runs an in-memory conversation through the local server. The SDK drives the socket and executes registered client tools even when no UI is polling. There are no tools by default. Use `.tool(...)` or `.executor(...)` for application capabilities, and `.server_tool(ServerTool::WebFetch)` or `.server_tool(ServerTool::WebSearch)` for reviewed web access. The app must validate and authorize its own tools.

```rust
use celeste_client::{AssistantEvent, Client};

let client = Client::local()?;
let mut assistant = client.assistant()
    .instructions("Help the user understand the active document.")
    .connect().await?;
assistant.set_context("selection", "fn main() {}").await?;
assistant.say("What does this do?").await?;
while let Some(event) = assistant.next().await? {
    match event {
        AssistantEvent::TextDelta(text) => print!("{text}"),
        AssistantEvent::Done { .. } | AssistantEvent::Interrupted { .. } => break,
        AssistantEvent::Error(message) => return Err(message.into()),
        _ => {}
    }
}
assistant.close().await;
```

Run the [automatic tool example](crates/celeste-client/examples/assistant.rs) with `cargo run -p celeste-client --example assistant`, or compare [manual dispatch](crates/celeste-client/examples/realtime.rs) with `client.realtime(...)`. Both require a running daemon and make billable model calls. The default router uses Fireworks. Both `client.assistant()` and `RealtimeOptions::default()` accept `.model(ModelConfig::new(provider, model))` and `.reasoning(Reasoning::Low)` independently. Import both types from `celeste_client`. Explicit reasoning overrides the model preference regardless of builder order; otherwise realtime uses the model preference or Off.

For voice, enable `celeste-client/audio`, add `.voice()` before `.connect()`, and hold `let audio = assistant.start_audio().await?;` for as long as the devices should stay open. The server needs the `voice` feature and local speech packs; the client does not. See the [voice quickstart](crates/celeste-voice/README.md#server-backed-demo), including the optional notes demo and playback timings.

### Sending images

`say` and `interject` now take a `celeste_core::Message` explicitly. Restart the server after upgrading the client. With an image-capable model:

```rust
let image = celeste_media::image::open("screenshot.png")?;
session.say(Message::user("Explain this error").with_attachment(image)).await?;
```

`celeste_media::image::from_bytes(name, bytes)` and `from_rgba(name, width, height, pixels)` apply the same preparation without a file. These are synchronous helpers. If you already have provider-ready bytes, use `celeste_core::Attachment::new(name, media_type, bytes)` directly; `celeste-media` is optional. For image-only messages use `Message::new(Role::User, vec![Part::Attachment(image)])`.

### Stateless turns

The authenticated `POST /v3/turns` endpoint streams server-sent events. `TurnRequest::new` starts with no tools and **no workspace access**. `workspace: None` never inherits a server directory. File tools and Bash require an explicit absolute directory via `WorkspaceConfig::read_only`, `::writable` or `::unsandboxed`. The workspace is not registered. Server restrictions still apply.

Supply optional system text, prior messages and server-provided `TurnTool` values. `request.limits.max_rounds` and `request.limits.timeout_seconds` default to 32 tool rounds and 600 seconds; tighter server limits apply. The workspace and limits fields are now nested on the wire. Restart the server after upgrading the client.

Read progress with `next()` or call `finish().await?` directly. `finish` consumes remaining events and returns the final `answer`, new `messages` (including input and tool results), and aggregate assistant `usage`. Append `messages` to your own history to continue. Dropping the stream cancels execution.

## Embed an agent

The [calendar example](crates/celeste-agent/examples/calendar.rs) captures application state in a tool without a workspace. `Agent::step(&messages)` returns the authoritative assistant message and optional tool answers. Append both before the next step.

`Agent::run(prompt)` and spawned conversations allow 1,024 rounds per turn by default. If the model still needs another round, Celeste asks for a final answer without tools, including any unfinished work. `Run::rounds` includes this extra request. The separate 10-minute timeout covers the entire turn. Use `AgentBuilder::limits` to change either default; `None` removes the limit. The server defaults both limits to unlimited and reads them from `max_turns` (rounds per turn) and `max_duration` (seconds) in `config.ron`.

`agent.spawn()` returns a conversation handle. Use `say` to queue a turn, `interject` to steer, `drop_queued` to remove a pending message by its `QueueId`, `retry` to resume the last interrupted turn, and `next` to read ordered events. `EventKind::QueueUpdated` carries the current pending list and `EventKind::TurnFinished` reports each turn's outcome. Persist committed messages, not streaming deltas. The low-level `Supervisor::spawn` only grants tools explicitly named in `SpawnSpec::with_tools`. For named delegation, pass definitions such as `Subagent::new("reviewer").description("Review changes").prompt("Find regressions").tools(["read"])` to `AgentBuilder::subagents`, then use `try_build()?.spawn()`. The optional `.model(...)` takes an `Arc<dyn Model>`. Delegation tools require the live thread mailbox; `step` and `run` do not advertise them.

Use `handle.compact("")` for a general checkpoint or `handle.compact("Keep the failing test names")` to add instructions. Remote sessions expose the same method asynchronously. Compaction and configuration are recorded in the same unified `History` as committed messages: persist `HistoryItem::Message` / `EventKind::Committed`, `HistoryItem::Compaction` / `EventKind::CompactionStarted` and `CompactionEnded`, and `HistoryItem::Configured` / `EventKind::Configured`. `Checkpoint::covered_messages` is an absolute count from the beginning of the model-message projection, not a delta. `History::latest_checkpoint` derives the active checkpoint from the latest completed compaction record. Restore with `agent.with_transcript(history)` or `agent.with_history(messages).with_checkpoint(checkpoint)`. `Run` returns both the full messages and the unified `history`.

`AgentBuilder::compaction` accepts a `CompactionPolicy` or your own `Compactor`. The latter can decide when to compact, which messages to show, and how to write the checkpoint. `compact` receives `None` for automatic requests and `Some(instructions)` for manual ones, including an empty string for bare `/compact`.

For an editor that owns its tools but delegates model access to Celeste, substitute a remote model in the builder:

```rust
let client = celeste_client::Client::local()?;
let model = client.model("deepseek", "deepseek-flash");
let agent = celeste_agent::Agent::builder(std::sync::Arc::new(model))
    .tools(std::sync::Arc::new(editor_tools))
    .build();
let answer = agent.run("Explain this selection").await?;
```

The editor executes tools locally. The server receives the completion requests, including tool definitions and results, but does not create a session. To move the conversation and tool execution to the server instead:

```rust
let workspace = client.create_workspace(std::env::current_dir()?).await?;
let session = client.create_session(workspace.id, "Review").await?;
let options = celeste_client::SessionOptions::new("deepseek", "deepseek-flash");
let mut thread = client.create_thread(session.id, options).await?;
let id = thread.id();
thread.say(celeste_core::Message::user("Review today's notes")).await?;
```

Use `thread.next_event().await?` for agent events and approval requests. Answer each approval with `thread.decide(approval.id, allow).await?`. Dropping the attachment does not cancel the thread. Use `client.threads(session.id).await?` to discover threads and `client.attach(id).await?` to reconnect. The attachment snapshot contains the unified history items and turn status at connection time; consume events for later changes. After restart the server restores saved history and model settings, not in-flight work; an interrupted turn is recorded as interrupted.

`client.fork_thread(id).await?` returns `ThreadInfo`; attach to its `id` to start asking questions. `fork_point` counts inherited messages. Use `client.set_thread_title(id, title)`, `client.promote_thread(id)` and `client.delete_thread(id)` to manage threads. `client.set_title(session.id, title)` targets the current main thread or the future main thread of an empty session. `ServerEvent::ThreadUpdated` carries thread title changes; `SessionUpdated` carries the main thread ID, derived title and approval setting.

## Give an agent workspace access

Choose capabilities when constructing the toolbox. Register only the tools the agent needs:

```rust
let workspace = celeste_tools::Workspace::new(project_dir)?;
let read_only = celeste_core::Toolbox::new().with(celeste_tools::Read::new(workspace.clone()))?;
let file_tools = celeste_tools::files(workspace.clone())?;
let coding_tools = celeste_tools::coding(workspace)?;
```

`files` provides `read`, atomic writes and targeted edits. `read` detects text, PNG, JPEG, GIF, WebP and PDF by content. Images and native documents are stored with the tool result, so replay uses the original bytes even if the file changes. File tools accept relative paths, reject parent traversal and links, and open files relative to a pinned workspace directory on Unix. Text reads are limited to 64 MiB and images to 50 MiB. Choose the root yourself, not from model input. Use a dedicated project directory without secrets, sensitive mounts or untrusted concurrent writers.

`coding` also grants Bash. This lets the model modify or delete project files, including repository configuration. Review changes before running anything from that directory outside confinement. The standalone `celeste_tools::bash` tool has no unsandboxed or background mode; the server wraps it with the unified `bash` tool that can request unsandboxed execution through approval. Calls default to 120 seconds and 40,000 captured bytes, with ceilings of 600 seconds and 1,000,000 bytes. Use `files` when a shell is unnecessary.

The shell uses `/usr/bin/sandbox-exec` on macOS and `/usr/bin/bwrap` on Linux. Linux requires Bubblewrap with `--bind-fd`, `--ro-bind-fd` (read-only turns) and `--disable-userns`, working user namespaces, and kernel support for the descriptor and syscall restrictions. If the launcher or a required restriction is unavailable, the call fails rather than running directly. Other platforms do not offer Bash.

Each sandboxed command gets a private temporary directory, a minimal environment, no inherited standard input and no network access. Common toolchains and build inputs are visible read-only: Rust (`~/.cargo/bin`, `~/.rustup` and the Cargo registry/git caches), plus present system/compiler locations such as `/opt/homebrew`, `/usr/local`, `/Library/Developer/CommandLineTools` or Xcode, `/usr/include`, and Linux `/usr`, `/bin`, `/lib`, `/etc/ld.so.cache`, `/etc/alternatives`, `/etc/localtime` and `/etc/ssl/certs`. `HOME` and `TMPDIR` point to separate fresh subdirectories inside a scratch directory **per Bash call**, not per thread or agent. On macOS its path changes (`/private/tmp/...`), while `CARGO_HOME` uses a stable read-only shim for the `Sandbox` instance so Cargo's incremental build cache stays warm without allowing writes between calls; on Linux a new private filesystem is mounted at `/tmp` for each call with `HOME=/tmp/home`, `TMPDIR=/tmp/tmp` and `CARGO_HOME=/tmp/.cargo`. Home configuration, temporary files and writable caches disappear between calls, even for the same agent. Use the workspace for files that must persist, or run dependent steps together in one call. Credentials, the rest of the home directory, other caches and environment variables remain hidden. The sandbox limits elapsed time and captured output, not memory, disk usage or process count. It is not a VM. Run `cargo test -p celeste-sandbox` on each deployment host to verify its local confinement behavior.

## Server boundaries

The local server uses HTTP for resource operations, SSE for completions and turns and WebSockets for live threads. It binds to IPv4 loopback. Authentication is not encryption: do not expose the port to the network. All authenticated clients share access. Keep `storage/server.ron` private; it contains the local authentication secret. Restart the server after upgrading so the client can find the file in its new location.

Under `$XDG_CONFIG_HOME/celeste` or `~/.config/celeste`, `storage/celeste.sqlite3` holds provider registrations, keychain account references, cached model metadata, workspaces, sessions, auto-approval settings, thread settings, unified history items and turn status. This database is not encrypted. Provider updates write only to SQLite and the OS keychain. On first initialization the server imports legacy `sessions/*.json` transactionally and leaves the original files as backups. Upgrading preserves existing file data but removes access to legacy assets through the chat and API. Old unbound workspaces stay unbound. All prior approval modes, including read-only, become **auto-approval off**. This allows workspace changes without prompting but does not carry over grants for host access. Existing sessions keep their previous main thread (lowest ID), title and title lock. Other existing threads get independent, editable names. Restart the server after upgrading: the client and server must both use protocol v13.

The CLI server binds tools to each session's canonical workspace directory, never the daemon's working directory. Different paths resolving to the same directory share one workspace. Use a project directory separate from server configuration and storage. Embedders opt in via `with_configured_workspace()`. Legacy unbound sessions have no tools unless a fallback `read_only_workspace` or `coding_workspace` is configured.

In `config.ron`, `title_model: Current` uses the chat model (default). Use `title_model: Disabled` to avoid the extra request, or `Named` to send the prompt excerpt to a specific provider and model. `review_model` names the provider and model used to review approval-gated tool calls when auto-approval is on; when omitted, the thread's current provider and model are used. Review requests have no tools and are not added to the thread history. Restart the server after changing these settings.

`max_turns` and `max_duration` in `config.ron` cap the model rounds and wall-clock seconds of one turn. Both default to unlimited (`None`); set `Some(12)` or `Some(1800)` to restore a cap. Changes apply to threads opened after the server reloads configuration.

`compaction` in `config.ron` controls the server defaults. `automatic: false` leaves manual compaction available. `threshold_percent: Some(75)` overrides the automatic trigger (1 to 99). By default Celeste reserves 20% of the window, or 20,000 tokens above 200,000. `tail_tokens` targets the amount kept verbatim, normally 15% of the window, capped at 25%. Short conversations can be summarized in full on request. `prune_tool_results` independently shortens older large tool outputs in model requests when history reaches 60% of the window. `prompt: Some("...")` replaces the checkpoint system prompt; `/compact` instructions are still appended separately.

Example `config.ron` with a separate title model, reviewer and optional host commands:

```ron
(
    title_model: Named(provider: "deepseek", model: "deepseek-flash"),
    review_model: Some((provider: "deepseek", model: "deepseek-flash")),
    compaction: (threshold_percent: Some(75), tail_tokens: Some(16000)),
    coding_workspace: Some("/absolute/project/path"),
    sandbox_paths: ["/opt/local/toolchain"],
    host_commands: {"platform": ["/usr/bin/uname", "-s"]},
)
```

`sandbox_paths` lists extra host directories exposed read-only in the workspace sandbox. Each entry must be an absolute existing path; the directory and its `bin` subdirectory (when present) are readable and executable, and `bin` (or the directory itself when it has no `bin`) is added to `PATH`. Credentials and the rest of the home directory stay hidden. `host_commands` enables named `uname` or `date` probes. It is disabled by default. The agent can select a name but cannot supply arguments; probes run outside the sandbox with a minimal fixed command.

### System prompts

Built-in chat and default realtime assistants share [Celeste’s persona](assets/persona.md). For realtime connections without application instructions, the server appends your config directory’s `persona.md` and, for audio output, adds [spoken delivery guidance](assets/voice.md). A config `voice.md` replaces the delivery guidance (empty disables it). Reconnect to pick up edits. Explicit realtime `.instructions(...)` replaces Celeste’s identity and skips both personal files; audio output still gets the built-in delivery guidance. Workspace chat keeps its separate override rules below.

`prompt.md` in the config directory replaces the system prompt for `celeste chat`, and `ask.md` replaces the shorter one `celeste ask` uses. Without them Celeste uses its built-in prompts. An empty file means a deliberately blank prompt; a file that exists but cannot be read is an error rather than a silent fallback. A system prompt set by an API client (`SessionOptions.system`) wins over `prompt.md`. `persona.md` in the config directory is appended to the chat system prompt whichever prompt is in effect, including the built-in default, `prompt.md` and a client-supplied system prompt. A missing or empty `persona.md` adds nothing; a file that exists but cannot be read is an error.

A chat system prompt ends with a machine-written `<environment>` block naming the current UTC time and the model, rendered when the thread opens. While the thread lives, the model is kept current by the same `<environment>` block, added to the first request of a turn and only when the time or the model has changed since the model was last told. Neither copy is written to the history: the transcript and SQLite hold only what the user and the model said. Editing `prompt.md` or `persona.md` affects the next thread opened, not a thread already running.

### Workers

The model is who you talk to. The optional worker is who it can delegate to. Click either field in the header or use `/model` and `/worker`. Both pickers open on the current selection. Type to filter, use ↑/↓ to select, ←/→ to cycle through supported reasoning levels, Ctrl-B for a token budget where supported, Enter to apply, and Esc to cancel. `default` leaves reasoning to that provider; it is not the same as `off`.

**None** is the first entry in `/worker` and the initial setting. Choose it or type `/worker none` to disable delegation. There is no inherit mode. You can deliberately select the same provider and model for both, with independent reasoning settings. The configured worker is used for every new worker instance; changing it never changes existing instances or the main model. Turning workers off prevents new assignments without interrupting outstanding work. The parent can still answer questions from active workers.

**Favourites** are global. Ctrl-F saves the highlighted provider, model and reasoning, updates a favourite if its effort changed, or removes a matching favourite. They appear first in both pickers (below None for workers). Applying a different effort with Enter does not modify your favourite. Matching model names from different providers remain distinct.

**On the session list**, changes set the defaults for new sessions, saved in SQLite across launches. CLI model and reasoning overrides take precedence at startup. **Inside a thread**, changes apply only to that thread. `/new` uses the new-session defaults, a sibling created via `/threads` starts with the active thread’s settings, and `/fork` copies the saved settings along with history, not running workers. Returning to the session list restores the defaults.

The transcript shows `delegate`, `follow_up` and `close`, but only shows `workers`, `inspect` and `wait_for` if they fail. Worker reports start as one-line previews. Click a report header to expand or collapse its Markdown body. Questions and failures start expanded. `/workers` shows live and idle workers, their tasks and queued follow-ups. Select one with ↑/↓ and use Ctrl-X to stop it. Esc or `/back` returns to chat. The header shows when the parent is waiting. Steering interrupts a wait immediately without stopping workers; cancelling the turn stops its outstanding delegated work. A turn cannot finish successfully until worker reports have been delivered and the parent has responded. Idle conversations remain available for follow-up until closed or the live thread is torn down.

Workers share the workspace, ordinary tools, instructions and approval policy but have separate histories and cannot delegate. The parent must include relevant decisions and plan steps in each assignment. A blocked worker can use `ask_parent` to pause for clarification. The question interrupts a wait and appears in the transcript. The next `send_worker` to that worker after the parent sees the question answers it in place, rather than queuing another task. A worker may send task text, instructions and tool results to a different provider. Worker requests may incur charges. `max_workers` in `config.ron` limits concurrent work (default 6). The application no longer loads `agents/*.ron` or uses saved role selections. Existing files are left untouched and old threads open with workers off. The embedded `celeste-agent` API still supports named subagent roles.

### Skills

Skills are folders holding a `SKILL.md` with instructions for a particular kind of task. Celeste looks in `<config_dir>/skills` (by default `~/.config/celeste/skills`) and, at the workspace root, in `.agents/skills` and `.skills`. Later roots win when names collide, so a workspace skill overrides a user skill and `.skills` overrides `.agents/skills`. Only the first `---` frontmatter block is read, and only `name` and `description` from it; without a name the folder name is used, and entries without a readable non-empty body are ignored.

The model sees the skill names and descriptions in the `skill` tool's description and loads a skill by name. The tool returns `SKILL.md` and, when passed a `file` path relative to the skill's folder, any other file in that folder. Reads stay inside the skill's folder and reject absolute paths, parent traversal and symlinks. The tool is read-only, needs no approval and is only offered when at least one skill is found. Discovery runs when a thread opens, so adding or editing skills applies to the next thread opened.

### Web tools

New sessions offer `web_fetch(url, max_chars?)` for public HTTP(S) pages. By default Celeste fetches directly, converts HTML to Markdown and accepts text and JSON. It checks addresses at connection time, rejects non-public destinations, rechecks redirects (up to five) and does not use system proxies or browser credentials. No JavaScript is executed. The default output limit is 20,000 content characters (maximum 100,000). Web calls have a 30-second deadline and a 5 MiB response limit.

Run `celeste provider add deepseek` with an API key **before creating a session** to use DeepSeek for both `web_fetch` and `web_search(query, count?)` with any chat model. Search returns ranked links and summaries (default 5, maximum 10). The URL or query goes to DeepSeek and may incur API charges. A catalog-only entry without a stored key does not enable these APIs. Keys are read from the keychain at execution time. DeepSeek errors never trigger a direct fetch.

The web tool set is fixed at session creation across threads, forks, `/model` changes and restarts. Start a new session after registering DeepSeek or upgrading from a version without web tools. No changes to the Bash sandbox are needed. Check URLs and queries for private data before approving: targets and returned content can appear in model requests and saved history. The automatic reviewer is instructed to allow routine task-related research and flag suspicious requests.

### Session permissions

| Server-managed coding tools | Auto-approval off (default) | Auto-approval on |
| --- | --- | --- |
| Read, view, write or edit workspace files | Allowed | Allowed |
| `bash` in the workspace sandbox | Allowed | Allowed |
| `web_fetch` and `web_search` | Ask each time | Reviewer decides: allow, ask, or deny |
| Read, view, write or edit outside the workspace | Ask each time | Reviewer decides: allow, ask, or deny |
| `bash` with `unsandboxed: true`, or a host probe | Ask each time | Reviewer decides: allow, ask, or deny |

Approval requests appear in a dialog over the chat. When the reviewer asks for confirmation, its reason is shown with the request. Review the path, command, URL or search query, using the arrow keys or mouse wheel to scroll long requests to the end. Click **Approve** or press Ctrl-Y to allow that call once. Click **Deny** or press Ctrl-N or Esc to refuse it. Unanswered requests expire after two minutes. The toggle applies to all threads in the session, survives restarts and does not approve pending requests. API clients can change it with `client.set_auto_approve(session.id, enabled)`.

The reviewer is told what the sandbox withholds: only the workspace and a private temporary directory are writable, only a fixed set of system paths and read-only toolchain locations (Rustup/Cargo toolchains and Cargo caches, plus present compiler prefixes) are readable, and the sandbox has no network access, no access to the rest of the home directory, credentials, other caches or inherited environment. A request to run `cargo` updates, package installs, network-dependent tests or other host-installed tools outside the sandbox is therefore not treated as suspicious by itself; the reviewer judges the command and its effects instead.

**Enable only for trusted work.** Unsandboxed commands run as your OS user and can read secrets, delete files and send data over the network. File contents and command output can reach the model and saved history. Turning auto-approval off does not stop a command already running or undo changes. A reviewer denial or a failure to reach the reviewer does not bypass these boundaries.

Server file tools accept absolute paths or paths relative to the workspace. External requests show the normalized absolute target. File tools reject symlinks and hard-linked files. `read` replaces `view_image`. It rejects images over 50 MiB or 50 megapixels and downsizes or re-encodes images over 3 MiB or 1568 pixels on the long edge. Re-encoding an animated GIF or WebP keeps only its first frame.

`read` accepts unencrypted PDFs up to 3 MiB and 32 pages. On OpenAI, Mistral and OpenRouter models with PDF input, the whole document is sent to the provider. Other models receive locally extracted text without visual layout. Use `offset: 1` to request text explicitly and `offset`/`limit` to page through lines. There is no OCR. The combined attachment limit per tool round is 8 MiB. Unsupported attachments in new user input produce a completion error. Switching models omits unsupported historical attachments from requests without rewriting saved history.

Refresh an existing registration with `celeste provider add <id> --catalog-only` to cache the model’s input modalities. Without catalog metadata, Celeste uses endpoint defaults; DeepSeek requires an explicit image capability. Codex and Fireworks use text extraction for PDFs.

There is one `bash` tool: it runs in the workspace sandbox by default and accepts optional `timeout` (1 to 600 seconds, default 120). Setting `unsandboxed: true` is a **request** to run outside the sandbox, not a permission: it still goes through approval (a person or the reviewer) and can be denied. Sandboxed calls never fall back to unsandboxed execution. The unsandboxed runner pins the workspace root, inherits the server environment and limits each output stream to 40,000 bytes. Configuring `read_only_workspace` keeps that tree read-only and disables external file tools and unsandboxed `bash` requests across the server.

## Verification

`cargo test --workspace` runs offline-capable tests with scripted models. [The layer integration test](crates/celeste-server/tests/layers.rs) exercises both a local calendar agent with a remote model and a persistent server agent with a read-only workspace. Live provider tests are ignored by default.
