use celeste_client::{
    Client, Command, Error, EventKind, IdleReason, ModelConfig, Session, SessionOptions,
    TurnRequest, TurnTool, WorkspaceConfig,
};
use celeste_core::{
    Attachment, CompletionRequest, Delta, Message, Model, Part, Reasoning, Role, Script,
    ScriptedModel, ToolCall, ToolStatus, Usage,
};
use celeste_server::{Config, Server, config::TitleModel};
use futures_util::StreamExt;
use std::{path::Path, sync::Arc, time::Duration};
use tokio::{task::JoinHandle, time::timeout};

async fn start(dir: &Path, model: Arc<ScriptedModel>) -> (Client, JoinHandle<()>) {
    Config {
        title_model: TitleModel::Disabled,
        ..Default::default()
    }
    .save(&dir.join(Config::FILE_NAME))
    .unwrap();
    let listener = Server::load_or_init_in(dir)
        .unwrap()
        .with_resolver(move |_, _| Ok(model.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::local_in(dir).unwrap();
    let task = tokio::spawn(async move { listener.serve().await.unwrap() });
    (client, task)
}

#[tokio::test]
async fn completion_preserves_request_stream_and_authoritative_message() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![Script {
        deltas: vec![Delta::reasoning("think"), Delta::text("draft")],
        message: Some(Message::assistant("final")),
        hangs: false,
    }]));
    let (client, task) = start(dir.path(), model.clone()).await;
    let remote = client.model("scripted", "scripted");
    let request = CompletionRequest::user("hi")
        .with_reasoning(Reasoning::High)
        .with_system("hello")
        .with_extra("example", serde_json::json!([1, 2]));
    let mut stream = remote.stream(&request).await.unwrap();
    assert_eq!(
        stream.next().await.unwrap().unwrap(),
        Delta::reasoning("think")
    );
    assert_eq!(stream.next().await.unwrap().unwrap(), Delta::text("draft"));
    assert_eq!(stream.finish().await.unwrap(), Message::assistant("final"));
    assert_eq!(model.requests(), vec![request.clone()]);
    assert!(remote.complete(&request).await.is_err());
    task.abort();
}

#[tokio::test]
async fn all_three_entry_points_accept_the_same_model_preference() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("first"),
        Script::says("second"),
    ]));
    let (client, task) = start(dir.path(), model.clone()).await;
    let config = ModelConfig::new("scripted", "scripted").with_reasoning(Reasoning::Low);
    let completion = celeste_client::Completion::new(config.clone(), CompletionRequest::user("one"));
    let answer = client
        .completion(completion)
        .await
        .unwrap()
        .finish()
        .await
        .unwrap();
    assert_eq!(answer.text(), "first");
    let turn = TurnRequest::new(config.clone(), Message::user("two"));
    let result = client.turn(turn).await.unwrap().finish().await.unwrap();
    assert_eq!(result.answer.text(), "second");
    assert!(
        model
            .requests()
            .iter()
            .all(|r| r.reasoning == config.reasoning)
    );
    assert!(client.list().await.unwrap().is_empty());
    let session = client.session(config.clone()).await.unwrap();
    assert_eq!(session.snapshot().options.main_model(), config);
    let explicit = celeste_client::Completion::new(
        config,
        CompletionRequest::user("three").with_reasoning(Reasoning::Off),
    );
    assert_eq!(explicit.request.reasoning, Some(Reasoning::Off));
    task.abort();
}

#[tokio::test]
async fn model_validation_resolves_without_completions_or_threads() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::named("valid", vec![]));
    let resolved = model.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |provider, name| {
            if provider == "scripted" && name == "valid" {
                Ok(resolved.clone())
            } else {
                Err(celeste_core::ModelError::BadModel {
                    model: name.into(),
                    message: format!("not registered for {provider}"),
                })
            }
        })
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let task = tokio::spawn(listener.serve());

    client.validate_model("scripted", "valid").await.unwrap();
    assert!(matches!(
        client.validate_model("scripted", "missing").await,
        Err(Error::Server(message))
            if message.contains("missing") && message.contains("not registered for scripted")
    ));
    assert!(model.requests().is_empty());
    assert!(client.list().await.unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn authentication_precedes_session_access() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::load_or_init_in(dir.path())
        .unwrap()
        .bind()
        .await
        .unwrap();
    let mut bad = server.endpoint().clone();
    bad.token.clear();
    let task = tokio::spawn(server.serve());
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let base = format!("http://127.0.0.1:{}", bad.port);
    let response = http
        .post(format!("{base}{}", celeste_protocol::http::VALIDATE_MODEL))
        .header("content-type", "application/json")
        .body(r#"{"provider":"scripted","model":"valid"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    let response = http
        .put(format!("{base}{}/1/title", celeste_protocol::http::SESSIONS))
        .header("content-type", "application/json")
        .body(r#"{"title":"Unauthorized"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(matches!(
        Client::new(bad).list().await,
        Err(Error::Server(_))
    ));
    let client = Client::local_in(dir.path()).unwrap();
    assert!(client.list().await.unwrap().is_empty());
    assert!(matches!(
        client.attach(999.into()).await,
        Err(Error::Server(_))
    ));
    task.abort();
}

