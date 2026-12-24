mod subagents;

use super::*;
use celeste_core::{
    Attachment, Part, Script, ScriptedModel, ToolCall, ToolContext, ToolOutput, ToolResult,
    ToolSpec, check,
};
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::time::timeout;

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall::new(id, name, serde_json::json!({}))
}

struct Executor;
#[async_trait::async_trait]
impl ToolExecutor for Executor {
    fn specs(&self) -> Vec<ToolSpec> {
        ["echo", "wait"]
            .into_iter()
            .map(|name| ToolSpec {
                name: name.into(),
                description: String::new(),
                schema: serde_json::json!({}),
            })
            .collect()
    }
    async fn execute(&self, call: &ToolCall, _: &ToolContext) -> ToolResult {
        match call.name.as_str() {
            "echo" => ToolResult::ok(&call.id, &call.name, ToolOutput::text("ok")),
            "wait" => std::future::pending().await,
            _ => panic!("unexpected tool"),
        }
    }
}

fn agent(model: &Arc<ScriptedModel>) -> Agent {
    Agent::builder(model.clone())
        .tools(Arc::new(Executor))
        .system("system")
        .build()
}
async fn next(thread: &mut ThreadHandle) -> EventKind {
    let event = timeout(Duration::from_secs(3), thread.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.thread, thread.id());
    let encoded = serde_json::to_vec(&event).unwrap();
    assert_eq!(serde_json::from_slice::<Event>(&encoded).unwrap(), event);
    event.kind
}

#[tokio::test]
async fn step_commits_authoritative_message_and_run_pairs_tools() {
    let mut script = Script::says("draft");
    script.message = Some(Message::assistant("final"));
    let model = Arc::new(ScriptedModel::new(vec![
        script,
        Script::calls(vec![call("1", "echo")]),
        Script::says("done"),
    ]));
    let agent = agent(&model);
    let step = agent.step(&[Arc::new(Message::user("go"))]).await.unwrap();
    assert_eq!(step.assistant.text(), "final");
    let run = agent.run("again").await.unwrap();
    assert_eq!(run.rounds, 2);
    assert_eq!(run.text(), "done");
    check(&run.messages).unwrap();
    assert_eq!(run.messages[2].tool_results().next().unwrap().text(), "ok");
    assert_eq!(model.requests()[2].system.as_deref(), Some("system"));
}

#[tokio::test]
async fn reject_broken_history_before_requesting_a_completion() {
    let model = Arc::new(ScriptedModel::new(vec![]));
    let agent = agent(&model);
    let bad = Arc::new(Message::tool_use(vec![call("missing", "echo")]));
    assert!(matches!(
        agent.step(&[bad]).await,
        Err(AgentError::History(_))
    ));
    assert!(model.requests().is_empty());
}

#[tokio::test]
async fn round_budget_allows_one_tool_free_final_answer() {
    assert_eq!(TurnLimits::default().max_rounds, Some(1024));
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![call("1", "echo")]),
        Script::says("finished"),
    ]));
    let mut agent = agent(&model);
    agent.limits.max_rounds = Some(1);
    let run = agent.run("go").await.unwrap();
    assert_eq!(run.rounds, 2);
    assert_eq!(run.text(), "finished");
    assert_eq!(run.messages.len(), 4);
    check(&run.messages).unwrap();

    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].tools, Executor.specs());
    let final_request = &requests[1];
    assert!(final_request.tools.is_empty());
    assert_eq!(final_request.system.as_deref(), Some("system"));
    assert_eq!(final_request.messages[..3], run.messages[..3]);
    assert!(final_request.messages[3].text().contains("final answer"));
}

#[tokio::test]
async fn final_round_cannot_execute_tools_or_restrict_the_next_turn() {
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![call("1", "echo")]),
        Script::calls(vec![call("2", "unexpected")]),
        Script::says("next answer"),
    ]));
    let mut agent = agent(&model);
    agent.limits.max_rounds = Some(1);
    let mut thread = agent.spawn();
    thread.say(Message::user("go"));
    thread.say(Message::user("again"));
    let mut completed = 0;
    let mut commits = Vec::new();
    while completed < 2 {
        match next(&mut thread).await {
            EventKind::Committed { content } => commits.push(content),
            EventKind::ToolRequested { call } => assert_eq!(call.id, "1"),
            EventKind::Failed { error } => panic!("{error}"),
            EventKind::Idle {
                reason: IdleReason::TurnComplete,
            } => completed += 1,
            _ => (),
        }
    }
    check(&commits).unwrap();
    assert_eq!(commits.len(), 6);
    assert!(!commits[3].text().is_empty());
    assert_eq!(commits[5].text(), "next answer");
    let requests = model.requests();
    assert_eq!(requests[2].tools, Executor.specs());
    assert_eq!(requests[2].messages.len(), 5);
}

