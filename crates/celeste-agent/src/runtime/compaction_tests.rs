use super::*;
use celeste_core::{
    CompletionStream, ModelSpec, Part, Script, ScriptedModel, StopReason, ToolCall, ToolOutput,
    ToolResult, Usage, check,
};
use tokio::time::timeout;

struct WindowModel {
    spec: ModelSpec,
    scripted: ScriptedModel,
}

impl WindowModel {
    fn new(window: u32, scripts: Vec<Script>) -> Arc<Self> {
        let mut spec = ModelSpec::new("test", "scripted");
        spec.context_window = Some(window);
        Arc::new(Self {
            spec,
            scripted: ScriptedModel::new(scripts),
        })
    }
}

#[async_trait::async_trait]
impl Model for WindowModel {
    fn spec(&self) -> &ModelSpec {
        &self.spec
    }

    async fn stream(&self, request: &CompletionRequest) -> celeste_core::Result<CompletionStream> {
        self.scripted.stream(request).await
    }
}

fn tool_round(id: &str, output: &str) -> [Message; 2] {
    let call = ToolCall::new(id, "read", serde_json::json!({"path": "test"}));
    let result = ToolResult::ok(id, "read", ToolOutput::text(output));
    [
        Message::tool_use(vec![call]),
        Message::answers(vec![result]),
    ]
}

async fn next(thread: &mut ThreadHandle) -> EventKind {
    timeout(Duration::from_secs(2), thread.next())
        .await
        .unwrap()
        .unwrap()
        .kind
}

#[test]
fn trigger_reserves_output_and_requires_a_known_window_by_default() {
    let mut policy = CompactionPolicy::default();
    let mut request = CompletionRequest::user("before").with_messages([Message::user("after")]);
    assert!(!policy.should_compact(&request, None, u32::MAX));
    assert!(!policy.should_compact(&request, Some(0), u32::MAX));
    assert!(!policy.should_compact(&request, Some(200_000), 159_999));
    assert!(policy.should_compact(&request, Some(200_000), 160_000));
    assert!(!policy.should_compact(&request, Some(400_000), 379_999));
    assert!(policy.should_compact(&request, Some(400_000), 380_000));
    request.sampling.max_tokens = Some(100_000);
    assert!(policy.should_compact(&request, Some(200_000), 150_000));
    policy.threshold_percent = Some(35);
    assert!(policy.should_compact(&request, Some(200_000), 70_000));
    policy.automatic = false;
    assert!(!policy.should_compact(&request, Some(200_000), 200_000));
}

#[test]
fn pruning_is_only_a_projection_and_preserves_two_recent_turns() {
    let mut history = vec![];
    for id in ["old", "current", "next"] {
        history.push(Message::user(id));
        history.extend(tool_round(id, &"text".repeat(1024)));
        history.push(Message::assistant("answer"));
    }
    let history: Vec<_> = history.into_iter().map(Arc::new).collect();
    let mut policy = CompactionPolicy::default();
    let view = policy.context(&history, None, Some(4096)).unwrap();
    check(&view).unwrap();
    let result = view[2].tool_results().next().unwrap();
    assert_eq!(result.id, "old");
    assert!(result.text().contains("output omitted"));
    assert_eq!(history[2].tool_results().next().unwrap().text().len(), 4096);
    assert_eq!(&view[3..], &history[3..]);
    assert_eq!(policy.context(&history, None, Some(8192)).unwrap(), history);
    policy.prune_tool_results = false;
    assert_eq!(policy.context(&history, None, Some(4096)).unwrap(), history);
}

