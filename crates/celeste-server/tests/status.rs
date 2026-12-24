use std::{sync::Arc, time::Duration};

use celeste_client::{Client, EventKind, IdleReason, ServerEvent, SessionOptions};
use celeste_core::{Message, ResponseFormat, Script, ScriptedModel, ToolCall};
use celeste_server::Server;
use serde_json::json;

#[tokio::test]
async fn status_is_a_tool_free_fork_even_during_a_pending_approval() {
    let config = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let notes = outside.path().canonicalize().unwrap().join("notes");
    let report = json!({
        "summary": "Waiting for approval",
        "completed": [],
        "in_progress": ["Edit notes"],
        "blockers": ["Approval"],
        "next_steps": ["Review notes"]
    });
    std::fs::write(project.path().join("plan"), "Review notes").unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![ToolCall::new(
            "lookup",
            "read",
            json!({"path":"plan"}),
        )]),
        Script::calls(vec![ToolCall::new(
            "edit",
            "write",
            json!({"path":notes, "content":"hello"}),
        )]),
        Script::says(report.to_string()),
        Script::calls(vec![ToolCall::new(
            "attempt",
            "write",
            json!({"path":"plan", "content":"changed"}),
        )]),
        Script::says("The plan is to review notes"),
        Script::says("Done"),
        Script::says("invalid report"),
    ]));
    let provider = model.clone();
    celeste_server::Config {
        title_model: celeste_server::config::TitleModel::Disabled,
        ..Default::default()
    }
    .save(&config.path().join(celeste_server::Config::FILE_NAME))
    .unwrap();
    let listener = Server::load_or_init_in(config.path())
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let server = tokio::spawn(listener.serve());
    tokio::time::timeout(Duration::from_secs(8), async {
        let workspace = client.create_workspace(project.path()).await.unwrap();
        let session = client.create_session(workspace.id, "New").await.unwrap();
        let mut thread = client
            .create_thread(session.id, SessionOptions::new("scripted", "main"))
            .await
            .unwrap();
        let id = thread.id();
        assert!(client.status(id).await.is_err());
        thread.say(Message::user("Edit notes")).await.unwrap();
        let approval = loop {
            if let ServerEvent::Approval(request) = thread.next_event().await.unwrap() {
                break request;
            }
        };
        let status = client.status(id).await.unwrap();
        assert_eq!(status.blockers, ["Approval"]);
        assert_eq!(client.list().await.unwrap(), [id]);
        assert!(!notes.exists());
        let requests = model.requests();
        let fork = &requests[2];
        assert!(matches!(
            fork.response_format,
            Some(ResponseFormat::Schema { .. })
        ));
        assert!(fork.tools.is_empty());
        assert_eq!(fork.messages[0].text(), "Edit notes");
        assert_eq!(fork.messages.len(), 4);
        assert_eq!(fork.messages[1].tool_calls().next().unwrap().id, "lookup");
        assert!(
            fork.messages[2]
                .tool_results()
                .next()
                .unwrap()
                .text()
                .contains("Review notes")
        );
        celeste_core::check(&fork.messages).unwrap();

        let branch = client.fork_thread(id).await.unwrap();
        assert_eq!(branch.parent_thread_id, Some(id));
        assert_eq!(branch.fork_point, 4);
        let mut questions = client.attach(branch.id).await.unwrap();
        assert!(!questions.active_at_attach());
        let questions_messages = questions.snapshot().messages();
        assert_eq!(questions_messages.len(), 5);
        celeste_core::check(&questions_messages).unwrap();
        assert!(
            questions_messages[4]
                .tool_results()
                .next()
                .unwrap()
                .is_cancelled()
        );
        questions
            .say(Message::user("What is the plan?"))
            .await
            .unwrap();
        let mut denied = false;
        loop {
            match questions.next_event().await.unwrap() {
                ServerEvent::Approval(_) => panic!("fork requested write approval"),
                ServerEvent::Agent(event) => match event.kind {
                    EventKind::ToolFinished(result) => denied = result.is_denied(),
                    EventKind::Idle {
                        reason: IdleReason::TurnComplete,
                    } => break,
                    EventKind::Failed { error } => panic!("{error}"),
                    _ => {}
                },
                _ => {}
            }
        }
        assert!(!denied);
        let requests = model.requests();
        assert!(requests[3].tools.iter().any(|tool| tool.name == "write"));
        assert_eq!(
            std::fs::read_to_string(project.path().join("plan")).unwrap(),
            "changed"
        );
        assert!(client.attach(id).await.unwrap().active_at_attach());
        assert!(!notes.exists());
        thread.decide(approval.id, true).await.unwrap();
        loop {
            match thread.next().await.unwrap().kind {
                EventKind::Idle {
                    reason: IdleReason::TurnComplete,
                } => break,
                EventKind::Failed { error } => panic!("{error}"),
                _ => {}
            }
        }
        assert!(client.status(id).await.is_err());
        let restored = client.attach(id).await.unwrap();
        let messages = restored.snapshot().messages();
        assert_eq!(messages.len(), 6);
        assert_eq!(messages[5].text(), "Done");
        assert_eq!(model.requests()[5].messages.len(), 5);
        assert_eq!(std::fs::read_to_string(notes).unwrap(), "hello");
    })
    .await
    .unwrap();
    server.abort();
}
