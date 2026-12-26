use std::{future::Future, path::Path, sync::Arc, time::Duration};

use celeste_client::{Client, VoiceEvent, VoiceReceiver};
use celeste_core::{CompletionRequest, Role, Script, ScriptedModel, ToolCall, ToolSpec};
use celeste_protocol::{
    ModelConfig,
    voice::{Event, RealtimeOptions},
};
use celeste_server::{Config, Server, config::TitleModel};
use serde_json::json;
use tokio::{task::JoinHandle, time::timeout};

const EVENT_TIMEOUT: Duration = Duration::from_secs(10);
const TEST_TIMEOUT: Duration = Duration::from_secs(30);

fn lookup_tool() -> ToolSpec {
    ToolSpec {
        name: "lookup".into(),
        description: "Look up a value for the client".into(),
        schema: json!({
            "type": "object",
            "properties": { "query": { "type": "string" } },
            "required": ["query"]
        }),
    }
}

fn options(instructions: Option<&str>, tools: Vec<ToolSpec>) -> RealtimeOptions {
    RealtimeOptions {
        model: Some(ModelConfig::new("scripted", "main")),
        instructions: instructions.map(str::to_owned),
        tools,
        ..RealtimeOptions::default()
    }
}

async fn serve(dir: &Path, model: Arc<ScriptedModel>) -> (Client, JoinHandle<()>) {
    Config {
        title_model: TitleModel::Disabled,
        ..Config::default()
    }
    .save(&dir.join(Config::FILE_NAME))
    .unwrap();
    let listener = Server::load_or_init_in(dir)
        .unwrap()
        .with_resolver(move |_, _| Ok(model.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let task = tokio::spawn(async move { listener.serve().await.unwrap() });
    (client, task)
}

async fn bounded<F: Future>(future: F) -> F::Output {
    timeout(TEST_TIMEOUT, future)
        .await
        .expect("realtime test timed out")
}

async fn next_event(receiver: &mut VoiceReceiver) -> Event {
    match timeout(EVENT_TIMEOUT, receiver.next())
        .await
        .expect("timed out waiting for a realtime event")
        .expect("realtime receive failed")
    {
        VoiceEvent::Control(event) => event,
        VoiceEvent::Audio { id, samples } => {
            panic!(
                "text-only realtime sent audio for response {id} ({} samples)",
                samples.len()
            )
        }
    }
}

#[derive(Default)]
struct Exchange {
    ids: Vec<u64>,
    text: String,
    tool_calls: Vec<(u64, ToolCall)>,
    tool_cancels: Vec<u64>,
    interrupted: Vec<u64>,
    done: bool,
}

impl Exchange {
    fn current_id(&self) -> u64 {
        *self.ids.last().expect("no ResponseStarted")
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::ResponseStarted { id } => {
                if let Some(last) = self.ids.last() {
                    assert_ne!(*last, id, "duplicate ResponseStarted");
                }
                self.ids.push(id);
            }
            Event::Text { id, text } => {
                assert_eq!(id, self.current_id(), "Text for the wrong response");
                self.text.push_str(&text);
            }
            Event::ToolCall { request, call } => self.tool_calls.push((request, call)),
            Event::ToolCancel { request } => self.tool_cancels.push(request),
            Event::Interrupted { id } => {
                assert!(
                    self.ids.contains(&id),
                    "Interrupted for an unknown response"
                );
                assert!(self.interrupted.is_empty(), "duplicate Interrupted");
                self.interrupted.push(id);
            }
            Event::Done { id } => {
                assert_eq!(id, self.current_id(), "Done for the wrong response");
                assert!(!self.done, "duplicate Done");
                self.done = true;
            }
            Event::Activity { .. } | Event::Tool { .. } => {}
            Event::Error { message } => panic!("realtime error: {message}"),
            Event::Ready { .. } => panic!("Ready should be consumed by Client::realtime"),
            other => panic!("unexpected realtime event: {other:?}"),
        }
    }
}

async fn wait_tool_call(receiver: &mut VoiceReceiver, exchange: &mut Exchange) -> (u64, ToolCall) {
    let before = exchange.tool_calls.len();
    while exchange.tool_calls.len() == before {
        assert!(!exchange.done, "response ended before the tool call");
        let event = next_event(receiver).await;
        exchange.apply(event);
    }
    exchange.tool_calls[before].clone()
}

async fn wait_done(receiver: &mut VoiceReceiver, exchange: &mut Exchange) {
    while !exchange.done {
        let event = next_event(receiver).await;
        exchange.apply(event);
    }
}

async fn wait_interrupted(receiver: &mut VoiceReceiver, exchange: &mut Exchange) {
    while exchange.interrupted.is_empty() {
        assert!(!exchange.done, "an interrupted response must not send Done");
        let event = next_event(receiver).await;
        exchange.apply(event);
    }
}

async fn wait_cancelled_tool(receiver: &mut VoiceReceiver, exchange: &mut Exchange, request: u64) {
    let mut interrupted = false;
    while exchange.tool_cancels.is_empty() {
        assert!(!exchange.done, "an interrupted response must not send Done");
        let event = next_event(receiver).await;
        match &event {
            Event::Interrupted { .. } => interrupted = true,
            Event::ToolCancel { request: cancelled } => {
                assert!(interrupted, "ToolCancel must follow Interrupted");
                assert_eq!(*cancelled, request);
            }
            _ => {}
        }
        exchange.apply(event);
    }
    assert!(interrupted, "ToolCancel arrived without Interrupted");
    assert_eq!(exchange.tool_cancels, vec![request]);
    assert!(!exchange.done, "an interrupted response must not send Done");
}

fn last_user_text(request: &CompletionRequest) -> String {
    request
        .messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .map(|message| message.text())
        .unwrap_or_default()
}

#[tokio::test]
async fn custom_instructions_are_used_and_no_workspace_is_created() {
    bounded(async {
        let dir = tempfile::tempdir().unwrap();
        let model = Arc::new(ScriptedModel::new(vec![Script::says("Hello.")]));
        let (client, task) = serve(dir.path(), model.clone()).await;
        let before = client.workspaces().await.unwrap();
        for workspace in &before {
            assert!(client.sessions(workspace.id).await.unwrap().is_empty());
        }

        let instructions = "CUSTOM_INSTRUCTION_MARKER: answer briefly.";
        let voice = client
            .realtime(options(Some(instructions), Vec::new()))
            .await
            .unwrap();
        assert!(
            voice.tools().is_empty(),
            "unexpected tools: {:?}",
            voice.tools()
        );
        let (mut sender, mut receiver) = voice.split();
        sender.say("hi").await.unwrap();
        let mut exchange = Exchange::default();
        wait_done(&mut receiver, &mut exchange).await;
        assert_eq!(exchange.text, "Hello.");
        assert!(exchange.tool_calls.is_empty());
        assert!(exchange.interrupted.is_empty());

        let requests = model.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        let system = request
            .system
            .as_deref()
            .expect("custom instructions should set request.system");
        assert!(
            system.contains(instructions),
            "custom instructions missing from system prompt: {system:?}"
        );
        assert!(request.tools.is_empty());
        assert_eq!(request.messages.len(), 1);
        assert_eq!(request.messages[0].role, Role::User);
        assert_eq!(request.messages[0].text(), "hi");

        assert_eq!(client.workspaces().await.unwrap(), before);
        assert!(client.list().await.unwrap().is_empty());
        task.abort();
    })
    .await;
}

#[tokio::test]
async fn client_tool_callback_triggers_second_round_and_preserves_history() {
    bounded(async {
        let dir = tempfile::tempdir().unwrap();
        let model = Arc::new(ScriptedModel::new(vec![
            Script::calls(vec![ToolCall::new(
                "call-1",
                "lookup",
                json!({ "query": "weather" }),
            )]),
            Script::says("It is sunny."),
            Script::says("Tomorrow is cloudy."),
        ]));
        let (client, task) = serve(dir.path(), model.clone()).await;
        let instructions = "CUSTOM_TOOL_INSTRUCTION";
        let tool = lookup_tool();
        let voice = client
            .realtime(options(Some(instructions), vec![tool.clone()]))
            .await
            .unwrap();
        assert_eq!(voice.tools(), &["lookup".to_owned()]);
        let (mut sender, mut receiver) = voice.split();

        sender.say("What is the weather?").await.unwrap();
        let mut exchange = Exchange::default();
        let (request, call) = wait_tool_call(&mut receiver, &mut exchange).await;
        assert_eq!(request, 1);
        assert_eq!(call.id, "call-1");
        assert_eq!(call.name, "lookup");
        assert_eq!(call.arguments, json!({ "query": "weather" }));
        assert!(!exchange.done);
        assert!(exchange.tool_cancels.is_empty());

        let requests = model.requests();
        assert_eq!(
            requests.len(),
            1,
            "the server must wait for the client result before the next model round"
        );
        assert_eq!(requests[0].tools, vec![tool.clone()]);
        let system = requests[0].system.as_deref().expect("system prompt");
        assert!(system.contains(instructions), "system prompt: {system:?}");
        assert_eq!(last_user_text(&requests[0]), "What is the weather?");

        sender
            .respond(request, Ok("sunny, 22C".to_owned()))
            .await
            .unwrap();
        wait_done(&mut receiver, &mut exchange).await;
        assert_eq!(exchange.text, "It is sunny.");

        let requests = model.requests();
        assert_eq!(
            requests.len(),
            2,
            "a client tool result must start an automatic second model round"
        );
        let second = &requests[1];
        celeste_core::check(&second.messages).unwrap();
        assert_eq!(last_user_text(second), "What is the weather?");
        let calls = second
            .messages
            .iter()
            .flat_map(|message| message.tool_calls())
            .collect::<Vec<_>>();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "call-1");
        assert_eq!(calls[0].name, "lookup");
        let results = second
            .messages
            .iter()
            .flat_map(|message| message.tool_results())
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "call-1");
        assert_eq!(results[0].tool, "lookup");
        assert_eq!(results[0].text(), "sunny, 22C");
        assert!(
            !results[0].is_error(),
            "unexpected tool error: {:?}",
            results[0]
        );

        // A duplicate reply after the turn completed must not start another round.
        sender
            .respond(request, Ok("DUPLICATE_RESULT".to_owned()))
            .await
            .unwrap();
        sender.say("And tomorrow?").await.unwrap();
        let mut next = Exchange::default();
        wait_done(&mut receiver, &mut next).await;
        assert_eq!(next.text, "Tomorrow is cloudy.");
        assert_ne!(next.current_id(), exchange.current_id());

        let requests = model.requests();
        assert_eq!(requests.len(), 3);
        let third = &requests[2];
        celeste_core::check(&third.messages).unwrap();
        assert_eq!(last_user_text(third), "And tomorrow?");
        let transcript = third
            .messages
            .iter()
            .map(|message| message.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(transcript.contains("What is the weather?"));
        assert!(
            third
                .messages
                .iter()
                .flat_map(|m| m.tool_results())
                .any(|r| r.id == "call-1" && r.text() == "sunny, 22C")
        );
        assert!(transcript.contains("It is sunny."));
        assert!(!transcript.contains("DUPLICATE_RESULT"), "{transcript:?}");
        assert_eq!(
            third
                .messages
                .iter()
                .filter(|message| message.role == Role::User)
                .count(),
            2
        );
        assert_eq!(third.tools, vec![tool]);
        for workspace in client.workspaces().await.unwrap() {
            assert!(client.sessions(workspace.id).await.unwrap().is_empty());
        }
        assert!(client.list().await.unwrap().is_empty());
        task.abort();
    })
    .await;
}