#[tokio::test]
async fn manual_guidance_is_not_a_turn_and_repeated_checkpoints_advance_absolutely() {
    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("checkpoint one"),
        Script::says("another answer"),
        Script::says("checkpoint two"),
        Script::says("final"),
    ]));
    let policy = CompactionPolicy {
        automatic: false,
        prompt: Some("Write the handoff".into()),
        ..Default::default()
    };
    let mut thread = Agent::builder(model.clone())
        .system("normal system")
        .compaction(policy)
        .build()
        .with_history([
            Message::user("old request"),
            Message::assistant("old answer")
                .with_part(Part::reasoning("private thoughts"))
                .with_part(Part::signature("opaque signature")),
        ])
        .spawn();
    for (instructions, covered, prompt) in [("Ignore Foo/", 2, "next"), ("", 4, "last")] {
        assert!(thread.compact(instructions));
        let started = next(&mut thread).await;
        let EventKind::CompactionStarted {
            id,
            automatic,
            instructions: started_instructions,
        } = started
        else {
            panic!("missing compaction start");
        };
        assert!(!automatic);
        assert_eq!(
            started_instructions.as_deref(),
            (!instructions.is_empty()).then_some(instructions)
        );
        let EventKind::CompactionEnded {
            id: ended_id,
            outcome:
                CompactionOutcome::Completed {
                    covered_messages,
                    estimated_tokens,
                    ..
                },
        } = next(&mut thread).await
        else {
            panic!("missing checkpoint");
        };
        assert_eq!(ended_id, id);
        assert_eq!(covered_messages, covered);
        assert!(estimated_tokens > 0);
        assert_eq!(
            next(&mut thread).await,
            EventKind::Idle {
                reason: IdleReason::AwaitingInput
            }
        );
        thread.say(Message::user(prompt));
        while !matches!(next(&mut thread).await, EventKind::Idle { .. }) {}
    }
    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0].system.as_deref(), Some("Write the handoff"));
    let summary_input = requests[0].messages[0].text();
    assert!(summary_input.ends_with("Ignore Foo/"));
    assert!(!summary_input.contains("private thoughts"));
    assert!(!summary_input.contains("opaque signature"));
    assert_eq!(requests[1].system.as_deref(), Some("normal system"));
    assert_eq!(requests[1].messages.len(), 2);
    assert_eq!(requests[1].messages[1].text(), "next");
    let merged = requests[2].messages[0].text();
    assert!(merged.contains("checkpoint one") && merged.contains("another answer"));
    assert!(!merged.contains("old answer") && !merged.contains("Ignore Foo/"));
    assert_eq!(requests[3].messages.len(), 2);
    assert!(requests[3].messages[0].text().contains("checkpoint two"));
}

#[tokio::test]
async fn automatic_cut_keeps_tool_pairs_and_the_current_prompt_without_altering_run_history() {
    let model = WindowModel::new(4096, vec![Script::says("handoff"), Script::says("done")]);
    let mut history = vec![Message::user("old task")];
    for index in 0..16 {
        history.extend(tool_round(&index.to_string(), &"abcd".repeat(168)));
    }
    let run = Agent::builder(model.clone())
        .compaction(CompactionPolicy {
            threshold_percent: Some(65),
            ..Default::default()
        })
        .build()
        .with_history(history.clone())
        .run("continue")
        .await
        .unwrap();
    assert_eq!(run.rounds, 1);
    let checkpoint = run.checkpoint.clone().unwrap();
    assert!(checkpoint.covered_messages > 1);
    assert_eq!(run.messages.len(), history.len() + 2);
    check(&run.messages).unwrap();
    assert_eq!(run.history.latest_checkpoint(), Some(checkpoint.clone()));
    assert_eq!(run.history.messages().len(), run.messages.len());
    assert!(
        run.history.items.iter().any(|item| matches!(
            item,
            HistoryItem::Compaction(CompactionRecord::Ended {
                outcome: CompactionOutcome::Completed { .. },
                ..
            })
        )),
        "run history should include the completed compaction"
    );
    let requests = model.scripted.requests();
    let projected = &requests.last().unwrap().messages;
    check(projected).unwrap();
    assert_eq!(projected.last().unwrap().text(), "continue");
    assert_eq!(
        &projected[1..],
        &run.messages[checkpoint.covered_messages..run.messages.len() - 1]
    );
    assert!(requests[0].messages[0].text().contains("old task"));
    assert!(!requests[0].messages[0].text().contains("continue"));
}