#[tokio::test]
async fn queued_input_and_steering_have_different_boundaries() {
    let model = Arc::new(ScriptedModel::new(vec![
        Script::hanging("partial"),
        Script::says("steered"),
        Script::says("next"),
    ]));
    let mut thread = Thread::spawn(agent(&model).with_id(ThreadId(7)));
    thread.say(Message::user("first"));
    while !matches!(next(&mut thread).await, EventKind::Delta { .. }) {}
    thread.say(Message::user("second"));
    thread.configure(SettingsChange::reasoning(Reasoning::High));
    thread.interject(Message::user("change"));
    let mut turns = vec![];
    let mut commits = vec![];
    let mut idle = 0;
    while idle < 2 {
        match next(&mut thread).await {
            EventKind::TurnStarted { turn } => turns.push(turn),
            EventKind::Committed { content } => commits.push(content.text()),
            EventKind::Idle { .. } => idle += 1,
            e @ EventKind::Failed { .. } => panic!("{e:?}"),
            _ => (),
        }
    }
    assert_eq!(turns, [TurnId(1)]);
    assert_eq!(commits, ["partial", "change", "steered", "second", "next"]);
    assert_eq!(model.requests()[1].reasoning, Some(Reasoning::High));
    thread.shutdown();
    assert!(matches!(
        next(&mut thread).await,
        EventKind::Idle {
            reason: IdleReason::Shutdown
        }
    ));
    assert!(thread.next().await.is_none());
}

#[tokio::test]
async fn cancelling_a_round_answers_running_and_unstarted_calls_before_retry() {
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![call("a", "wait"), call("b", "echo")]),
        Script::says("retry"),
    ]));
    let mut thread = agent(&model).spawn();
    thread.say(Message::user("start"));
    while !matches!(next(&mut thread).await, EventKind::ToolRequested { .. }) {}
    thread.cancel(CancelScope::Round);
    let mut ids = vec![];
    loop {
        match next(&mut thread).await {
            EventKind::ToolFinished(result) => {
                assert!(result.is_cancelled());
                ids.push(result.id);
            }
            EventKind::Idle { .. } => break,
            _ => (),
        }
    }
    assert_eq!(ids, ["a", "b"]);
    check(&model.requests()[1].messages).unwrap();
}

#[tokio::test]
async fn turn_cancel_leaves_thread_reusable_and_all_stops_it() {
    let model = Arc::new(ScriptedModel::new(vec![
        Script::hanging("x"),
        Script::says("ok"),
    ]));
    let mut thread = agent(&model).spawn();
    thread.say(Message::user("start"));
    while !matches!(next(&mut thread).await, EventKind::Delta { .. }) {}
    thread.cancel(CancelScope::Turn);
    while !matches!(next(&mut thread).await, EventKind::Idle { .. }) {}
    thread.say(Message::user("again"));
    while !matches!(next(&mut thread).await, EventKind::Idle { .. }) {}
    assert_eq!(model.requests()[1].messages[1].text(), "x");
    thread.cancel(CancelScope::All);
    assert!(matches!(
        next(&mut thread).await,
        EventKind::Idle {
            reason: IdleReason::Shutdown
        }
    ));
}

#[tokio::test]
async fn child_cannot_call_unadvertised_tools_or_outlive_parent() {
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![call("a", "wait"), call("b", "echo")]),
        Script::says("report"),
        Script::says("received"),
        Script::hanging("busy"),
    ]));
    let mut thread = agent(&model)
        .with_history([Message::user("private")])
        .spawn();
    let supervisor = thread.supervisor().clone();
    assert!(
        supervisor
            .spawn(SpawnSpec::new("no").with_tools(["unknown"]))
            .is_err()
    );
    let child = supervisor
        .spawn(SpawnSpec::new("task").with_tools(["echo"]))
        .unwrap();
    while !matches!(next(&mut thread).await, EventKind::Idle { .. }) {}
    assert_eq!(supervisor.last(child).as_deref(), Some("report"));
    let requests = model.requests();
    assert_eq!(requests[0].messages.len(), 1);
    assert_eq!(requests[0].tools.len(), 1);
    assert_eq!(requests[0].tools[0].name, "echo");
    let mut results = requests[1].messages[2].tool_results();
    assert!(results.next().unwrap().is_denied());
    assert_eq!(results.next().unwrap().text(), "ok");
    assert!(
        requests[2]
            .messages
            .last()
            .unwrap()
            .text()
            .contains("report")
    );
    assert!(supervisor.say(child, "busy"));
    thread.shutdown();
    while thread.next().await.is_some() {}
    timeout(Duration::from_secs(2), async {
        while !supervisor.running().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!supervisor.say(child, "late"));
}

