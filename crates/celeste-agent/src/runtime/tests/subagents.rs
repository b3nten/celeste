mod concurrency;

use super::*;
use serde_json::json;
use tokio::sync::Semaphore;

fn reviewer() -> Subagent {
    Subagent::new("reviewer")
        .description("Review a change")
        .prompt("Private reviewer instructions")
}

fn spawn(id: &str) -> ToolCall {
    ToolCall::new(id, "spawn_agent", json!({"agent":"reviewer", "task":id}))
}

fn wait(id: u64) -> ToolCall {
    ToolCall::new(
        "w",
        "wait_agent",
        json!({"ids":[instance::alias(ThreadId(id))]}),
    )
}

#[test]
fn validates_definitions_against_final_parent_tools() {
    let build = |roles| {
        Agent::builder(Arc::new(ScriptedModel::new(vec![])))
            .subagents(roles)
            .tools(Arc::new(Executor))
            .try_build()
    };
    assert!(build(vec![reviewer(), reviewer()]).is_err());
    assert!(build(vec![reviewer().prompt(" ")]).is_err());
    assert!(build(vec![reviewer().tools(["spawn_agent"])]).is_err());
    assert!(build(vec![reviewer().tools(["missing"])]).is_err());
    assert!(build(vec![reviewer().tools(["echo"])]).is_ok());
}

struct Gate {
    entered: Semaphore,
    release: Semaphore,
}

#[test]
fn inherited_model_is_checked_at_spawn_and_inherited_reasoning_is_optional() {
    struct NoReasoning(celeste_core::ModelSpec);
    #[async_trait::async_trait]
    impl Model for NoReasoning {
        fn spec(&self) -> &celeste_core::ModelSpec {
            &self.0
        }
        async fn stream(
            &self,
            _: &CompletionRequest,
        ) -> celeste_core::Result<celeste_core::CompletionStream> {
            unreachable!()
        }
    }
    let mut spec = celeste_core::ModelSpec::new("simple", "test");
    spec.reasoning = Some(false);
    let simple = Arc::new(NoReasoning(spec));
    let explicit = reviewer().reasoning(Reasoning::High);
    assert!(
        explicit
            .clone()
            .model(simple.clone())
            .validate(&[])
            .is_err()
    );
    assert!(explicit.validate(&[]).is_ok());
    let mut child = Agent::new(simple.clone());
    assert!(explicit.configure(&mut child).is_err());
    child.request.reasoning = Some(Reasoning::High);
    reviewer().model(simple).configure(&mut child).unwrap();
    assert_eq!(child.request.reasoning, None);
    let mut switched = Agent::new(Arc::new(ScriptedModel::new(vec![])));
    explicit.configure(&mut switched).unwrap();
    assert_eq!(switched.request.reasoning, Some(Reasoning::High));
}

#[async_trait::async_trait]
impl ToolExecutor for Gate {
    fn specs(&self) -> Vec<ToolSpec> {
        Executor.specs()
    }
    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
        self.entered.add_permits(1);
        self.release.acquire().await.unwrap().forget();
        Executor.execute(call, ctx).await
    }
}

async fn waiting(thread: &mut ThreadHandle, count: usize) {
    loop {
        match next(thread).await {
            EventKind::SubagentActivity {
                running,
                waiting: true,
                ..
            } if running == count => break,
            event @ (EventKind::TurnFinished { .. }
            | EventKind::Idle { .. }
            | EventKind::Failed { .. }) => panic!("ended early: {event:?}"),
            _ => (),
        }
    }
}

async fn finished(thread: &mut ThreadHandle) {
    loop {
        match next(thread).await {
            EventKind::TurnFinished { outcome, .. } => {
                assert_eq!(outcome, TurnOutcome::Completed);
                return;
            }
            EventKind::Failed { error } => panic!("{error}"),
            _ => (),
        }
    }
}