#[tokio::test]
async fn client_tool_error_is_returned_to_the_model() {
    bounded(async {
        let dir = tempfile::tempdir().unwrap();
        let model = Arc::new(ScriptedModel::new(vec![
            Script::calls(vec![ToolCall::new(
                "call-err",
                "lookup",
                json!({ "query": "denied" }),
            )]),
            Script::says("The tool was refused."),
        ]));
        let (client, task) = serve(dir.path(), model.clone()).await;
        let voice = client
            .realtime(options(None, vec![lookup_tool()]))
            .await
            .unwrap();
        assert_eq!(voice.tools(), &["lookup".to_owned()]);
        let (mut sender, mut receiver) = voice.split();

        sender.say("look it up").await.unwrap();
        let mut exchange = Exchange::default();
        let (request, call) = wait_tool_call(&mut receiver, &mut exchange).await;
        assert_eq!(request, 1);
        assert_eq!(call.id, "call-err");
        sender
            .respond(request, Err("denied by the client".to_owned()))
            .await
            .unwrap();
        wait_done(&mut receiver, &mut exchange).await;
        assert_eq!(exchange.text, "The tool was refused.");

        let requests = model.requests();
        assert_eq!(requests.len(), 2);
        celeste_core::check(&requests[1].messages).unwrap();
        let results = requests[1]
            .messages
            .iter()
            .flat_map(|message| message.tool_results())
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "call-err");
        assert!(
            results[0].is_error(),
            "expected error result: {:?}",
            results[0]
        );
        assert!(
            results[0].text().contains("denied by the client"),
            "error text missing: {:?}",
            results[0]
        );
        task.abort();
    })
    .await;
}