async fn turn(session: &mut Session, prompt: &str) {
    timeout(Duration::from_secs(5), async {
        session.say(Message::user(prompt)).await.unwrap();
        loop {
            let event = session.next().await.unwrap();
            assert_eq!(event.thread, session.id());
            match event.kind {
                EventKind::Idle {
                    reason: IdleReason::TurnComplete,
                } => break,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn directory_workspaces_and_session_auto_approval_round_trip() {
    use celeste_client::ServerEvent;

    let config = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (client, task) = start(config.path(), Arc::new(ScriptedModel::new(vec![]))).await;
    let workspace = client.create_workspace(dir.path()).await.unwrap();
    assert_eq!(
        workspace.directory,
        Some(dir.path().canonicalize().unwrap())
    );
    assert_eq!(
        client.create_workspace(dir.path().join(".")).await.unwrap(),
        workspace
    );
    assert!(matches!(
        client.create_workspace(".").await,
        Err(Error::Server(_))
    ));

    assert!(matches!(
        client.create_workspace(config.path()).await,
        Err(Error::Server(_))
    ));

    let session = client.create_session(workspace.id, "test").await.unwrap();
    assert!(!session.auto_approve);
    let mut live = client
        .create_thread(session.id, SessionOptions::new("scripted", "scripted"))
        .await
        .unwrap();
    for enabled in [true, false] {
        let updated = client.set_auto_approve(session.id, enabled).await.unwrap();
        assert_eq!(updated.auto_approve, enabled);
        let event = timeout(Duration::from_secs(5), live.next_event())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event, ServerEvent::SessionUpdated(updated.clone()));
        assert_eq!(client.sessions(workspace.id).await.unwrap(), [updated]);
    }
    task.abort();
}

#[tokio::test]
async fn renaming_a_session_notifies_live_threads_and_rejects_invalid_titles() {
    use celeste_client::ServerEvent;

    let config = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (client, task) = start(config.path(), Arc::new(ScriptedModel::new(vec![]))).await;
    let workspace = client.create_workspace(dir.path()).await.unwrap();
    let session = client
        .create_session(workspace.id, "Original")
        .await
        .unwrap();
    let mut expected = client.set_auto_approve(session.id, true).await.unwrap();
    let mut live = client
        .create_thread(session.id, SessionOptions::new("scripted", "scripted"))
        .await
        .unwrap();

    expected.main_thread_id = Some(live.id());
    expected.title = "Review workspace".into();
    let updated = client.set_title(session.id, &expected.title).await.unwrap();
    assert_eq!(updated, expected);
    let event = timeout(Duration::from_secs(5), live.next_event())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event, ServerEvent::SessionUpdated(updated));

    for title in ["", "   ", "bad\ntitle", "bad\0title"] {
        assert!(matches!(
            client.set_title(session.id, title).await,
            Err(Error::Server(_))
        ));
    }
    assert_eq!(client.sessions(workspace.id).await.unwrap(), [expected]);
    task.abort();
}

#[tokio::test]
async fn sessions_reattach_live_and_resume_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("one"),
        Script::says("two"),
        Script::says("three"),
    ]));
    let (client, task) = start(dir.path(), model.clone()).await;
    let mut first = client
        .create(SessionOptions::new("scripted", "scripted"))
        .await
        .unwrap();
    let id = first.id();
    turn(&mut first, "a").await;
    drop(first);
    let mut second = client.attach(id).await.unwrap();
    assert_eq!(
        second.snapshot().messages(),
        [Message::user("a"), Message::assistant("one")]
    );
    turn(&mut second, "b").await;
    task.abort();
    let _ = task.await;
    let (client, task) = start(dir.path(), model.clone()).await;
    assert_eq!(client.list().await.unwrap(), [id]);
    let mut restored = client.attach(id).await.unwrap();
    assert_eq!(restored.snapshot().messages().len(), 4);
    turn(&mut restored, "c").await;
    assert_eq!(model.requests()[2].messages.len(), 5);
    restored.send(Command::Shutdown).await.unwrap();
    assert!(matches!(
        restored.next().await.unwrap().kind,
        EventKind::Idle {
            reason: IdleReason::Shutdown
        }
    ));
    task.abort();
}