#[tokio::test]
async fn parallel_children_stay_in_the_turn_and_both_waits_are_steerable() {
    let gate = Arc::new(Gate {
        entered: Semaphore::new(0),
        release: Semaphore::new(0),
    });
    let worker = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![call("e1", "echo"), spawn("nested")]),
        Script::calls(vec![call("e2", "echo"), spawn("nested")]),
        Script::says("first report"),
        Script::says("second report"),
    ]));
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![spawn("a"), spawn("b"), wait(1)]),
        Script::says("early answer"),
        Script::says("still working"),
        Script::says("one report so far"),
        Script::says("final synthesis"),
        Script::says("next turn"),
    ]));
    let mut thread = Agent::builder(parent.clone())
        .subagents([reviewer().model(worker.clone()).tools(["echo"])])
        .tools(gate.clone())
        .max_subagents(2)
        .build()
        .with_history([Message::user("private parent history")])
        .spawn();
    thread.say(Message::user("review"));
    waiting(&mut thread, 2).await;
    timeout(Duration::from_secs(2), gate.entered.acquire_many(2))
        .await
        .unwrap()
        .unwrap()
        .forget();
    thread.say(Message::user("queued"));
    thread.interject(Message::user("steer explicit"));
    while parent.requests().len() < 2 {
        waiting(&mut thread, 2).await;
    }
    assert_eq!(
        parent.requests()[1].messages.last().unwrap().text(),
        "steer explicit"
    );
    thread.interject(Message::user("steer implicit"));
    while parent.requests().len() < 3 {
        waiting(&mut thread, 2).await;
    }
    let requests = parent.requests();
    let messages = &requests[2].messages;
    assert_eq!(messages.last().unwrap().text(), "steer implicit");
    let results = messages[3].tool_results().collect::<Vec<_>>();
    assert!(results[2].text().contains("steering"));
    let spec = requests[0]
        .tools
        .iter()
        .find(|t| t.name == "spawn_agent")
        .unwrap();
    assert!(spec.description.contains("Review a change"));
    assert!(!spec.description.contains("Private"));
    gate.release.add_permits(1);
    waiting(&mut thread, 1).await;
    gate.release.add_permits(1);
    finished(&mut thread).await;
    finished(&mut thread).await;
    let requests = parent.requests();
    let final_messages = &requests[4].messages;
    check(final_messages).unwrap();
    for report in ["first report", "second report"] {
        assert_eq!(
            final_messages
                .iter()
                .filter(|m| m.text().contains(report))
                .count(),
            1
        );
    }
    assert_eq!(requests[5].messages.last().unwrap().text(), "queued");
    let children = worker.requests();
    for request in &children[..2] {
        assert_eq!(request.messages.len(), 1);
        assert_eq!(
            request.system.as_deref(),
            Some("Private reviewer instructions")
        );
        assert_eq!(request.tools.len(), 1);
        assert_eq!(request.tools[0].name, "echo");
    }
    for request in &children[2..] {
        assert!(
            request.messages[2]
                .tool_results()
                .last()
                .unwrap()
                .is_denied()
        );
    }
}