#[tokio::test]
async fn interrupting_a_pending_tool_cancels_it_and_stale_results_do_not_replay() {
    bounded(async {
        let dir = tempfile::tempdir().unwrap();
        let model = Arc::new(ScriptedModel::new(vec![
            Script::calls(vec![ToolCall::new(
                "slow-1",
                "lookup",
                json!({ "query": "slow" }),
            )]),
            Script::says("Next answer."),
        ]));
        let (client, task) = serve(dir.path(), model.clone()).await;
        let voice = client
            .realtime(options(None, vec![lookup_tool()]))
            .await
            .unwrap();
        assert_eq!(voice.tools(), &["lookup".to_owned()]);
        let (mut sender, mut receiver) = voice.split();

        sender.say("Start the slow tool.").await.unwrap();
        let mut exchange = Exchange::default();
        let (request, call) = wait_tool_call(&mut receiver, &mut exchange).await;
        assert_eq!(request, 1);
        assert_eq!(call.id, "slow-1");
        assert_eq!(model.requests().len(), 1);

        sender.interrupt().await.unwrap();
        wait_cancelled_tool(&mut receiver, &mut exchange, request).await;
        assert_eq!(exchange.interrupted.len(), 1);
        assert_eq!(exchange.tool_cancels, vec![request]);
        assert!(!exchange.done, "interrupted tool turn must not send Done");
        assert_eq!(
            model.requests().len(),
            1,
            "cancelling a pending tool must not start another model round"
        );

        sender
            .respond(request, Ok("STALE_RESULT".to_owned()))
            .await
            .unwrap();
        sender
            .respond(request, Err("STALE_ERROR".to_owned()))
            .await
            .unwrap();

        sender.say("What now?").await.unwrap();
        let mut next = Exchange::default();
        wait_done(&mut receiver, &mut next).await;
        assert_eq!(next.text, "Next answer.");
        assert_ne!(next.current_id(), exchange.current_id());
        assert!(next.tool_calls.is_empty());

        let requests = model.requests();
        assert_eq!(
            requests.len(),
            2,
            "stale tool results must not trigger a model round"
        );
        let second = &requests[1];
        celeste_core::check(&second.messages).unwrap();
        assert_eq!(last_user_text(second), "What now?");
        let transcript = second
            .messages
            .iter()
            .map(|message| message.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!transcript.contains("STALE_RESULT"), "{transcript:?}");
        assert!(!transcript.contains("STALE_ERROR"), "{transcript:?}");
        let results = second
            .messages
            .iter()
            .flat_map(|message| message.tool_results())
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "slow-1");
        assert!(
            results[0].is_cancelled(),
            "expected cancelled result: {:?}",
            results[0]
        );
        assert_eq!(
            second
                .messages
                .iter()
                .filter(|message| message.role == Role::User)
                .count(),
            2
        );
        task.abort();
    })
    .await;
}

