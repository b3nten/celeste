use std::{sync::Arc, time::Duration};

use celeste_client::{
    Client, Command, EventKind, IdleReason, ServerEvent, SessionOptions, SettingsChange,
};
use celeste_core::{Message, Reasoning, Script, ScriptedModel, ToolCall};
use celeste_server::{Config, Server};
use serde_json::json;
use tokio::time::timeout;

#[cfg(unix)]
#[tokio::test]
async fn an_unanswered_approval_survives_disconnect_and_is_settled_for_all_clients() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().canonicalize().unwrap().join("a");
    Config {
        coding_workspace: Some(project.path().into()),
        title_model: celeste_server::config::TitleModel::Disabled,
        ..Config::default()
    }
    .save(&dir.path().join(Config::FILE_NAME))
    .unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![ToolCall::new(
            "a",
            "write",
            json!({"path":target, "content":"approved"}),
        )]),
        Script::says("finished"),
    ]));
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .with_resolver(move |_, _| Ok(model.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(8), async {
        let mut initial = client
            .create(SessionOptions::new("scripted", "test"))
            .await
            .unwrap();
        let id = initial.id();
        initial.say(Message::user("write a")).await.unwrap();
        let approval = loop {
            if let ServerEvent::Approval(request) = initial.next_event().await.unwrap() {
                break request;
            }
        };
        drop(initial);
        let mut second = client.attach(id).await.unwrap();
        let mut observer = client.attach(id).await.unwrap();
        for connection in [&mut second, &mut observer] {
            assert_eq!(
                connection.next_event().await.unwrap(),
                ServerEvent::Approval(approval.clone())
            );
        }
        assert!(!target.exists());
        second.decide(approval.id, true).await.unwrap();
        let mut settled = false;
        loop {
            match observer.next_event().await.unwrap() {
                ServerEvent::Settled(answered) => {
                    assert_eq!(answered, approval.id);
                    settled = true;
                }
                ServerEvent::Agent(event)
                    if matches!(
                        event.kind,
                        EventKind::Idle {
                            reason: IdleReason::TurnComplete
                        }
                    ) =>
                {
                    break;
                }
                _ => {}
            }
        }
        assert!(settled);
        assert_eq!(std::fs::read_to_string(target).unwrap(), "approved");
    })
    .await
    .unwrap();
    service.abort();
}

#[tokio::test]
async fn model_and_reasoning_changes_are_reflected_in_the_thread_listing() {
    let dir = tempfile::tempdir().unwrap();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(|provider, model| {
            assert_eq!(provider, "scripted");
            Ok(Arc::new(ScriptedModel::named(model, vec![])))
        })
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(8), async {
        let project = tempfile::tempdir().unwrap();
        let workspace = client.create_workspace(project.path()).await.unwrap();
        let session = client
            .create_session(workspace.id, "Settings")
            .await
            .unwrap();
        let mut thread = client
            .create_thread(session.id, SessionOptions::new("scripted", "initial"))
            .await
            .unwrap();
        thread
            .send(Command::Configure {
                settings: SettingsChange {
                    model: Some("scripted:next:version".into()),
                    reasoning: Some(Reasoning::Budget(1024)),
                },
            })
            .await
            .unwrap();
        loop {
            match thread.next().await.unwrap().kind {
                EventKind::Configured { .. } => break,
                EventKind::ConfigureFailed { reason } => panic!("{reason}"),
                _ => {}
            }
        }
        let options = &client.threads(session.id).await.unwrap()[0].options;
        assert_eq!(options.model, "next:version");
        assert_eq!(options.reasoning, Some(Reasoning::Budget(1024)));
    })
    .await
    .unwrap();
    service.abort();
}