#[tokio::test]
async fn worker_replacement_keeps_live_children_and_none_removes_all_delegation_tools() {
    let spawn = |id| ToolCall::new(id, "spawn_worker", json!({"task":"check"}));
    let wait = |id| ToolCall::new("wait", "wait_worker", json!({"ids":[id]}));
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::says("solo"),
        Script::calls(vec![spawn("a"), wait("Ada")]),
        Script::says("one"),
        Script::calls(vec![
            ToolCall::new(
                "again",
                "send_worker",
                json!({"id":"Ada", "message":"follow up"}),
            ),
            wait("Ada"),
        ]),
        Script::calls(vec![spawn("b"), wait("Basil")]),
        Script::says("two"),
        Script::calls(vec![spawn("disabled")]),
        Script::says("solo again"),
    ]));
    let cheap = Arc::new(ScriptedModel::named(
        "cheap",
        vec![Script::says("initial"), Script::says("followed up")],
    ));
    let fast = Arc::new(ScriptedModel::named(
        "fast",
        vec![Script::says("new worker")],
    ));
    let mut thread = Agent::builder(parent.clone())
        .worker_tools()
        .reasoning(Reasoning::High)
        .build()
        .spawn();
    thread.say(Message::user("alone"));
    finished(&mut thread).await;
    thread
        .supervisor()
        .set_subagents([reviewer().model(cheap.clone())])
        .unwrap();
    thread.say(Message::user("first"));
    finished(&mut thread).await;
    thread
        .supervisor()
        .set_subagents([reviewer().model(fast.clone()).reasoning(Reasoning::Low)])
        .unwrap();
    thread.say(Message::user("second"));
    finished(&mut thread).await;
    thread.supervisor().set_subagents([]).unwrap();
    thread.say(Message::user("last"));
    finished(&mut thread).await;
    let requests = parent.requests();
    assert!(requests[0].tools.is_empty());
    assert_eq!(requests[1].tools.len(), 6);
    assert_eq!(requests[1].tools, requests[3].tools);
    assert!(requests[6].tools.is_empty());
    assert!(
        requests
            .last()
            .unwrap()
            .messages
            .iter()
            .flat_map(|m| m.tool_results())
            .any(|r| r.id == "disabled" && r.is_error())
    );
    assert_eq!(cheap.requests().len(), 2);
    assert!(
        cheap.requests().iter().all(|r| r.reasoning.is_none()
            && r.tools.len() == 1
            && r.tools[0].name == "ask_parent")
    );
    assert_eq!(fast.requests().len(), 1);
    assert_eq!(fast.requests()[0].reasoning, Some(Reasoning::Low));
    assert!(
        requests
            .iter()
            .all(|r| r.reasoning == Some(Reasoning::High))
    );
}

#[tokio::test]
async fn live_selection_changes_apply_to_new_spawns_not_existing_children() {
    let worker = Arc::new(ScriptedModel::new(vec![
        Script::says("initial"),
        Script::says("follow-up"),
    ]));
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::says("no roles"),
        Script::calls(vec![spawn("first"), wait(1)]),
        Script::says("ready"),
        Script::calls(vec![
            spawn("disabled"),
            ToolCall::new("s", "send_agent", json!({"id":"Ada", "message":"again"})),
            wait(1),
        ]),
        Script::calls(vec![ToolCall::new("c", "close_agent", json!({"id":"Ada"}))]),
        Script::says("closed"),
    ]));
    let mut thread = agent(&parent).spawn();
    thread.say(Message::user("begin"));
    finished(&mut thread).await;
    assert_eq!(parent.requests()[0].tools, Executor.specs());
    thread
        .supervisor()
        .set_subagents([reviewer().model(worker.clone())])
        .unwrap();
    thread.say(Message::user("delegate"));
    finished(&mut thread).await;
    thread.supervisor().set_subagents([]).unwrap();
    thread.say(Message::user("follow up"));
    finished(&mut thread).await;
    let requests = parent.requests();
    assert!(requests[1].tools.iter().any(|t| t.name == "spawn_agent"));
    assert!(requests[3].tools.iter().any(|t| t.name == "send_agent"));
    assert!(!requests[3].tools.iter().any(|t| t.name == "spawn_agent"));
    assert!(
        requests[4]
            .messages
            .iter()
            .flat_map(|m| m.tool_results())
            .any(|r| r.id == "disabled" && r.text().contains("unknown subagent"))
    );
    assert_eq!(worker.requests().len(), 2);
    assert_eq!(requests[5].tools, Executor.specs());
}