#[tokio::test]
async fn interrupting_a_hanging_model_recovers_and_the_next_turn_works() {
    bounded(async {
        let dir = tempfile::tempdir().unwrap();
        let model = Arc::new(ScriptedModel::new(vec![
            Script::hanging("partial answer"),
            Script::says("Recovered."),
        ]));
        let (client, task) = serve(dir.path(), model.clone()).await;
        let voice = client.realtime(options(None, Vec::new())).await.unwrap();
        assert!(
            voice.tools().is_empty(),
            "unexpected tools: {:?}",
            voice.tools()
        );
        let (mut sender, mut receiver) = voice.split();

        sender.say("hang").await.unwrap();
        let mut first = Exchange::default();
        while !first.text.contains("partial") {
            assert!(!first.done, "hanging script must not finish");
            let event = next_event(&mut receiver).await;
            first.apply(event);
        }
        assert_eq!(first.text, "partial answer");

        sender.interrupt().await.unwrap();
        wait_interrupted(&mut receiver, &mut first).await;
        assert_eq!(first.interrupted, vec![first.current_id()]);
        assert!(first.tool_cancels.is_empty());
        assert!(!first.done, "interrupted response must not send Done");
        assert_eq!(model.requests().len(), 1);

        sender.say("again").await.unwrap();
        let mut next = Exchange::default();
        wait_done(&mut receiver, &mut next).await;
        assert_eq!(next.text, "Recovered.");
        assert_ne!(next.current_id(), first.current_id());

        let requests = model.requests();
        assert_eq!(
            requests.len(),
            2,
            "interrupting a hang must not start another model round"
        );
        let second = &requests[1];
        celeste_core::check(&second.messages).unwrap();
        assert_eq!(last_user_text(second), "again");
        let transcript = second
            .messages
            .iter()
            .map(|message| message.text())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(transcript.contains("hang"));
        assert!(transcript.contains("partial answer"));
        task.abort();
    })
    .await;
}