#[tokio::test]
async fn steering_during_a_tool_waits_for_its_answer() {
    struct Paused(tokio::sync::Notify);
    #[async_trait::async_trait]
    impl ToolExecutor for Paused {
        fn specs(&self) -> Vec<ToolSpec> {
            Executor.specs()
        }
        async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
            self.0.notified().await;
            Executor.execute(call, ctx).await
        }
    }
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![call("a", "echo")]),
        Script::says("done"),
    ]));
    let tools = Arc::new(Paused(tokio::sync::Notify::new()));
    let mut thread = Agent::builder(model.clone())
        .tools(tools.clone())
        .build()
        .spawn();
    thread.say(Message::user("start"));
    while !matches!(next(&mut thread).await, EventKind::ToolRequested { .. }) {}
    thread.interject(Message::user("guidance"));
    tools.0.notify_one();
    while !matches!(next(&mut thread).await, EventKind::Idle { .. }) {}
    let requests = model.requests();
    let messages = &requests[1].messages;
    assert_eq!(messages[2].tool_results().next().unwrap().text(), "ok");
    assert_eq!(messages[3].text(), "guidance");
}

#[tokio::test]
async fn cancellation_interrupts_provider_setup() {
    struct Waiting(celeste_core::ModelSpec, tokio::sync::Notify);
    #[async_trait::async_trait]
    impl Model for Waiting {
        fn spec(&self) -> &celeste_core::ModelSpec {
            &self.0
        }
        async fn stream(
            &self,
            _: &CompletionRequest,
        ) -> celeste_core::Result<celeste_core::CompletionStream> {
            self.1.notify_one();
            std::future::pending().await
        }
    }
    let model = Arc::new(Waiting(
        celeste_core::ModelSpec::new("model", "provider"),
        tokio::sync::Notify::new(),
    ));
    let mut thread = Agent::new(model.clone()).spawn();
    thread.say(Message::user("go"));
    timeout(Duration::from_secs(2), model.1.notified())
        .await
        .unwrap();
    thread.cancel(CancelScope::Turn);
    while !matches!(
        next(&mut thread).await,
        EventKind::Idle {
            reason: IdleReason::TurnComplete
        }
    ) {}
}

#[tokio::test]
async fn timeout_during_tool_dispatch_closes_the_round_before_failing() {
    let model = Arc::new(ScriptedModel::new(vec![Script::calls(vec![
        call("1", "wait"),
        call("2", "echo"),
    ])]));
    let mut agent = agent(&model);
    agent.limits.max_duration = Some(Duration::from_millis(100));
    let mut thread = agent.spawn();
    thread.say(Message::user("go"));
    let mut messages = Vec::new();
    loop {
        match next(&mut thread).await {
            EventKind::Committed { content } => messages.push(content),
            EventKind::Failed { error } => {
                assert!(error.contains("timed out"));
                break;
            }
            _ => (),
        }
    }
    check(&messages).unwrap();
    assert_eq!(
        messages[2]
            .tool_results()
            .filter(|r| r.is_cancelled())
            .count(),
        2
    );
    assert!(matches!(next(&mut thread).await, EventKind::Idle { .. }));
}

/// A context source that says something new every time it is asked.
/// A context source that says something new every time it is asked.
struct Counter(AtomicU32);

impl ContextSource for Counter {
    fn refresh(&self, model: &str) -> String {
        let turn = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        format!("<context>\nturn: {turn}\nmodel: {model}\n</context>")
    }
}