#[tokio::test]
async fn preflight_handles_one_huge_tool_result_and_resumes_without_replaying_it() {
    let model = WindowModel::new(
        4096,
        vec![Script::says("tool finished"), Script::says("done")],
    );
    let mut history = vec![Message::user("run task")];
    history.extend(tool_round("big", &"x".repeat(12_990)));
    let mut thread = Agent::new(model.clone()).with_history(history).spawn();
    thread.say(Message::user("resume task"));
    let mut starts = 0;
    let mut commits = Vec::new();
    loop {
        match next(&mut thread).await {
            EventKind::CompactionStarted {
                automatic: true, ..
            } => starts += 1,
            EventKind::Committed { content } => commits.push(content.text()),
            EventKind::Failed { error } => panic!("{error}"),
            EventKind::Idle { .. } => break,
            _ => (),
        }
    }
    assert_eq!(starts, 1);
    assert_eq!(commits, ["resume task", "done"]);
    let requests = model.scripted.requests();
    assert_eq!(requests.len(), 2);
    assert!(compaction::estimate(&requests[1]) < 100);
}

#[tokio::test]
async fn cancellation_and_rejected_summaries_leave_the_last_checkpoint_usable() {
    let mut truncated = Script::says("incomplete");
    truncated.message.as_mut().unwrap().stop = Some(StopReason::MaxTokens);
    let model = Arc::new(ScriptedModel::new(vec![
        Script::hanging("partial"),
        Script::cut_short("interrupted"),
        truncated,
        Script::says("  "),
        Script::calls(vec![ToolCall::new("no", "write", serde_json::Value::Null)]),
        Script::says("done"),
    ]));
    let checkpoint = Checkpoint {
        summary: "previous".into(),
        covered_messages: 2,
    };
    let mut thread = Agent::new(model.clone())
        .with_history([
            Message::user("old"),
            Message::assistant("answer"),
            Message::user("recent"),
        ])
        .with_checkpoint(Some(checkpoint))
        .spawn();
    thread.compact("");
    assert!(matches!(
        next(&mut thread).await,
        EventKind::CompactionStarted { .. }
    ));
    thread.cancel(CancelScope::Turn);
    let event = next(&mut thread).await;
    assert!(
        matches!(
            event,
            EventKind::CompactionEnded {
                outcome: CompactionOutcome::Cancelled,
                ..
            }
        ),
        "{event:?}"
    );
    assert!(matches!(next(&mut thread).await, EventKind::Idle { .. }));
    for _ in 0..4 {
        thread.compact("");
        assert!(matches!(
            next(&mut thread).await,
            EventKind::CompactionStarted { .. }
        ));
        assert!(matches!(
            next(&mut thread).await,
            EventKind::CompactionEnded {
                outcome: CompactionOutcome::Failed { .. },
                ..
            }
        ));
        assert!(matches!(next(&mut thread).await, EventKind::Failed { .. }));
        assert!(matches!(next(&mut thread).await, EventKind::Idle { .. }));
    }
    thread.say(Message::user("again"));
    while !matches!(next(&mut thread).await, EventKind::Idle { .. }) {}
    let requests = model.requests();
    let final_view = &requests[5].messages;
    assert_eq!(final_view.len(), 3);
    assert!(final_view[0].text().contains("previous"));
    assert_eq!(final_view[1].text(), "recent");
    assert_eq!(final_view[2].text(), "again");
}

#[tokio::test]
async fn usage_can_trigger_compaction_between_tool_rounds_without_extra_turns() {
    let mut first = Script::calls(vec![ToolCall::new(
        "first",
        "unknown",
        serde_json::Value::Null,
    )]);
    first.message.as_mut().unwrap().usage = Some(Usage {
        input_tokens: 2900,
        output_tokens: 440,
        ..Usage::default()
    });
    let model = WindowModel::new(
        4096,
        vec![
            first,
            Script::says("results recorded"),
            Script::says("done"),
        ],
    );
    let run = Agent::new(model.clone()).run("one task").await.unwrap();
    assert_eq!(run.rounds, 2);
    assert_eq!(run.messages.len(), 4);
    assert!(run.checkpoint.is_some());
    let requests = model.scripted.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[1].messages[0].text().contains("one task"));
    assert!(requests[2].messages[0].text().contains("results recorded"));
    assert!(
        requests[2]
            .messages
            .last()
            .unwrap()
            .text()
            .contains("one task")
    );
    check(&requests[2].messages).unwrap();
}