#[tokio::test]
async fn live_say_and_interject_accept_messages_and_validate_input() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("first"),
        Script::hanging("partial"),
        Script::says("steered"),
    ]));
    let (client, task) = start(dir.path(), model.clone()).await;
    timeout(Duration::from_secs(10), async {
        let mut thread = client
            .create(SessionOptions::new("scripted", "scripted"))
            .await
            .unwrap();
        for invalid in [Message::assistant("nope"), Message::user("   ")] {
            let error = thread.say(invalid).await.unwrap_err();
            assert!(
                matches!(error, Error::Server(ref message) if message.contains("nonempty user message")),
                "{error}"
            );
            let error = thread.interject(Message::assistant("nope")).await.unwrap_err();
            assert!(
                matches!(error, Error::Server(ref message) if message.contains("user message")),
                "{error}"
            );
        }
        let attachment = Attachment::new("note.bin", "application/x-unknown", vec![1, 2, 3]);
        let input = Message::new(
            Role::User,
            vec![Part::text("look"), Part::Attachment(attachment.clone())],
        );
        thread.say(input).await.unwrap();
        loop {
            match thread.next().await.unwrap().kind {
                EventKind::Idle {
                    reason: IdleReason::TurnComplete,
                } => break,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
        let requests = model.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].messages.last().unwrap().parts.iter().any(
            |part| matches!(part, Part::Attachment(file) if file == &attachment)
        ));

        let big = Message::new(
            Role::User,
            vec![Part::Attachment(Attachment::new(
                "big.png",
                "image/png",
                vec![0; celeste_protocol::MAX_INPUT + 1],
            ))],
        );
        let error = thread.say(big).await.unwrap_err();
        assert!(
            matches!(error, Error::Server(ref message) if message.contains("8 MiB") && message.contains("budget")),
            "{error}"
        );
        let escaped = Message::user("\"".repeat(celeste_protocol::MAX_INPUT));
        let error = thread.say(escaped).await.unwrap_err();
        assert!(
            matches!(error, Error::Server(ref message) if message.contains("size limit")),
            "{error}"
        );

        thread.say(Message::user("start")).await.unwrap();
        while !matches!(thread.next().await.unwrap().kind, EventKind::Delta { .. }) {}
        thread.interject(Message::user("change")).await.unwrap();
        loop {
            match thread.next().await.unwrap().kind {
                EventKind::Idle {
                    reason: IdleReason::TurnComplete,
                } => break,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
        let snapshot = client.attach(thread.id()).await.unwrap();
        let saved = snapshot.snapshot().messages();
        assert!(saved.iter().any(|message| message.text() == "change"), "{saved:?}");
        assert!(saved.iter().any(|message| message.text() == "steered"), "{saved:?}");
    })
    .await
    .unwrap();
    task.abort();
}

#[tokio::test]
async fn turn_input_budget_and_frame_are_bounded_without_capability_validation() {
    let config = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("ok"),
        Script::says("history"),
    ]));
    let (client, task) = start(config.path(), model.clone()).await;

    let attachment = Attachment::new("file.bin", "application/x-unknown", vec![1, 2, 3]);
    let mut request = ephemeral_request("unused");
    request.input = Message::new(Role::User, vec![Part::Attachment(attachment.clone())]);
    let result = timeout(Duration::from_secs(5), async {
        client.turn(request).await.unwrap().finish().await.unwrap()
    })
    .await
    .unwrap();
    assert_eq!(result.answer.text(), "ok");
    assert!(
        result.messages[0]
            .parts
            .iter()
            .any(|part| matches!(part, Part::Attachment(file) if file == &attachment))
    );

    let mut request = ephemeral_request("unused");
    request.input = Message::new(
        Role::User,
        vec![Part::Attachment(Attachment::new(
            "big.png",
            "image/png",
            vec![0; celeste_protocol::MAX_INPUT + 1],
        ))],
    );
    let error = client.turn(request).await.err().unwrap();
    assert!(
        matches!(error, Error::Server(ref message) if message.contains("8 MiB") && message.contains("budget")),
        "{error}"
    );

    // The budget applies to the current input only; a large historical
    // attachment must not reject a fresh turn.
    let mut request = ephemeral_request("unused");
    request.input = Message::new(
        Role::User,
        vec![Part::Attachment(Attachment::new(
            "input.png",
            "image/png",
            vec![0; 1],
        ))],
    );
    request.history = vec![Message::new(
        Role::User,
        vec![Part::Attachment(Attachment::new(
            "history.png",
            "image/png",
            vec![0; celeste_protocol::MAX_INPUT],
        ))],
    )];
    let result = timeout(Duration::from_secs(5), async {
        client.turn(request).await.unwrap().finish().await.unwrap()
    })
    .await
    .unwrap();
    assert_eq!(result.answer.text(), "history");

    let mut request = ephemeral_request("unused");
    request.input = Message::user("\"".repeat(celeste_protocol::MAX_INPUT));
    let error = client.turn(request).await.err().unwrap();
    assert!(
        matches!(error, Error::Server(ref message) if message.contains("size limit")),
        "{error}"
    );

    assert_eq!(model.requests().len(), 2);
    task.abort();
}