#[tokio::test]
async fn settings_compaction_and_status_are_journalled_and_come_back_on_attach() {
    use celeste_client::{
        CompactionOutcome, CompactionRecord, ConfiguredEntry, HistoryItem, ServerEvent,
        ServerExtension, ServerItem, StatusId, StatusRecord, TurnOutcome,
    };
    async fn status_item(
        thread: &mut celeste_client::Session,
    ) -> (StatusId, celeste_client::StatusReport) {
        loop {
            if let ServerEvent::Item(ServerItem::Custom(ServerExtension::Status(
                StatusRecord::Received { id, report },
            ))) = thread.next_event().await.unwrap()
            {
                return (id, report);
            }
        }
    }

    let dir = tempfile::tempdir().unwrap();
    // Titles cost a model request; this test spends every script on purpose.
    Config {
        title_model: celeste_server::config::TitleModel::Disabled,
        ..Config::default()
    }
    .save(&dir.path().join(Config::FILE_NAME))
    .unwrap();
    let report = json!({
        "summary": "Nearly done",
        "completed": ["One"],
        "in_progress": [],
        "blockers": [],
        "next_steps": []
    });
    let model = Arc::new(ScriptedModel::named(
        "next",
        vec![
            Script::says("First answer"),
            Script::says("Checkpoint summary"),
            Script::says(report.to_string()),
        ],
    ));
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, _| Ok(model.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(8), async {
        let mut thread = client
            .create(SessionOptions::new("scripted", "initial"))
            .await
            .unwrap();
        let id = thread.id();
        thread.say(Message::user("Question")).await.unwrap();
        while !matches!(thread.next().await.unwrap().kind, EventKind::Idle { .. }) {}

        thread
            .send(Command::Configure {
                settings: SettingsChange {
                    model: Some("scripted:next".into()),
                    reasoning: Some(Reasoning::Budget(1024)),
                },
            })
            .await
            .unwrap();
        let configured = loop {
            match thread.next().await.unwrap().kind {
                EventKind::Configured {
                    model,
                    provider,
                    context_window,
                    reasoning,
                } => {
                    break ConfiguredEntry {
                        provider,
                        model,
                        context_window,
                        reasoning,
                    };
                }
                _ => {}
            }
        };
        assert_eq!(
            configured,
            ConfiguredEntry {
                provider: "scripted".into(),
                model: "next".into(),
                context_window: None,
                reasoning: Some(Reasoning::Budget(1024)),
            }
        );

        thread
            .send(Command::Compact {
                instructions: "Keep the dates".into(),
            })
            .await
            .unwrap();
        let (compaction_id, instructions) = loop {
            match thread.next().await.unwrap().kind {
                EventKind::CompactionStarted {
                    id,
                    automatic,
                    instructions,
                } => {
                    assert!(!automatic);
                    break (id, instructions);
                }
                _ => {}
            }
        };
        assert_eq!(instructions.as_deref(), Some("Keep the dates"));
        let outcome = loop {
            match thread.next().await.unwrap().kind {
                EventKind::CompactionEnded { id: ended, outcome } => {
                    assert_eq!(ended, compaction_id);
                    break outcome;
                }
                _ => {}
            }
        };
        match &outcome {
            CompactionOutcome::Completed {
                summary,
                covered_messages,
                estimated_tokens,
            } => {
                assert_eq!(summary, "Checkpoint summary");
                assert_eq!(*covered_messages, 2);
                assert!(*estimated_tokens > 0);
            }
            other => panic!("expected a completed compaction, got {other:?}"),
        }
        while !matches!(thread.next().await.unwrap().kind, EventKind::Idle { .. }) {}

        let report = client.status(id).await.unwrap();
        assert_eq!(report.summary, "Nearly done");
        let (status_id, received) = status_item(&mut thread).await;
        assert_eq!(received, report);

        // The unified history survives a restart and a fork, while the agent's
        // message projection stays exactly the two messages of the one turn.
        let snapshot = client.attach(id).await.unwrap().snapshot().clone();
        let expected_items = vec![
            HistoryItem::Message(Message::user("Question")),
            HistoryItem::Message(Message::assistant("First answer")),
            HistoryItem::Configured(configured),
            HistoryItem::Compaction(CompactionRecord::Started {
                id: compaction_id,
                automatic: false,
                instructions,
            }),
            HistoryItem::Compaction(CompactionRecord::Ended {
                id: compaction_id,
                outcome,
            }),
            HistoryItem::Custom(ServerExtension::Status(StatusRecord::Requested {
                id: status_id,
            })),
            HistoryItem::Custom(ServerExtension::Status(StatusRecord::Received {
                id: status_id,
                report: report.clone(),
            })),
        ];
        assert_eq!(snapshot.history.items, expected_items);
        assert_eq!(snapshot.messages().len(), 2);
        assert_eq!(snapshot.turn.last_outcome, Some(TurnOutcome::Completed));
        let fork = client.fork_thread(id).await.unwrap();
        let copy = client.attach(fork.id).await.unwrap();
        assert_eq!(copy.snapshot().history, snapshot.history);
        assert_eq!(copy.snapshot().turn.active, None);
        assert_eq!(
            copy.snapshot().turn.last_outcome,
            Some(TurnOutcome::Completed)
        );
    })
    .await
    .unwrap();
    service.abort();
}