#[tokio::test]
async fn idle_child_remembers_followups_without_holding_the_turn_open() {
    let worker = Arc::new(ScriptedModel::new(vec![
        Script::says("first"),
        Script::says("second"),
    ]));
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![spawn("initial"), wait(1)]),
        Script::says("done"),
        Script::calls(vec![
            ToolCall::new("s", "send_agent", json!({"id":"Ada", "message":"again"})),
            wait(1),
        ]),
        Script::calls(vec![ToolCall::new("c", "close_agent", json!({"id":"Ada"}))]),
        Script::says("closed"),
    ]));
    let mut thread = Agent::builder(parent.clone())
        .tools(Arc::new(Executor))
        .subagents([reviewer().model(worker.clone()).tools(Vec::<String>::new())])
        .build()
        .spawn();
    thread.say(Message::user("begin"));
    finished(&mut thread).await;
    assert_eq!(thread.supervisor().children().len(), 1);
    assert!(thread.supervisor().running().is_empty());
    thread.say(Message::user("follow up"));
    finished(&mut thread).await;
    assert!(thread.supervisor().children().is_empty());
    let requests = worker.requests();
    assert!(requests[0].tools.is_empty());
    assert_eq!(
        requests[1]
            .messages
            .iter()
            .map(|m| m.text())
            .collect::<Vec<_>>(),
        ["initial", "first", "again"]
    );
    assert!(
        parent.requests()[3]
            .messages
            .last()
            .unwrap()
            .text()
            .contains("second")
    );
}

#[tokio::test]
async fn cancellation_stops_waiting_work_and_does_not_wake_the_next_turn() {
    let worker = Arc::new(ScriptedModel::new(vec![Script::hanging("busy")]));
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![
            spawn("a"),
            ToolCall::new("q", "send_agent", json!({"id":"Ada", "message":"queued"})),
            wait(1),
        ]),
        Script::says("new answer"),
    ]));
    let mut thread = Agent::builder(parent.clone())
        .subagents([reviewer().model(worker)])
        .build()
        .spawn();
    thread.say(Message::user("start"));
    waiting(&mut thread, 1).await;
    assert_eq!(thread.supervisor().instances()[0].queued, 1);
    thread.cancel(CancelScope::Turn);
    while !matches!(
        next(&mut thread).await,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Cancelled,
            ..
        }
    ) {}
    assert!(thread.supervisor().running().is_empty());
    thread.say(Message::user("new task"));
    finished(&mut thread).await;
    let requests = parent.requests();
    check(&requests[1].messages).unwrap();
    assert_eq!(requests[1].messages.last().unwrap().text(), "new task");
}

#[tokio::test]
async fn named_children_report_ordered_tasks_and_allow_read_only_inspection() {
    let worker = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![call("read", "echo")]),
        Script::says("first report"),
        Script::says("second report"),
    ]));
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![
            ToolCall::new(
                "bad",
                "spawn_agent",
                json!({"agent":"missing", "task":"no"}),
            ),
            spawn("initial"),
            ToolCall::new(
                "s",
                "send_agent",
                json!({"id":"ada", "message":"follow-up"}),
            ),
            call("busy", "list_agents"),
            wait(1),
        ]),
        Script::calls(vec![
            call("idle", "list_agents"),
            ToolCall::new("i", "inspect_agent", json!({"id":"Ada"})),
            ToolCall::new(
                "detail",
                "inspect_agent",
                json!({"id":"Ada", "detailed":true}),
            ),
            ToolCall::new("c", "close_agent", json!({"id":"Ada"})),
            call("closed", "list_agents"),
            ToolCall::new("gone", "inspect_agent", json!({"id":"Ada"})),
        ]),
        Script::says("done"),
    ]));
    let mut thread = Agent::builder(parent.clone())
        .tools(Arc::new(Executor))
        .subagents([reviewer().model(worker.clone())])
        .build()
        .spawn();
    thread.say(Message::user("start"));
    finished(&mut thread).await;
    let requests = parent.requests();
    let history = &requests.last().unwrap().messages;
    check(history).unwrap();
    let result = |id: &str| {
        history
            .iter()
            .flat_map(|m| m.tool_results())
            .find(|r| r.id == id)
            .unwrap()
    };
    let listing =
        |id: &str| serde_json::from_str::<serde_json::Value>(result(id).text()).unwrap()[0].clone();
    assert!(result("bad").text().contains("enabled roles: reviewer"));
    assert_eq!(listing("busy")["id"], "Ada");
    assert_eq!(listing("busy")["pending"], 2);
    assert_eq!(listing("busy")["queued"], 1);
    assert_eq!(listing("busy")["task"], "initial");
    assert_eq!(listing("idle")["task"], "follow-up");
    assert_eq!(listing("idle")["status"], "idle");
    assert_eq!(listing("closed")["status"], "closed");
    assert!(result("gone").is_error());
    let compact = result("i").text();
    assert_eq!(compact.matches("follow-up").count(), 1);
    assert!(compact.contains("echo (Ok)"));
    assert!(!compact.contains("Result echo") && !compact.contains("{}"));
    let detail = result("detail").text();
    assert!(detail.contains("Result echo (Ok): ok"));
    assert!(detail.contains("Call echo: {}"));
    assert!(!detail.contains("Private reviewer instructions"));
    let inspect = requests[0]
        .tools
        .iter()
        .find(|t| t.name == "inspect_agent")
        .unwrap();
    assert_eq!(inspect.schema["required"], json!(["id"]));
    assert_eq!(inspect.schema["properties"]["detailed"]["default"], false);
    assert_eq!(worker.requests().len(), 3);
    let reports = history
        .iter()
        .filter(|m| m.subagent_report)
        .map(|m| m.text())
        .collect::<Vec<_>>();
    assert_eq!(reports.len(), 2);
    assert!(reports[0].contains("Ada · reviewer · task 1 · running · pending: 1"));
    assert!(reports[1].contains("Ada · reviewer · task 2 · idle"));
}