#[tokio::test]
async fn manual_compaction_projects_status_and_resume_without_replacing_history() {
    let dir = tempfile::tempdir().unwrap();
    let instructions = "Keep the release date";
    let summary = "Release scheduled for June";
    let report = serde_json::json!({
        "summary": "Ready",
        "completed": [],
        "in_progress": [],
        "blockers": [],
        "next_steps": []
    });
    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("The original answer is June"),
        Script::says(summary),
        Script::says(report.to_string()),
        Script::says("Resumed"),
    ]));
    let (client, task) = start(dir.path(), model.clone()).await;
    timeout(Duration::from_secs(8), async {
        let mut session = client
            .create(SessionOptions::new("scripted", "scripted"))
            .await
            .unwrap();
        let id = session.id();
        assert!(session.snapshot().checkpoint().is_none());
        turn(&mut session, "When is the release?").await;
        session.compact(instructions).await.unwrap();
        let started = session.next().await.unwrap().kind;
        let EventKind::CompactionStarted {
            id: compaction,
            automatic,
            instructions: started_instructions,
        } = started
        else {
            panic!("expected compaction start, got {started:?}");
        };
        assert!(!automatic);
        assert_eq!(started_instructions.as_deref(), Some(instructions));
        let checkpoint = match session.next().await.unwrap().kind {
            EventKind::CompactionEnded {
                id,
                outcome:
                    celeste_client::CompactionOutcome::Completed {
                        summary: ended_summary,
                        covered_messages,
                        estimated_tokens,
                    },
            } => {
                assert_eq!(id, compaction);
                assert!(estimated_tokens > 0);
                celeste_client::Checkpoint {
                    summary: ended_summary,
                    covered_messages,
                }
            }
            other => panic!("expected compaction, got {other:?}"),
        };
        assert_eq!(
            checkpoint,
            celeste_client::Checkpoint {
                summary: summary.into(),
                covered_messages: 2,
            }
        );
        assert_eq!(client.status(id).await.unwrap().summary, "Ready");
        assert_eq!(
            session.next().await.unwrap().kind,
            EventKind::Idle {
                reason: IdleReason::AwaitingInput
            }
        );
        let requests = model.requests();
        let compact = &requests[1];
        assert!(compact.tools.is_empty());
        let transcript = compact.messages.last().unwrap().text();
        assert!(transcript.contains("When is the release?"));
        assert!(transcript.contains("The original answer is June"));
        assert!(transcript.contains(instructions));
        let status = &requests[2];
        assert_eq!(status.messages.len(), 2);
        assert!(status.messages[0].text().contains(summary));
        assert!(status.tools.is_empty());

        let live = client.attach(id).await.unwrap();
        let fork = client.fork_thread(id).await.unwrap();
        let copy = client.attach(fork.id).await.unwrap();
        assert_eq!(copy.snapshot().history, live.snapshot().history);
        assert_eq!(copy.snapshot().checkpoint(), live.snapshot().checkpoint());
        assert_eq!(fork.fork_point, 2);
        assert_eq!(live.snapshot().checkpoint(), Some(checkpoint));
        assert_eq!(
            live.snapshot().messages(),
            [
                Message::user("When is the release?"),
                Message::assistant("The original answer is June"),
            ]
        );
        task.abort();
        let _ = task.await;
        let (client, task) = start(dir.path(), model.clone()).await;
        let mut resumed = client.attach(id).await.unwrap();
        assert_eq!(resumed.snapshot(), live.snapshot());
        turn(&mut resumed, "Continue").await;
        let requests = model.requests();
        let follow_up = &requests[3];
        assert_eq!(follow_up.messages.len(), 2);
        assert_eq!(follow_up.messages[0], status.messages[0]);
        assert_eq!(follow_up.messages[1].text(), "Continue");
        let latest = client.attach(id).await.unwrap();
        assert_eq!(latest.snapshot().messages().len(), 4);
        assert_eq!(latest.snapshot().checkpoint(), live.snapshot().checkpoint());
        task.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn attached_client_can_cancel_a_detached_turn() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script {
            deltas: vec![
                Delta::reasoning("think"),
                Delta::text("par"),
                Delta::text("tial"),
            ],
            message: None,
            hangs: true,
        },
        Script::says("after cancel"),
    ]));
    let (client, task) = start(dir.path(), model).await;
    timeout(Duration::from_secs(5), async {
        let mut first = client
            .create(SessionOptions::new("scripted", "scripted"))
            .await
            .unwrap();
        let id = first.id();
        first.say(Message::user("start")).await.unwrap();
        while !matches!(first.next().await.unwrap().kind, EventKind::Delta { delta } if delta == Delta::text("tial")) {}
        drop(first);
        let mut other = client.attach(id).await.unwrap();
        assert_eq!(other.snapshot().messages().len(), 1);
        for expected in [Delta::reasoning("think"), Delta::text("partial")] {
            assert!(matches!(other.next().await.unwrap().kind, EventKind::Delta { delta } if delta == expected));
        }
        other
            .send(Command::Cancel {
                scope: celeste_client::CancelScope::Turn,
            })
            .await
            .unwrap();
        while !matches!(other.next().await.unwrap().kind, EventKind::Idle { .. }) {}
        turn(&mut other, "follow-up").await;
        let snapshot = client.attach(id).await.unwrap();
        assert_eq!(snapshot.snapshot().messages()[1].text(), "partial");
        assert_eq!(snapshot.snapshot().messages()[3].text(), "after cancel");
    })
    .await
    .unwrap();
    task.abort();
}

