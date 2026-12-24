use std::{path::Path, sync::Arc, time::Duration};

use celeste_client::{
    Client, Command, EventKind, IdleReason, ServerEvent, Session, SessionOptions, TurnOutcome,
};
use celeste_core::{Message, Reasoning, Script, ScriptedModel, ToolCall};
use celeste_server::{Config, Server};
use serde_json::json;
use tokio::{task::JoinHandle, time::timeout};

async fn serve(path: &Path, scripts: Vec<Script>) -> (Client, JoinHandle<()>) {
    let model = Arc::new(ScriptedModel::new(scripts));
    let reviewer: Arc<dyn celeste_core::Model> = Arc::new(ScriptedModel::new(
        (0..64)
            .map(|_| Script::says(r#"{"decision":"allow","reason":"safe in test"}"#))
            .collect(),
    ));
    let mut config = Config::load_or_init(path).unwrap();
    config.title_model = celeste_server::config::TitleModel::Disabled;
    config.review_model = Some(celeste_server::config::NamedModel {
        provider: "review".into(),
        model: "model".into(),
    });
    config.save(&path.join(Config::FILE_NAME)).unwrap();
    let listener = Server::load_or_init_in(path)
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .with_resolver(move |provider, name| {
            if (provider, name) == ("review", "model") {
                Ok(reviewer.clone())
            } else {
                Ok(model.clone())
            }
        })
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let task = tokio::spawn(async move { listener.serve().await.unwrap() });
    (client, task)
}

async fn stop(task: JoinHandle<()>) {
    task.abort();
    let _ = task.await;
}

async fn finish(thread: &mut Session, expected: Option<(&str, bool)>) -> String {
    timeout(Duration::from_secs(8), async {
        let mut decision = expected;
        let mut answer = String::new();
        loop {
            match thread.next_event().await.unwrap() {
                ServerEvent::Approval(approval) => {
                    let (name, allow) = decision.take().expect("unexpected approval request");
                    assert_eq!(approval.call.name, name);
                    thread.decide(approval.id, allow).await.unwrap();
                }
                ServerEvent::Agent(event) => match event.kind {
                    EventKind::Idle {
                        reason: IdleReason::TurnComplete,
                    } => break,
                    EventKind::Failed { error } => panic!("{error}"),
                    EventKind::ToolFinished(result) => answer = result.text().to_owned(),
                    _ => {}
                },
                ServerEvent::Settled(_)
                | ServerEvent::Review(_)
                | ServerEvent::SessionUpdated(_)
                | ServerEvent::ThreadUpdated(_)
                | ServerEvent::Item(_) => {}
                ServerEvent::WorkerWarning(error) => {
                    panic!("unexpected subagent warning: {error}")
                }
            }
        }
        assert!(decision.is_none(), "approval was skipped");
        answer
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn directory_title_and_thread_ownership_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (client, service) = serve(dir.path(), vec![Script::says("response")]).await;
    let design = tempfile::tempdir().unwrap();
    let engineering = tempfile::tempdir().unwrap();
    let first = client.create_workspace(design.path()).await.unwrap();
    let second = client.create_workspace(engineering.path()).await.unwrap();
    assert_eq!(
        first,
        client
            .create_workspace(design.path().join("."))
            .await
            .unwrap()
    );
    let session = client.create_session(first.id, "Review").await.unwrap();
    let other = client.create_session(second.id, "Review").await.unwrap();
    assert!(!session.auto_approve);
    assert_eq!(
        client.sessions(first.id).await.unwrap(),
        std::slice::from_ref(&session)
    );
    let mut options = SessionOptions::new("scripted", "example");
    options.reasoning = Some(Reasoning::High);
    let mut thread = client
        .create_thread(session.id, options.clone())
        .await
        .unwrap();
    let sibling = client
        .create_thread(session.id, options.clone())
        .await
        .unwrap();
    assert_ne!(thread.id(), sibling.id());
    thread.say(Message::user("first")).await.unwrap();
    finish(&mut thread, None).await;
    assert_eq!(client.sessions(first.id).await.unwrap()[0].title, "first");
    assert!(client.threads(other.id).await.unwrap().is_empty());
    let id = thread.id();
    drop((thread, sibling));
    stop(service).await;

    let (client, service) = serve(dir.path(), vec![]).await;
    assert!(client.workspaces().await.unwrap().contains(&first));
    let threads = client.threads(session.id).await.unwrap();
    assert_eq!(threads.len(), 2);
    assert!(threads.iter().all(|thread| thread.options == options));
    let restored = client.attach(id).await.unwrap();
    assert_eq!(restored.snapshot().messages()[1].text(), "response");
    assert_eq!(client.sessions(first.id).await.unwrap()[0].title, "first");
    stop(service).await;
}

#[cfg(unix)]
#[tokio::test]
async fn auto_approval_applies_to_existing_threads_and_does_not_cross_sessions() {
    let config_dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    Config {
        coding_workspace: Some(project.path().into()),
        host_commands: [(
            "platform".into(),
            vec!["/usr/bin/uname".into(), "-s".into()],
        )]
        .into(),
        ..Config::default()
    }
    .save(&config_dir.path().join(Config::FILE_NAME))
    .unwrap();
    let probe = || {
        Script::calls(vec![ToolCall::new(
            "one",
            "host_info",
            json!({"command":"platform"}),
        )])
    };
    let host = || {
        Script::calls(vec![ToolCall::new(
            "two",
            "bash",
            json!({"command":"printf ok > result", "unsandboxed": true}),
        )])
    };
    let scripts = vec![
        probe(),
        Script::says("done"),
        probe(),
        Script::says("done"),
        host(),
        Script::says("done"),
        host(),
        Script::says("done"),
        host(),
        Script::says("done"),
    ];
    let (client, service) = serve(config_dir.path(), scripts).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let first = client
        .create_session(workspace.id, "Allowed")
        .await
        .unwrap();
    let second = client.create_session(workspace.id, "Manual").await.unwrap();
    let options = SessionOptions::new("test", "example");
    let mut allowed = client
        .create_thread(first.id, options.clone())
        .await
        .unwrap();
    let mut manual = client.create_thread(second.id, options).await.unwrap();
    client.set_auto_approve(first.id, true).await.unwrap();
    allowed.say(Message::user("probe")).await.unwrap();
    let result = finish(&mut allowed, None).await;
    assert!(matches!(result.as_str(), "Darwin" | "Linux"), "{result}");
    manual.say(Message::user("probe")).await.unwrap();
    finish(&mut manual, Some(("host_info", false))).await;
    manual
        .say(Message::user("deny host command"))
        .await
        .unwrap();
    finish(&mut manual, Some(("bash", false))).await;
    let target = project.path().join("result");
    assert!(!target.exists());
    manual.say(Message::user("approve once")).await.unwrap();
    finish(&mut manual, Some(("bash", true))).await;
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "ok");
    std::fs::remove_file(&target).unwrap();
    allowed.say(Message::user("write")).await.unwrap();
    finish(&mut allowed, None).await;
    assert_eq!(std::fs::read_to_string(target).unwrap(), "ok");
    stop(service).await;
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn workspace_access_is_direct_and_external_access_is_reviewed_unless_enabled() {
    let config = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let base = parent.path().canonicalize().unwrap();
    let project = base.join("project");
    std::fs::create_dir(&project).unwrap();
    let inside = project.join("notes");
    let outside = base.join("notes");
    let edit = |path: &Path| {
        json!({
            "path": path,
            "edits": [{"old_string":"before", "new_string":"after"}]
        })
    };
    let calls = [
        ("write", json!({"path":"notes", "content":"before"})),
        ("edit", edit(&inside)),
        ("read", json!({"path":inside})),
        ("bash", json!({"command":"printf confined"})),
        (
            "write",
            json!({"file_path":"../notes", "content":"blocked"}),
        ),
        ("write", json!({"path":outside, "content":"before"})),
        ("read", json!({"path":"../notes"})),
        ("edit", edit(&outside)),
        ("read", json!({"path":outside})),
        ("write", json!({"path":"../notes", "content":"updated"})),
        (
            "read",
            json!({"path":config.path().canonicalize().unwrap().join(Config::FILE_NAME)}),
        ),
        (
            "bash",
            json!({"command":"printf escaped > ../notes", "sandbox":false}),
        ),
        ("bash", json!({"command":"printf escaped > ../notes"})),
        ("read", json!({"path":outside})),
    ];
    let scripts = calls
        .into_iter()
        .flat_map(|(name, args)| {
            [
                Script::calls(vec![ToolCall::new("file", name, args)]),
                Script::says("done"),
            ]
        })
        .collect();
    let (client, service) = serve(config.path(), scripts).await;
    let workspace = client.create_workspace(&project).await.unwrap();
    let session = client.create_session(workspace.id, "Review").await.unwrap();
    let mut thread = client
        .create_thread(session.id, SessionOptions::new("test", "example"))
        .await
        .unwrap();
    for step in ["write", "edit"] {
        thread.say(Message::user(step)).await.unwrap();
        finish(&mut thread, None).await;
    }
    thread.say(Message::user("read")).await.unwrap();
    assert!(finish(&mut thread, None).await.contains("after"));
    thread
        .say(Message::user("sandboxed command"))
        .await
        .unwrap();
    assert_eq!(finish(&mut thread, None).await, "confined");
    thread.say(Message::user("deny outside")).await.unwrap();
    finish(&mut thread, Some(("write", false))).await;
    assert!(!outside.exists());
    thread
        .say(Message::user("allow outside once"))
        .await
        .unwrap();
    finish(&mut thread, Some(("write", true))).await;
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "before");
    thread.say(Message::user("read outside")).await.unwrap();
    finish(&mut thread, Some(("read", false))).await;
    client.set_auto_approve(session.id, true).await.unwrap();
    thread.say(Message::user("edit outside")).await.unwrap();
    finish(&mut thread, None).await;
    thread.say(Message::user("read outside")).await.unwrap();
    assert!(finish(&mut thread, None).await.contains("after"));
    thread.say(Message::user("write outside")).await.unwrap();
    finish(&mut thread, None).await;
    thread.say(Message::user("protected config")).await.unwrap();
    assert!(finish(&mut thread, None).await.contains("protected"));
    thread.say(Message::user("invalid override")).await.unwrap();
    assert!(
        finish(&mut thread, None)
            .await
            .contains("sandbox overrides")
    );
    thread
        .say(Message::user("regular bash stays sandboxed"))
        .await
        .unwrap();
    finish(&mut thread, None).await;
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "updated");
    client.set_auto_approve(session.id, false).await.unwrap();
    thread.say(Message::user("read again")).await.unwrap();
    assert!(
        finish(&mut thread, Some(("read", true)))
            .await
            .contains("updated")
    );
    stop(service).await;
}

#[cfg(unix)]
#[tokio::test]
async fn read_sends_pixels_and_asks_for_paths_outside_the_workspace() {
    const TINY_PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 218, 99, 252, 207, 192, 80,
        15, 0, 4, 133, 1, 128, 132, 169, 140, 33, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    let config = tempfile::tempdir().unwrap();
    let parent = tempfile::tempdir().unwrap();
    let base = parent.path().canonicalize().unwrap();
    let project = base.join("project");
    std::fs::create_dir(&project).unwrap();
    let inside = project.join("pic.png");
    let outside = base.join("outside.png");
    std::fs::write(&inside, TINY_PNG).unwrap();
    std::fs::write(&outside, TINY_PNG).unwrap();
    let call =
        |path: &Path| Script::calls(vec![ToolCall::new("image", "read", json!({"path": path}))]);
    let scripts = vec![
        call(&inside),
        Script::says("done"),
        call(&outside),
        Script::says("done"),
        call(&outside),
        Script::says("done"),
    ];
    let (client, service) = serve(config.path(), scripts).await;
    let workspace = client.create_workspace(&project).await.unwrap();
    let session = client.create_session(workspace.id, "Images").await.unwrap();
    let mut thread = client
        .create_thread(session.id, SessionOptions::new("test", "example"))
        .await
        .unwrap();
    thread.say(Message::user("inside")).await.unwrap();
    let caption = finish(&mut thread, None).await;
    assert!(
        caption.contains("pic.png") && caption.contains("1x1"),
        "{caption}"
    );
    let watched = client.attach(thread.id()).await.unwrap();
    assert!(
        watched.snapshot().messages().iter().any(|message| {
            message
                .tool_results()
                .flat_map(|r| &r.output.attachments)
                .any(|image| image.data == TINY_PNG && image.media_type == "image/png")
        }),
        "the committed tool answer should carry the image pixels"
    );
    drop(watched);
    thread.say(Message::user("outside denied")).await.unwrap();
    finish(&mut thread, Some(("read", false))).await;
    thread.say(Message::user("outside allowed")).await.unwrap();
    let caption = finish(&mut thread, Some(("read", true))).await;
    assert!(
        caption.contains("outside.png") && caption.contains("1x1"),
        "{caption}"
    );
    stop(service).await;
}

#[tokio::test]
async fn pending_messages_are_snapshotted_and_can_be_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let (client, service) = serve(
        dir.path(),
        vec![Script::hanging("partial"), Script::says("later")],
    )
    .await;
    let mut thread = client
        .create(SessionOptions::new("scripted", "scripted"))
        .await
        .unwrap();
    let id = thread.id();
    timeout(Duration::from_secs(8), async {
        thread.say(Message::user("first")).await.unwrap();
        while !matches!(thread.next().await.unwrap().kind, EventKind::Delta { .. }) {}
        thread.say(Message::user("second")).await.unwrap();
        let queue_id = loop {
            if let EventKind::QueueUpdated { pending } = thread.next().await.unwrap().kind
                && let Some(item) = pending.iter().find(|item| item.text == "second")
            {
                break item.id;
            }
        };
        let attached = client.attach(id).await.unwrap();
        assert_eq!(attached.snapshot().pending.len(), 1);
        assert_eq!(attached.snapshot().pending[0].id, queue_id);
        drop(attached);

        thread
            .send(Command::DropQueued { id: queue_id })
            .await
            .unwrap();
        loop {
            if let EventKind::QueueUpdated { pending } = thread.next().await.unwrap().kind {
                assert!(pending.is_empty());
                break;
            }
        }
        thread
            .send(Command::DropQueued { id: queue_id })
            .await
            .unwrap();
        loop {
            if let EventKind::QueueDropRejected { id: rejected, .. } =
                thread.next().await.unwrap().kind
            {
                assert_eq!(rejected, queue_id);
                break;
            }
        }
        thread
            .send(Command::Cancel {
                scope: celeste_client::CancelScope::Turn,
            })
            .await
            .unwrap();
        while !matches!(thread.next().await.unwrap().kind, EventKind::Idle { .. }) {}
    })
    .await
    .unwrap();
    stop(service).await;
}

#[tokio::test]
async fn an_interrupted_turn_can_be_retried_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let (client, service) = serve(dir.path(), vec![Script::hanging("partial")]).await;
    let mut thread = client
        .create(SessionOptions::new("scripted", "scripted"))
        .await
        .unwrap();
    let id = thread.id();
    timeout(Duration::from_secs(8), async {
        thread.say(Message::user("start")).await.unwrap();
        while !matches!(thread.next().await.unwrap().kind, EventKind::Delta { .. }) {}
    })
    .await
    .unwrap();
    drop(thread);
    drop(client);
    stop(service).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let (client, service) = serve(dir.path(), vec![Script::says("done")]).await;
    let mut resumed = client.attach(id).await.unwrap();
    assert_eq!(
        resumed.snapshot().turn.last_outcome,
        Some(TurnOutcome::Interrupted)
    );
    assert_eq!(resumed.snapshot().turn.active, None);
    resumed.send(Command::Retry).await.unwrap();
    let mut commits = vec![];
    timeout(Duration::from_secs(8), async {
        let mut outcome = None;
        loop {
            match resumed.next().await.unwrap().kind {
                EventKind::Committed { content } => commits.push(content.text()),
                EventKind::TurnFinished { outcome: value, .. } => outcome = Some(value),
                EventKind::Idle { .. } => break,
                EventKind::Failed { error } => panic!("{error}"),
                _ => (),
            }
        }
        assert_eq!(outcome, Some(TurnOutcome::Completed));
    })
    .await
    .unwrap();
    assert_eq!(commits, ["done"]);
    stop(service).await;
}

#[tokio::test]
async fn configured_turn_duration_is_applied_to_server_threads() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![Script::says("done")]));
    Config {
        title_model: celeste_server::config::TitleModel::Disabled,
        max_duration: Some(0),
        ..Config::default()
    }
    .save(&dir.path().join(Config::FILE_NAME))
    .unwrap();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, _| Ok(model.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(async move { listener.serve().await.unwrap() });
    let mut thread = client
        .create(SessionOptions::new("scripted", "scripted"))
        .await
        .unwrap();
    timeout(Duration::from_secs(8), async {
        thread.say(Message::user("go")).await.unwrap();
        loop {
            match thread.next().await.unwrap().kind {
                EventKind::Failed { error } => {
                    assert!(error.contains("timed out"), "{error}");
                    break;
                }
                EventKind::Idle { .. } => panic!("turn did not time out"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    stop(service).await;
}