#[tokio::test]
async fn close_discards_an_acknowledged_but_uncommitted_report() {
    let worker = Arc::new(ScriptedModel::new(vec![Script::says("discard this")]));
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![
            spawn("task"),
            wait(1),
            ToolCall::new("c", "close_agent", json!({"id":"Ada"})),
        ]),
        Script::says("done"),
    ]));
    let mut thread = Agent::builder(parent.clone())
        .subagents([reviewer().model(worker)])
        .build()
        .spawn();
    thread.say(Message::user("start"));
    finished(&mut thread).await;
    assert!(
        !parent.requests()[1]
            .messages
            .iter()
            .any(|m| m.subagent_report)
    );
}

#[tokio::test]
async fn failed_child_releases_the_final_tool_free_round() {
    let worker = Arc::new(ScriptedModel::new(vec![]));
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![spawn("a")]),
        Script::says("blocked"),
    ]));
    let mut thread = Agent::builder(parent.clone())
        .subagents([reviewer().model(worker)])
        .limits(TurnLimits {
            max_rounds: Some(1),
            max_duration: None,
        })
        .build()
        .spawn();
    thread.say(Message::user("start"));
    finished(&mut thread).await;
    let requests = parent.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].tools.is_empty());
    assert!(requests[1].messages.iter().any(|m| {
        m.text()
            .contains("Subagent Ada · reviewer · task 1 · failed")
    }));
}

fn clarification_thread(
    parent: Arc<ScriptedModel>,
    limit: Option<u32>,
) -> (ThreadHandle, Arc<ScriptedModel>) {
    let worker = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![ToolCall::new(
            "q",
            "ask_parent",
            json!({"question":"Global or local?"}),
        )]),
        Script::says("Implemented global storage"),
    ]));
    let thread = Agent::builder(parent)
        .worker_tools()
        .subagents([reviewer().model(worker.clone())])
        .limits(TurnLimits {
            max_rounds: limit,
            max_duration: None,
        })
        .build()
        .spawn();
    thread.say(Message::user("private parent context"));
    (thread, worker)
}

fn assign() -> ToolCall {
    ToolCall::new("a", "spawn_worker", json!({"task":"Implement persistence"}))
}

fn wait_worker() -> ToolCall {
    ToolCall::new("wait", "wait_worker", json!({"ids":["Ada"]}))
}