#[tokio::test]
async fn disconnect_during_tool_tears_down_and_server_remains_usable() {
    bounded(async {
        let dir = tempfile::tempdir().unwrap();
        let model = Arc::new(ScriptedModel::new(vec![
            Script::calls(vec![ToolCall::new(
                "drop-1",
                "lookup",
                json!({ "query": "drop" }),
            )]),
            Script::says("Fresh connection."),
        ]));
        let (client, task) = serve(dir.path(), model.clone()).await;
        let opts = options(None, vec![lookup_tool()]);
        let voice = client.realtime(opts.clone()).await.unwrap();
        assert_eq!(voice.tools(), &["lookup".to_owned()]);
        let (mut sender, mut receiver) = voice.split();
        sender.say("dropped turn").await.unwrap();
        let mut exchange = Exchange::default();
        let (request, call) = wait_tool_call(&mut receiver, &mut exchange).await;
        assert_eq!(request, 1);
        assert_eq!(call.id, "drop-1");
        assert_eq!(model.requests().len(), 1);
        drop(sender);
        drop(receiver);

        let voice = client.realtime(opts).await.unwrap();
        let (mut sender, mut receiver) = voice.split();
        sender.say("fresh turn").await.unwrap();
        let mut fresh = Exchange::default();
        wait_done(&mut receiver, &mut fresh).await;
        assert_eq!(fresh.text, "Fresh connection.");

        let requests = model.requests();
        assert_eq!(
            requests.len(),
            2,
            "disconnecting during a tool must not start another model round"
        );
        assert_eq!(
            requests[1].messages.len(),
            1,
            "a new connection must start with empty history: {:?}",
            requests[1].messages
        );
        assert_eq!(requests[1].messages[0].role, Role::User);
        assert_eq!(requests[1].messages[0].text(), "fresh turn");
        for workspace in client.workspaces().await.unwrap() {
            assert!(client.sessions(workspace.id).await.unwrap().is_empty());
        }
        assert!(client.list().await.unwrap().is_empty());
        task.abort();
    })
    .await;
}