#[tokio::test]
async fn a_fork_can_replace_a_running_main_without_interrupting_it() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::hanging("unfinished text"),
        Script::says("Because the input is empty"),
    ]));
    let (client, task) = start(dir.path(), model).await;
    timeout(Duration::from_secs(5), async {
        let session = client.create_session(1, "New").await.unwrap();
        let mut worker = client
            .create_thread(session.id, SessionOptions::new("mock", "model"))
            .await
            .unwrap();
        let original = worker.id();
        worker.say(Message::user("Fix the parser")).await.unwrap();
        while !matches!(worker.next().await.unwrap().kind, EventKind::Delta { .. }) {}
        let fork = client.fork_thread(original).await.unwrap();
        drop(worker);
        let mut questions = client.attach(fork.id).await.unwrap();
        assert_eq!(
            questions.snapshot().messages(),
            [Message::user("Fix the parser")]
        );
        turn(&mut questions, "Why is this failing?").await;
        assert!(client.delete_thread(original).await.is_err());
        assert!(client.delete_thread(fork.id).await.is_err());
        let promoted = client.promote_thread(fork.id).await.unwrap();
        assert_eq!(promoted.main_thread_id, Some(fork.id));
        assert_eq!(promoted.title, "Why is this failing");
        let mut worker = client.attach(original).await.unwrap();
        assert!(worker.active_at_attach());
        worker.send(Command::Shutdown).await.unwrap();
        while !matches!(
            worker.next().await.unwrap().kind,
            EventKind::Idle {
                reason: IdleReason::Shutdown
            }
        ) {}
        assert_eq!(client.delete_thread(original).await.unwrap(), promoted);
        let survivor = client.threads(session.id).await.unwrap().pop().unwrap();
        assert_eq!(survivor.parent_thread_id, None);
        assert_eq!(
            client
                .attach(fork.id)
                .await
                .unwrap()
                .snapshot()
                .messages()
                .len(),
            3
        );
        assert!(client.attach(original).await.is_err());
    })
    .await
    .unwrap();
    task.abort();
}

#[tokio::test]
async fn tool_round_is_replayable_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let call = celeste_core::ToolCall::new("t", "unknown", serde_json::json!({}));
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![call]),
        Script::says("done"),
    ]));
    let (client, task) = start(dir.path(), model.clone()).await;
    let mut session = client
        .create(SessionOptions::new("scripted", "scripted"))
        .await
        .unwrap();
    turn(&mut session, "run").await;
    task.abort();
    let _ = task.await;
    let (client, task) = start(dir.path(), model).await;
    let restored = client.attach(session.id()).await.unwrap();
    let history = restored.snapshot().messages();
    celeste_core::check(&history).unwrap();
    assert_eq!(history[2].tool_results().next().unwrap().id, "t");
    assert_eq!(history[3].text(), "done");
    task.abort();
}