#[tokio::test]
async fn context_is_asked_once_a_turn_and_never_committed() {
    let model = Arc::new(ScriptedModel::named(
        "main",
        vec![
            Script::calls(vec![call("1", "echo")]),
            Script::says("done"),
            Script::says("again"),
        ],
    ));
    let context = Arc::new(Counter(AtomicU32::new(0)));
    let agent = Agent::builder(model.clone())
        .tools(Arc::new(Executor))
        .system("system")
        .context(context.clone())
        .build();

    let run = agent.run("go").await.unwrap();
    // The turn took two rounds. Only the first one carries the block, so the
    // rest of the turn still matches what the provider just cached.
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let opening = &requests[0].messages;
    assert_eq!(
        opening.last().unwrap().text(),
        "<context>\nturn: 1\nmodel: scripted/main\n</context>"
    );
    assert!(
        requests[1]
            .messages
            .iter()
            .all(|message| !message.text().contains("<context>"))
    );
    assert!(
        run.messages
            .iter()
            .all(|message| !message.text().contains("<context>")),
        "the block must not reach the transcript"
    );

    agent.run("again").await.unwrap();
    let requests = model.requests();
    assert!(
        requests[2]
            .messages
            .last()
            .unwrap()
            .text()
            .contains("turn: 2")
    );
    assert_eq!(context.0.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn queued_say_can_be_dropped_before_its_turn_starts() {
    let model = Arc::new(ScriptedModel::new(vec![
        Script::hanging("partial"),
        Script::says("must not run"),
    ]));
    let mut thread = agent(&model).spawn();
    thread.say(Message::user("first"));
    while !matches!(next(&mut thread).await, EventKind::Delta { .. }) {}
    thread.say(Message::user("second"));
    let id = loop {
        if let EventKind::QueueUpdated { pending } = next(&mut thread).await
            && let Some(item) = pending.iter().find(|item| item.text == "second")
        {
            break item.id;
        }
    };
    thread.drop_queued(id);
    loop {
        if let EventKind::QueueUpdated { pending } = next(&mut thread).await {
            assert!(pending.iter().all(|item| item.text != "second"));
            break;
        }
    }
    thread.cancel(CancelScope::Turn);
    loop {
        match next(&mut thread).await {
            EventKind::Idle { .. } => break,
            EventKind::Failed { error } => panic!("{error}"),
            _ => (),
        }
    }
    assert_eq!(model.requests().len(), 1);
}

#[tokio::test]
async fn dropped_message_reports_that_it_was_already_sent() {
    let model = Arc::new(ScriptedModel::new(vec![Script::hanging("partial")]));
    let mut thread = agent(&model).spawn();
    thread.say(Message::user("first"));
    while !matches!(next(&mut thread).await, EventKind::Delta { .. }) {}
    thread.drop_queued(QueueId(99));
    loop {
        if let EventKind::QueueDropRejected { id, reason } = next(&mut thread).await {
            assert_eq!(id, QueueId(99));
            assert_eq!(reason, "message already sent");
            break;
        }
    }
    thread.cancel(CancelScope::Turn);
    while !matches!(next(&mut thread).await, EventKind::Idle { .. }) {}
}

#[tokio::test]
async fn steering_can_be_dropped_while_a_tool_runs() {
    struct Paused(tokio::sync::Notify);
    #[async_trait::async_trait]
    impl ToolExecutor for Paused {
        fn specs(&self) -> Vec<ToolSpec> {
            Executor.specs()
        }
        async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
            self.0.notified().await;
            Executor.execute(call, ctx).await
        }
    }
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![call("a", "echo")]),
        Script::says("done"),
    ]));
    let tools = Arc::new(Paused(tokio::sync::Notify::new()));
    let mut thread = Agent::builder(model.clone())
        .tools(tools.clone())
        .build()
        .spawn();
    thread.say(Message::user("start"));
    while !matches!(next(&mut thread).await, EventKind::ToolRequested { .. }) {}
    thread.interject(Message::user("guidance"));
    let id = loop {
        if let EventKind::QueueUpdated { pending } = next(&mut thread).await
            && let Some(item) = pending.iter().find(|item| item.text == "guidance")
        {
            assert_eq!(item.kind, PendingKind::Interject);
            break item.id;
        }
    };
    thread.drop_queued(id);
    loop {
        if let EventKind::QueueUpdated { pending } = next(&mut thread).await {
            assert!(pending.is_empty());
            break;
        }
    }
    tools.0.notify_one();
    while !matches!(next(&mut thread).await, EventKind::Idle { .. }) {}
    let requests = model.requests();
    let messages = &requests[1].messages;
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[2].tool_results().next().unwrap().text(), "ok");
}