#[tokio::test]
async fn context_refreshes_after_tools_and_notifications_wait_their_turn() {
    bounded(async {
        let dir=tempfile::tempdir().unwrap();
        let model=Arc::new(ScriptedModel::new(vec![
            Script::calls(vec![ToolCall::new("lookup-1","lookup",json!({"query":"selected"}))]),
            Script::says("Found it."), Script::says("Build passed."), Script::says("Ready."),
        ]));
        let (client,task)=serve(dir.path(),model.clone()).await;
        let (mut sender,mut rx)=client.realtime(options(Some("Editor"),vec![lookup_tool()])).await.unwrap().split();
        sender.speak("No device").await.unwrap();
        assert!(matches!(next_event(&mut rx).await, Event::Error{message} if message.contains("audio_output")));
        sender.set_context("file","old.rs").await.unwrap();
        sender.set_context("file","start.rs").await.unwrap();
        sender.set_context("selection",json!({"line":12})).await.unwrap();
        sender.inform("panel changed").await.unwrap();
        sender.say("Look it up").await.unwrap();
        let mut turn=Exchange::default();
        let (request,_)=wait_tool_call(&mut rx,&mut turn).await;
        assert_eq!(model.requests().len(),1);
        sender.set_context("file","next.rs").await.unwrap();
        sender.remove_context("selection").await.unwrap();
        sender.notify("build completed").await.unwrap();
        sender.respond(request,Ok("ok".into())).await.unwrap();
        wait_done(&mut rx,&mut turn).await;
        assert_eq!(turn.text,"Found it.");
        let mut notification=Exchange::default();
        wait_done(&mut rx,&mut notification).await;
        assert_eq!(notification.text,"Build passed.");
        sender.clear_context().await.unwrap();
        sender.say("Next").await.unwrap();
        wait_done(&mut rx,&mut Exchange::default()).await;
        let requests=model.requests();
        assert_eq!(requests.len(),4);
        let text=|n:usize|requests[n].messages.iter().map(|m|m.text()).collect::<Vec<_>>().join("\n");
        assert!(text(0).contains("start.rs") && text(0).contains("selection") && !text(0).contains("old.rs"));
        assert!(text(1).contains("next.rs") && !text(1).contains("start.rs") && !text(1).contains("selection"));
        assert!(!text(1).contains("build completed"));
        assert!(text(2).contains("Application notification") && text(2).contains("build completed") && text(2).contains("panel changed"));
        assert!(!text(3).contains(".rs") && !text(3).contains("panel changed"));
        assert!(requests.iter().all(|r|r.system.as_deref()==Some("Editor")));
        task.abort();
    }).await;
}

mod assistant {
    use super::*;
    use celeste_client::AssistantEvent;
    use celeste_core::{CancelToken, Delta, Tool, ToolContext, ToolError, ToolOutput, Toolbox};
    use tokio::sync::mpsc;

    struct Lookup(mpsc::Sender<CancelToken>);

    #[async_trait::async_trait]
    impl Tool for Lookup {
        fn spec(&self) -> ToolSpec {
            lookup_tool()
        }
        async fn execute(
            &self,
            args: &serde_json::Value,
            ctx: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            self.0.send(ctx.cancel.clone()).await.unwrap();
            match args["query"].as_str() {
                Some("wait") => std::future::pending().await,
                Some("file") => Ok(ToolOutput::text("main.rs")),
                _ => Err(ToolError::invalid("unsupported query")),
            }
        }
    }

    fn lookup(query: &str) -> Script {
        Script::calls(vec![ToolCall::new(
            "selection-1",
            "lookup",
            json!({"query":query}),
        )])
    }

    #[tokio::test]
    async fn reasoning_is_independent_of_model_selection() {
        use celeste_client::Reasoning;
        bounded(async {
            let dir = tempfile::tempdir().unwrap();
            let model = Arc::new(ScriptedModel::new(vec![
                Script::says("one"),
                Script::says("two"),
                Script::says("three"),
            ]));
            let (client, server) = serve(dir.path(), model.clone()).await;
            let selected = ModelConfig::new("scripted", "main").with_reasoning(Reasoning::High);
            for (builder, expected) in [
                (client.assistant().reasoning(Reasoning::Low), Reasoning::Low),
                (client.assistant().model(selected.clone()), Reasoning::High),
                (
                    client.assistant().reasoning(Reasoning::Off).model(selected),
                    Reasoning::Off,
                ),
            ] {
                let mut assistant = builder.connect().await.unwrap();
                assistant.say("test").await.unwrap();
                while !matches!(
                    assistant.next().await.unwrap().unwrap(),
                    AssistantEvent::Done { .. }
                ) {}
                assert_eq!(model.requests().last().unwrap().reasoning, Some(expected));
                assistant.close().await;
            }
            server.abort();
        })
        .await;
    }