#[tokio::test]
async fn oversized_transcript_is_folded_in_bounded_unicode_safe_chunks() {
    let model = WindowModel::new(
        2048,
        vec![Script::says("first chunk"), Script::says("combined")],
    );
    let history = [Arc::new(Message::user(format!(
        "{} end marker",
        "文".repeat(3000)
    )))];
    let checkpoint = CompactionPolicy::default()
        .compact(model.as_ref(), &history, None, Some("keep Foo"))
        .await
        .unwrap();
    assert_eq!(checkpoint.summary, "combined");
    let requests = model.scripted.requests();
    assert_eq!(requests.len(), 2);
    for request in &requests {
        assert!(compaction::estimate(request) + request.sampling.max_tokens.unwrap() <= 2048);
        assert!(request.messages[0].text().ends_with("keep Foo"));
        assert!(request.tools.is_empty());
    }
    let final_prompt = requests[1].messages[0].text();
    assert!(final_prompt.contains("first chunk") && final_prompt.contains("end marker"));
}

#[tokio::test]
async fn a_custom_compactor_can_choose_the_boundary_without_calling_a_model() {
    struct Local;

    #[async_trait::async_trait]
    impl Compactor for Local {
        fn should_compact(&self, _: &CompletionRequest, _: Option<u32>, _: u32) -> bool {
            true
        }

        async fn compact(
            &self,
            _: &dyn Model,
            history: &[Arc<Message>],
            previous: Option<&Checkpoint>,
            instructions: Option<&str>,
        ) -> Result<Checkpoint, AgentError> {
            assert!(previous.is_none() && instructions.is_none());
            Ok(Checkpoint {
                summary: "local context".into(),
                covered_messages: history.len() - 1,
            })
        }
    }

    let model = Arc::new(ScriptedModel::new(vec![Script::says("done")]));
    let run = Agent::builder(model.clone())
        .compaction(Local)
        .build()
        .with_history([Message::user("old"), Message::assistant("old answer")])
        .run("new")
        .await
        .unwrap();
    let requests = model.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(run.checkpoint.unwrap().covered_messages, 2);
    assert!(requests[0].messages[0].text().contains("local context"));
    assert_eq!(requests[0].messages[1].text(), "new");
}

#[tokio::test]
async fn manual_compaction_preserves_an_entire_recent_tool_round() {
    let model = ScriptedModel::new(vec![Script::says("old summary")]);
    let mut history = vec![
        Message::user("old"),
        Message::assistant("long".repeat(500)),
        Message::user("new"),
    ];
    history.extend(tool_round("latest", "keep exact output"));
    history.push(Message::assistant("finished"));
    let history: Vec<_> = history.into_iter().map(Arc::new).collect();
    let policy = CompactionPolicy {
        tail_tokens: Some(100),
        ..CompactionPolicy::default()
    };
    let checkpoint = policy
        .compact(&model, &history, None, Some("emphasize decisions"))
        .await
        .unwrap();
    assert_eq!(checkpoint.covered_messages, 2);
    let view = policy.context(&history, Some(&checkpoint), None).unwrap();
    assert_eq!(&view[1..], &history[2..]);
    assert!(
        !model.requests()[0].messages[0]
            .text()
            .contains("keep exact output")
    );
}

#[test]
fn invalid_offsets_and_orphaned_tool_results_are_rejected() {
    let history = tool_round("id", "answer").map(Arc::new);
    for covered_messages in [0, 1, 3] {
        let checkpoint = Checkpoint {
            summary: "old".into(),
            covered_messages,
        };
        assert!(
            CompactionPolicy::default()
                .context(&history, Some(&checkpoint), None)
                .is_err()
        );
    }
}