#[tokio::test]
async fn large_records_survive_live_delivery_and_snapshot_replay() {
    let dir = tempfile::tempdir().unwrap();
    let length = celeste_protocol::MAX_FRAME + 1;
    let model = Arc::new(ScriptedModel::new(vec![Script {
        deltas: vec![],
        message: Some(Message::assistant("x".repeat(length))),
        hangs: false,
    }]));
    let (client, task) = start(dir.path(), model).await;
    let mut thread = client
        .create(SessionOptions::new("scripted", "large"))
        .await
        .unwrap();
    timeout(Duration::from_secs(30), async {
        thread.say(Message::user("large")).await.unwrap();
        let mut delivered = false;
        loop {
            match thread.next().await.unwrap().kind {
                EventKind::Committed { content } if content.role == celeste_core::Role::Assistant => {
                    assert_eq!(content.text().len(), length);
                    delivered = true;
                }
                EventKind::Idle {
                    reason: IdleReason::TurnComplete,
                } => break,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
        assert!(delivered);
        let restored = client.attach(thread.id()).await.unwrap();
        let messages = restored.snapshot().messages();
        assert_eq!(messages[0].text(), "large");
        assert_eq!(messages[1].text().len(), length);
    })
    .await
    .unwrap();
    task.abort();
}

#[tokio::test]
async fn one_proof_authorizes_only_one_request_on_its_original_connection() {
    use celeste_protocol::http::{AUTH, CHALLENGE, Handshake, LIVE, PROOF, THREADS};
    use reqwest::StatusCode;

    let dir = tempfile::tempdir().unwrap();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .bind()
        .await
        .unwrap();
    let endpoint = listener.endpoint().clone();
    let base = format!("http://127.0.0.1:{}", endpoint.port);
    let task = tokio::spawn(listener.serve());
    let client = || {
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .http1_only()
            .build()
            .unwrap()
    };
    let first = client();
    let second = client();
    let nonce = "c".repeat(64);
    let legacy = first
        .get(format!("{base}/v2/auth"))
        .header(CHALLENGE, &nonce)
        .send()
        .await
        .unwrap();
    assert!(!legacy.status().is_success());
    assert!(!legacy.headers().contains_key(PROOF));
    let hello = first
        .get(format!("{base}{AUTH}"))
        .header(CHALLENGE, &nonce)
        .send()
        .await
        .unwrap();
    assert_eq!(hello.status(), StatusCode::NO_CONTENT);
    let proof = Handshake::new(
        &endpoint,
        &nonce,
        hello.headers()[CHALLENGE].to_str().unwrap(),
    )
    .unwrap();
    assert_eq!(hello.headers()[PROOF], proof.server);
    drop(hello);
    let get = |connection: &reqwest::Client, path: &str| {
        connection
            .get(format!("{base}{path}"))
            .header("authorization", &proof.client)
            .send()
    };
    assert_eq!(
        get(&second, LIVE).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let accepted = get(&first, THREADS).await.unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(accepted.bytes().await.unwrap().as_ref(), b"[]");
    assert_eq!(
        get(&first, THREADS).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    task.abort();
}

#[tokio::test]
async fn provider_validation_never_echoes_a_key() {
    let dir = tempfile::tempdir().unwrap();
    let (client, task) = start(dir.path(), Arc::new(ScriptedModel::new(vec![]))).await;
    assert!(client.providers().await.unwrap().is_empty());
    let error = client
        .add_provider(celeste_client::ProviderRegistration {
            id: celeste_client::ProviderId::Codex,
            api_key: Some("do-not-display".into()),
        })
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Server(_)));
    assert!(!error.to_string().contains("do-not-display"));
    task.abort();
}

#[tokio::test]
async fn dropping_a_completion_cancels_an_upstream_waiting_for_its_first_token() {
    struct Waiting {
        spec: celeste_core::ModelSpec,
        started: tokio::sync::Notify,
        active: Arc<tokio::sync::Mutex<()>>,
    }

    #[async_trait::async_trait]
    impl Model for Waiting {
        fn spec(&self) -> &celeste_core::ModelSpec {
            &self.spec
        }

        async fn stream(
            &self,
            _: &CompletionRequest,
        ) -> celeste_core::Result<celeste_core::CompletionStream> {
            let _active = self.active.lock().await;
            self.started.notify_one();
            std::future::pending().await
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(Waiting {
        spec: celeste_core::ModelSpec::new("waiting", "test"),
        started: tokio::sync::Notify::new(),
        active: Arc::default(),
    });
    let provider = model.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let task = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let remote = client.model("test", "waiting");
        let stream = remote.stream(&CompletionRequest::user("hi")).await.unwrap();
        model.started.notified().await;
        assert!(model.active.try_lock().is_err());
        drop(stream);
        drop(model.active.lock().await);
    })
    .await
    .unwrap();
    task.abort();
}

fn ephemeral_request(prompt: &str) -> TurnRequest {
    TurnRequest::new(
        ModelConfig {
            provider: "scripted".into(),
            model: "scripted".into(),
            reasoning: None,
        },
        Message::user(prompt),
    )
}

fn with_usage(mut script: Script, usage: Usage) -> Script {
    script.message = script.message.map(|message| message.with_usage(usage));
    script
}

#[tokio::test]
async fn turn_runs_a_real_read_tool_loop_with_history_and_aggregated_usage() {
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        workspace.path().join("notes.txt"),
        "the secret word is orchid\n",
    )
    .unwrap();
    let history = vec![
        Message::user("earlier question"),
        Message::assistant("earlier answer").with_usage(Usage {
            input_tokens: 1000,
            output_tokens: 500,
            cached_input_tokens: Some(900),
            reasoning_tokens: Some(400),
        }),
    ];
    let first_usage = Usage {
        input_tokens: 10,
        output_tokens: 2,
        cached_input_tokens: Some(4),
        reasoning_tokens: Some(1),
    };
    let final_usage = Usage {
        input_tokens: 20,
        output_tokens: 5,
        cached_input_tokens: Some(6),
        reasoning_tokens: None,
    };
    let call = ToolCall::new("read-1", "read", serde_json::json!({"path": "notes.txt"}));
    let model = Arc::new(ScriptedModel::new(vec![
        with_usage(Script::calls(vec![call.clone()]), first_usage),
        with_usage(Script::says("The secret word is orchid"), final_usage),
    ]));
    let (client, task) = start(config.path(), model.clone()).await;
    let input = Message::user("What is in notes.txt?");
    let mut request = ephemeral_request("unused");
    request.input = input.clone();
    request.system = Some("Use the workspace tools".into());
    request.history = history.clone();
    request.tools = vec![TurnTool::Read];
    request.workspace = Some(WorkspaceConfig::read_only(workspace.path()));
    request.limits.max_rounds = Some(4);
    request.limits.timeout_seconds = Some(10);

    let mut stream = client.turn(request).await.unwrap();
    let mut events = Vec::new();
    timeout(Duration::from_secs(10), async {
        while let Some(item) = stream.next().await {
            events.push(item.unwrap());
        }
    })
    .await
    .unwrap();
    let result = stream.finish().await.unwrap();

    let committed: Vec<Message> = events
        .iter()
        .filter_map(|event| match event {
            EventKind::Committed { content } => Some(content.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(committed, result.messages);
    assert_eq!(
        result.messages.len(),
        4,
        "only the input and this turn's messages are returned, not prior history"
    );
    assert_eq!(committed[0], input);
    assert_eq!(committed[1].tool_calls().next().unwrap(), &call);
    let tool_result = committed[2].tool_results().next().expect("tool answer");
    assert_eq!(tool_result.id, "read-1");
    assert_eq!(tool_result.status, ToolStatus::Ok);
    assert!(
        tool_result.text().contains("the secret word is orchid"),
        "{}",
        tool_result.text()
    );
    assert_eq!(committed[3].text(), "The secret word is orchid");
    assert_eq!(result.answer.text(), "The secret word is orchid");
    assert_eq!(result.answer.usage, Some(final_usage));

    assert!(events.iter().any(
        |event| matches!(event, EventKind::ToolRequested { call: requested } if requested == &call)
    ));
    assert!(events.iter().any(|event| matches!(
        event,
        EventKind::ToolFinished(result)
            if result.id == "read-1"
                && result.status == ToolStatus::Ok
                && result.text().contains("orchid")
    )));

    // Only the assistant messages produced by this turn contribute, including
    // both the tool-calling round and the final answer.
    assert_eq!(
        result.usage,
        Usage {
            input_tokens: 30,
            output_tokens: 7,
            cached_input_tokens: Some(10),
            reasoning_tokens: Some(1),
        }
    );

    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    let first = &requests[0];
    assert_eq!(first.system.as_deref(), Some("Use the workspace tools"));
    assert_eq!(
        first
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["read"]
    );
    assert_eq!(first.messages.len(), history.len() + 1);
    for (index, expected) in history.iter().enumerate() {
        assert_eq!(first.messages[index].as_ref(), expected);
    }
    assert_eq!(first.messages.last().unwrap().as_ref(), &input);
    let second = &requests[1];
    assert_eq!(second.messages.len(), history.len() + 3);
    assert_eq!(second.messages.last().unwrap().as_ref(), &committed[2]);
    assert!(
        second
            .messages
            .last()
            .unwrap()
            .tool_results()
            .next()
            .unwrap()
            .text()
            .contains("orchid")
    );

    assert!(client.list().await.unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn turns_are_ephemeral_and_are_not_persisted_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![Script::says("ephemeral")]));
    let (client, task) = start(dir.path(), model).await;
    let mut request = ephemeral_request("remember this");
    request.history = vec![
        Message::user("earlier"),
        Message::assistant("earlier answer"),
    ];
    let result = timeout(Duration::from_secs(5), async {
        client.turn(request).await.unwrap().finish().await.unwrap()
    })
    .await
    .unwrap();
    assert_eq!(result.answer.text(), "ephemeral");
    assert_eq!(result.messages.len(), 2);
    assert!(client.list().await.unwrap().is_empty());
    assert!(client.sessions(1).await.unwrap().is_empty());
    assert!(
        client
            .workspaces()
            .await
            .unwrap()
            .iter()
            .all(|workspace| workspace.directory.is_none())
    );
    task.abort();
    let _ = task.await;

    let (client, task) = start(dir.path(), Arc::new(ScriptedModel::new(vec![]))).await;
    assert!(client.list().await.unwrap().is_empty());
    assert!(client.sessions(1).await.unwrap().is_empty());
    assert!(
        client
            .workspaces()
            .await
            .unwrap()
            .iter()
            .all(|workspace| workspace.directory.is_none())
    );
    task.abort();
}

#[tokio::test]
async fn dropping_a_turn_stream_cancels_the_upstream_model_wait() {
    struct Waiting {
        spec: celeste_core::ModelSpec,
        started: tokio::sync::Notify,
        active: Arc<tokio::sync::Mutex<()>>,
    }

    #[async_trait::async_trait]
    impl Model for Waiting {
        fn spec(&self) -> &celeste_core::ModelSpec {
            &self.spec
        }

        async fn stream(
            &self,
            _: &CompletionRequest,
        ) -> celeste_core::Result<celeste_core::CompletionStream> {
            let _active = self.active.lock().await;
            self.started.notify_one();
            std::future::pending().await
        }
    }

    let config = tempfile::tempdir().unwrap();
    let model = Arc::new(Waiting {
        spec: celeste_core::ModelSpec::new("waiting", "test"),
        started: tokio::sync::Notify::new(),
        active: Arc::default(),
    });
    let provider = model.clone();
    let listener = Server::load_or_init_in(config.path())
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let task = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let mut request = ephemeral_request("hi");
        request.model.provider = "test".into();
        request.model.model = "waiting".into();
        let stream = client.turn(request).await.unwrap();
        model.started.notified().await;
        assert!(model.active.try_lock().is_err());
        drop(stream);
        // Reacquiring the lock proves the server dropped the in-flight model
        // future when the response stream was disconnected.
        drop(model.active.lock().await);
    })
    .await
    .unwrap();
    assert!(client.list().await.unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn turn_validation_errors_are_returned_without_starting_a_completion() {
    let config = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![]));
    let (client, task) = start(config.path(), model.clone()).await;

    assert!(matches!(
        client.turn(ephemeral_request("")).await,
        Err(Error::Server(message)) if message.contains("nonempty user message")
    ));
    let mut request = ephemeral_request("hi");
    request.input = Message::assistant("hi");
    assert!(matches!(
        client.turn(request).await,
        Err(Error::Server(message)) if message.contains("user message")
    ));
    let mut request = ephemeral_request("hi");
    request.limits.max_rounds = Some(0);
    assert!(matches!(
        client.turn(request).await,
        Err(Error::Server(message)) if message.contains("1..=1024")
    ));
    let mut request = ephemeral_request("hi");
    request.limits.timeout_seconds = Some(601);
    assert!(matches!(
        client.turn(request).await,
        Err(Error::Server(message)) if message.contains("1..=600")
    ));
    let mut request = ephemeral_request("hi");
    request.tools = vec![TurnTool::Read];
    assert!(matches!(
        client.turn(request).await,
        Err(Error::Server(message)) if message.contains("require a workspace")
    ));
    let mut request = ephemeral_request("hi");
    request.tools = vec![TurnTool::Write];
    request.workspace = Some(WorkspaceConfig::read_only(workspace.path()));
    assert!(matches!(
        client.turn(request).await,
        Err(Error::Server(message)) if message.contains("writable workspace sandbox")
    ));

    assert!(model.requests().is_empty());
    assert!(client.list().await.unwrap().is_empty());
    task.abort();
}

#[tokio::test]
async fn turn_stream_reports_model_and_broken_history_errors() {
    let config = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![]));
    let (client, task) = start(config.path(), model.clone()).await;

    let stream = client.turn(ephemeral_request("hi")).await.unwrap();
    let error = stream.finish().await.unwrap_err();
    assert!(
        matches!(&error, Error::Server(message) if message.contains("no answer left")),
        "{error:?}"
    );
    assert_eq!(model.requests().len(), 1);

    let mut request = ephemeral_request("hi");
    request.history = vec![Message::tool_use(vec![ToolCall::new(
        "missing",
        "read",
        serde_json::json!({"path": "missing.txt"}),
    )])];
    let stream = client.turn(request).await.unwrap();
    let error = stream.finish().await.unwrap_err();
    assert!(
        matches!(&error, Error::Server(message) if message.contains("missing") && message.contains("has no answer")),
        "{error:?}"
    );
    assert_eq!(
        model.requests().len(),
        1,
        "broken history is rejected before requesting another completion"
    );
    assert!(client.list().await.unwrap().is_empty());
    task.abort();
}