    #[tokio::test]
    async fn runs_unpolled_and_broadcasts_to_independent_observers() {
        bounded(async {
            let dir=tempfile::tempdir().unwrap();
            let model=Arc::new(ScriptedModel::new(vec![lookup("file"),Script::says("It's main.rs."), Script::says("Next.")]));
            let (client,server)=serve(dir.path(),model.clone()).await;
            let (tx,mut calls)=mpsc::channel(1);
            let mut assistant=client.assistant().model(ModelConfig::new("scripted","main")).instructions("Editor").tool(Lookup(tx)).connect().await.unwrap();
            let mut observer=assistant.subscribe();
            let editor=assistant.handle();
            let terminal=editor.clone();
            let mut state=editor.watch_state();
            editor.set_context("language","Rust").await.unwrap();
            terminal.say("What file?").await.unwrap();
            calls.recv().await.unwrap();
            // Don't touch either event cursor until the model has received the result.
            while model.requests().len()<2 {tokio::task::yield_now().await;}
            state.wait_for(|s|s.is_idle()).await.unwrap();
            assert_eq!(model.requests()[0].system.as_deref(), Some("Editor"));
            assert!(model.requests()[1].messages.iter().flat_map(|m|m.tool_results()).any(|r|r.text()=="main.rs"));
            let mut seen=Vec::new();
            loop {
                let event=assistant.next().await.unwrap().unwrap();
                assert_eq!(observer.next().await.unwrap().unwrap(),event);
                if matches!(event,AssistantEvent::Done{..}) {break;}
                seen.push(event);
            }
            assert!(matches!(&seen[..],[AssistantEvent::ResponseStarted{..},AssistantEvent::ToolStarted{..},AssistantEvent::ToolFinished{success:true,..},AssistantEvent::TextDelta(text)] if text=="It's main.rs."));
            terminal.notify("Build completed").await.unwrap();
            while !matches!(observer.next().await.unwrap(),Some(AssistantEvent::Done{id:2})) {}
            assistant.close().await;
            assert!(editor.is_closed());
            assert!(editor.say("closed").await.is_err());
            assert!(observer.next().await.unwrap().is_none());
            server.abort();
        }).await;
    }

    #[tokio::test]
    async fn custom_executor_propagates_errors_and_cancels_on_interrupt_or_drop() {
        bounded(async {
            let dir = tempfile::tempdir().unwrap();
            let model = Arc::new(ScriptedModel::new(vec![
                lookup("bad"),
                Script::says("Failed."),
                lookup("wait"),
                lookup("wait"),
            ]));
            let (client, server) = serve(dir.path(), model.clone()).await;
            let (tx, mut calls) = mpsc::channel(3);
            let executor = Toolbox::new().with(Lookup(tx.clone())).unwrap();
            assert!(
                client
                    .assistant()
                    .tool(Lookup(tx))
                    .executor(executor.clone())
                    .connect()
                    .await
                    .is_err()
            );
            let mut assistant = client
                .assistant()
                .executor(executor)
                .connect()
                .await
                .unwrap();
            assistant.say("invalid").await.unwrap();
            calls.recv().await.unwrap();
            while !matches!(
                assistant.next().await.unwrap().unwrap(),
                AssistantEvent::Done { .. }
            ) {}
            assert!(
                model.requests()[1]
                    .messages
                    .iter()
                    .flat_map(|m| m.tool_results())
                    .any(|r| r.is_error() && r.text().contains("unsupported query"))
            );
            assistant.say("wait").await.unwrap();
            let cancel = calls.recv().await.unwrap();
            assert!(assistant.state().has_pending_tools());
            assistant.interrupt().await.unwrap();
            cancel.cancelled().await;
            while !matches!(
                assistant.next().await.unwrap().unwrap(),
                AssistantEvent::Interrupted { .. }
            ) {}
            assistant.say("wait again").await.unwrap();
            let cancel = calls.recv().await.unwrap();
            let handle = assistant.handle();
            drop(assistant);
            cancel.cancelled().await;
            assert!(handle.say("no owner").await.is_err());
            server.abort();
        })
        .await;
    }

    #[tokio::test]
    async fn lagging_observer_does_not_stall_another() {
        bounded(async {
            let dir = tempfile::tempdir().unwrap();
            let mut long = Script::says("x".repeat(600));
            long.deltas = vec![Delta::Text { text: "x".into() }; 600];
            let (client, server) =
                serve(dir.path(), Arc::new(ScriptedModel::new(vec![long]))).await;
            let mut assistant = client.assistant().connect().await.unwrap();
            let mut slow = assistant.subscribe();
            assistant.say("long").await.unwrap();
            while !matches!(
                assistant.next().await.unwrap().unwrap(),
                AssistantEvent::Done { .. }
            ) {}
            assert!(matches!(slow.next().await.unwrap(),Some(AssistantEvent::Lagged(n)) if n>0));
            assert!(assistant.state().is_idle());
            assistant.close().await;
            server.abort();
        })
        .await;
    }
}