#[tokio::test]
async fn retry_resumes_a_cancelled_turn_without_duplicating_the_prompt() {
    let model = Arc::new(ScriptedModel::new(vec![
        Script::hanging("partial"),
        Script::says("done"),
    ]));
    let mut thread = agent(&model).spawn();
    thread.say(Message::user("start"));
    while !matches!(next(&mut thread).await, EventKind::Delta { .. }) {}
    thread.cancel(CancelScope::Turn);
    let mut cancelled = false;
    loop {
        match next(&mut thread).await {
            EventKind::TurnFinished { outcome, .. } => {
                assert_eq!(outcome, TurnOutcome::Cancelled);
                cancelled = true;
            }
            EventKind::Idle { .. } => break,
            EventKind::Failed { error } => panic!("{error}"),
            _ => (),
        }
    }
    assert!(cancelled);
    thread.retry();
    let mut commits = vec![];
    let mut completed = false;
    loop {
        match next(&mut thread).await {
            EventKind::Committed { content } => commits.push(content.text()),
            EventKind::TurnFinished { outcome, .. } => {
                assert_eq!(outcome, TurnOutcome::Completed);
                completed = true;
            }
            EventKind::Idle { .. } => break,
            EventKind::Failed { error } => panic!("{error}"),
            _ => (),
        }
    }
    assert!(completed);
    assert_eq!(commits, ["done"]);
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let messages = &requests[1].messages;
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0].text(), "start");
    assert_eq!(messages[1].text(), "partial");
    assert!(messages[2].text().contains("Continue the interrupted turn"));
}

fn attached_message(text: &str) -> Message {
    Message::user(text).with_part(Part::Attachment(Attachment::new(
        "shots/pic.png",
        "image/png",
        vec![1, 2, 3],
    )))
}

#[test]
fn structured_commands_round_trip_through_the_wire_format() {
    let message = attached_message("look");
    for command in [
        Command::Say {
            message: message.clone(),
        },
        Command::Interject {
            message: message.clone(),
        },
    ] {
        let json = serde_json::to_string(&command).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value.get("message").is_some());
        assert!(value.get("text").is_none());
        assert_eq!(value["message"]["role"], "user");
        let decoded: Command = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, command);
    }
}

#[tokio::test]
async fn say_commits_the_structured_message_and_summarizes_it_while_queued() {
    let model = Arc::new(ScriptedModel::new(vec![
        Script::hanging("partial"),
        Script::says("done"),
    ]));
    let mut thread = agent(&model).spawn();
    thread.say(Message::user("first"));
    while !matches!(next(&mut thread).await, EventKind::Delta { .. }) {}

    let message = attached_message("look");
    assert!(thread.say(message.clone()));
    let pending = loop {
        if let EventKind::QueueUpdated { pending } = next(&mut thread).await
            && let Some(item) = pending.iter().find(|item| item.kind == PendingKind::Say)
        {
            break item.clone();
        }
    };
    assert_eq!(pending.text, "look [image/png: pic.png]");
    assert!(!pending.text.contains("AQID"));
    assert!(!serde_json::to_string(&pending).unwrap().contains("AQID"));

    thread.cancel(CancelScope::Turn);
    let mut committed = vec![];
    let mut idle = 0;
    while idle < 2 {
        match next(&mut thread).await {
            EventKind::Committed { content } => committed.push(content),
            EventKind::Idle { .. } => idle += 1,
            EventKind::Failed { error } => panic!("{error}"),
            _ => (),
        }
    }
    assert_eq!(committed.last().unwrap().text(), "done");
    assert_eq!(
        committed
            .iter()
            .filter(|content| *content == &message)
            .count(),
        1
    );
    check(&committed).unwrap();
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages.last().unwrap().as_ref(), &message);
}

#[tokio::test]
async fn interject_steers_with_the_structured_message_and_reports_its_label() {
    let model = Arc::new(ScriptedModel::new(vec![
        Script::hanging("partial"),
        Script::says("steered"),
    ]));
    let mut thread = agent(&model).spawn();
    thread.say(Message::user("start"));
    while !matches!(next(&mut thread).await, EventKind::Delta { .. }) {}

    let message = attached_message("change course");
    assert!(thread.interject(message.clone()));
    let mut pending_text = None;
    let mut committed = vec![];
    loop {
        match next(&mut thread).await {
            EventKind::QueueUpdated { pending } => {
                if let Some(item) = pending
                    .iter()
                    .find(|item| item.kind == PendingKind::Interject)
                {
                    pending_text = Some(item.text.clone());
                }
            }
            EventKind::Committed { content } => committed.push(content),
            EventKind::Idle { .. } => break,
            EventKind::Failed { error } => panic!("{error}"),
            _ => (),
        }
    }
    assert_eq!(
        pending_text.as_deref(),
        Some("change course [image/png: pic.png]")
    );
    assert_eq!(
        committed
            .iter()
            .filter(|content| *content == &message)
            .count(),
        1
    );
    assert_eq!(committed.last().unwrap().text(), "steered");
    check(&committed).unwrap();
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages.last().unwrap().as_ref(), &message);
}