#[tokio::test]
async fn worker_question_interrupts_wait_and_answer_resumes_the_same_task() {
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![assign(), wait_worker()]),
        Script::says("Premature final answer"),
        Script::calls(vec![
            ToolCall::new(
                "answer",
                "send_worker",
                json!({"id":"Ada", "message":"Global"}),
            ),
            wait_worker(),
        ]),
        Script::says("Done"),
    ]));
    let (mut thread, worker) = clarification_thread(parent.clone(), None);
    finished(&mut thread).await;
    let p = parent.requests();
    assert!(!p[0].tools.iter().any(|t| t.name == "ask_parent"));
    assert!(
        p[0].system
            .as_ref()
            .unwrap()
            .contains("no conversation history")
    );
    let question = p[1].messages.last().unwrap();
    assert!(question.subagent_report && question.text().contains("Global or local?"));
    assert!(p[2].messages.last().unwrap().text().contains("send_worker"));
    assert!(
        p[3].messages
            .last()
            .unwrap()
            .text()
            .contains("Implemented global storage")
    );
    let w = worker.requests();
    assert_eq!(w.len(), 2);
    assert_eq!(w[0].messages.len(), 1);
    assert_eq!(w[0].messages[0].text(), "Implement persistence");
    check(&w[1].messages).unwrap();
    let answer = w[1].messages.last().unwrap().tool_results().next().unwrap();
    assert_eq!(answer.id, "q");
    assert_eq!(answer.text(), "Global");
    assert_eq!(thread.supervisor().instances()[0].sequence, 1);
}

#[tokio::test]
async fn followup_in_the_same_batch_as_wait_cannot_answer_an_unseen_question() {
    let send = |id, message: &str| {
        ToolCall::new(id, "send_worker", json!({"id":"Ada", "message":message}))
    };
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![assign(), wait_worker(), send("follow", "Then verify")]),
        Script::calls(vec![send("answer", "Local"), wait_worker()]),
        Script::says("Done"),
    ]));
    let worker = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![ToolCall::new(
            "q",
            "ask_parent",
            json!({"question":"Which scope?"}),
        )]),
        Script::says("Implemented"),
        Script::says("Verified"),
    ]));
    let mut thread = Agent::builder(parent)
        .worker_tools()
        .subagents([reviewer().model(worker.clone())])
        .build()
        .spawn();
    thread.say(Message::user("start"));
    finished(&mut thread).await;
    let requests = worker.requests();
    assert_eq!(
        requests[1]
            .messages
            .last()
            .unwrap()
            .tool_results()
            .next()
            .unwrap()
            .text(),
        "Local"
    );
    assert_eq!(requests[2].messages.last().unwrap().text(), "Then verify");
}

#[tokio::test]
async fn worker_question_at_round_limit_reports_blocker_without_hanging() {
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![assign()]),
        Script::says("blocked"),
    ]));
    let (mut thread, _) = clarification_thread(parent.clone(), Some(1));
    finished(&mut thread).await;
    let requests = parent.requests();
    assert!(requests[1].tools.is_empty());
    assert!(
        requests[1]
            .messages
            .iter()
            .any(|m| m.text().contains("Unanswered question: Global or local?"))
    );
    assert!(thread.supervisor().running().is_empty());
}

#[tokio::test]
async fn close_worker_discards_pending_question() {
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![assign(), wait_worker()]),
        Script::calls(vec![ToolCall::new(
            "c",
            "close_worker",
            json!({"id":"Ada"}),
        )]),
        Script::says("closed"),
    ]));
    let (mut thread, _) = clarification_thread(parent, None);
    finished(&mut thread).await;
    assert!(thread.supervisor().children().is_empty());
}

#[tokio::test]
async fn cancelling_while_worker_needs_an_answer_releases_the_slot() {
    let parent = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![assign(), wait_worker()]),
        Script::hanging("thinking"),
    ]));
    let (mut thread, _) = clarification_thread(parent, None);
    while !matches!(next(&mut thread).await, EventKind::Committed { content } if content.subagent_report)
    {
    }
    thread.cancel(CancelScope::Turn);
    while !matches!(
        next(&mut thread).await,
        EventKind::TurnFinished {
            outcome: TurnOutcome::Cancelled,
            ..
        }
    ) {}
    assert!(thread.supervisor().children().is_empty());
}
