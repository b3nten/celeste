use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use celeste_client::{
    Client, Command, EventKind, IdleReason, ReviewDecision, ReviewEvent, ServerEvent,
    SessionOptions, SettingsChange,
};
use celeste_core::{Message, ResponseFormat, Script, ScriptedModel, ToolCall};
use celeste_server::{Config, Server, config::NamedModel};
use serde_json::json;
use tokio::{task::JoinHandle, time::timeout};

async fn serve(
    config_dir: &Path,
    review_model: Option<NamedModel>,
    main: Arc<ScriptedModel>,
    reviewer: Option<Arc<ScriptedModel>>,
) -> (Client, JoinHandle<()>, Arc<Mutex<Vec<(String, String)>>>) {
    let mut config = Config::load_or_init(config_dir).unwrap();
    config.title_model = celeste_server::config::TitleModel::Disabled;
    config.review_model = review_model;
    config.save(&config_dir.join(Config::FILE_NAME)).unwrap();
    let main: Arc<dyn celeste_core::Model> = main;
    let reviewer: Option<Arc<dyn celeste_core::Model>> =
        reviewer.map(|reviewer| reviewer as Arc<dyn celeste_core::Model>);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let listener = Server::load_or_init_in(config_dir)
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .with_resolver(move |provider, name| {
            recorded
                .lock()
                .unwrap()
                .push((provider.to_owned(), name.to_owned()));
            if let Some(reviewer) = &reviewer
                && (provider, name) == ("review", "guard")
            {
                return Ok(reviewer.clone());
            }
            Ok(main.clone())
        })
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let task = tokio::spawn(async move { listener.serve().await.unwrap() });
    (client, task, calls)
}

async fn stop(task: JoinHandle<()>) {
    task.abort();
    let _ = task.await;
}

#[tokio::test]
async fn web_tools_are_chosen_at_session_creation_not_thread_open_or_model_selection() {
    let dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::says("ok"),
        Script::says("ok"),
    ]));
    let (client, service, _) = serve(dir.path(), None, model.clone(), None).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let first = client.create_session(workspace.id, "Before").await.unwrap();
    stop(service).await;

    // Only exercise discovery: no API or system keychain access.
    rusqlite::Connection::open(dir.path().join("storage/celeste.sqlite3"))
        .unwrap()
        .execute(
            "INSERT INTO providers (id, registration) VALUES ('deepseek', ?1)",
            [r#"{"info":{"id":"deepseek","models":["deepseek-flash"]},"account":"fixture"}"#],
        )
        .unwrap();
    let (client, service, _) = serve(dir.path(), None, model.clone(), None).await;
    let second = client.create_session(workspace.id, "After").await.unwrap();
    for (session, provider) in [(first.id, "deepseek"), (second.id, "other")] {
        let mut thread = client
            .create_thread(session, SessionOptions::new(provider, "test"))
            .await
            .unwrap();
        thread.say(Message::user("hello")).await.unwrap();
        timeout(Duration::from_secs(8), async {
            while !matches!(thread.next().await.unwrap().kind, EventKind::Idle { .. }) {}
        })
        .await
        .unwrap();
    }
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    for (request, deepseek) in requests.iter().zip([false, true]) {
        let fetch = request
            .tools
            .iter()
            .find(|s| s.name == "web_fetch")
            .unwrap();
        assert_eq!(fetch.description.contains("DeepSeek"), deepseek);
        assert_eq!(
            request.tools.iter().any(|s| s.name == "web_search"),
            deepseek
        );
    }
    stop(service).await;
}

fn called(calls: &Mutex<Vec<(String, String)>>, provider: &str, model: &str) -> usize {
    calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, m)| p == provider && m == model)
        .count()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn reviewer_uses_thread_model_and_context_without_touching_history() {
    let config_dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = outside_dir.path().canonicalize().unwrap().join("note");
    let main = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![ToolCall::new(
            "t1",
            "write",
            json!({"path": outside, "content": "reviewed"}),
        )]),
        Script::says(r#"{"decision":"allow","reason":"requested by user"}"#),
        Script::says("Done"),
    ]));
    let main_handle = main.clone();
    let (client, service, calls) = serve(config_dir.path(), None, main, None).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let session = client.create_session(workspace.id, "Review").await.unwrap();
    let mut thread = client
        .create_thread(session.id, SessionOptions::new("test", "thread"))
        .await
        .unwrap();
    client.set_auto_approve(session.id, true).await.unwrap();
    thread
        .say(Message::user("save this outside note"))
        .await
        .unwrap();
    let mut started = false;
    let mut allowed = false;
    let mut approval = false;
    timeout(Duration::from_secs(8), async {
        loop {
            match thread.next_event().await.unwrap() {
                ServerEvent::Review(ReviewEvent::Started {
                    tool, gate_reason, ..
                }) => {
                    assert_eq!(tool, "write");
                    assert!(gate_reason.contains("outside"));
                    started = true;
                }
                ServerEvent::Review(ReviewEvent::Finished {
                    decision, reason, ..
                }) => {
                    assert_eq!(decision, ReviewDecision::Allow);
                    assert_eq!(reason, "requested by user");
                    allowed = true;
                }
                ServerEvent::Approval(_) => approval = true,
                ServerEvent::Agent(event) => match event.kind {
                    EventKind::Idle {
                        reason: IdleReason::TurnComplete,
                    } => break,
                    EventKind::Failed { error } => panic!("{error}"),
                    _ => {}
                },
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert!(started && allowed && !approval);
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "reviewed");
    assert_eq!(called(&calls, "test", "thread"), 2);

    let requests = main_handle.requests();
    assert_eq!(requests.len(), 3);
    assert!(!requests[0].tools.is_empty());
    let review = &requests[1];
    assert!(review.tools.is_empty());
    assert!(matches!(
        review.response_format,
        Some(ResponseFormat::Schema { .. })
    ));
    let system = review.system.as_deref().unwrap();
    assert!(system.contains("unsandboxed: true"), "{system}");
    assert!(system.contains("no network access"), "{system}");
    assert!(system.contains("home directory"), "{system}");
    assert_eq!(review.messages.len(), 1);
    let payload = review.messages[0].text();
    assert!(payload.contains("save this outside note"), "{payload}");
    assert!(
        payload.contains(&outside.display().to_string()),
        "{payload}"
    );
    assert!(payload.contains("path outside the workspace"), "{payload}");
    assert!(payload.contains("\"name\": \"write\""), "{payload}");

    let history = client.attach(thread.id()).await.unwrap();
    let history = history.snapshot().messages();
    assert_eq!(history.len(), 4);
    assert!(
        history
            .iter()
            .all(|message| !message.text().contains("requested by user"))
    );
    stop(service).await;
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn reviewer_follows_thread_model_switches_and_can_deny() {
    let config_dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = outside_dir.path().canonicalize().unwrap().join("note");
    let main = Arc::new(ScriptedModel::new(vec![
        Script::says("Ready"),
        Script::calls(vec![ToolCall::new(
            "t1",
            "write",
            json!({"path": outside, "content": "blocked"}),
        )]),
        Script::says(r#"{"decision":"deny","reason":"not permitted"}"#),
        Script::says("Stopped"),
    ]));
    let main_handle = main.clone();
    let (client, service, calls) = serve(config_dir.path(), None, main, None).await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let session = client.create_session(workspace.id, "Review").await.unwrap();
    let mut thread = client
        .create_thread(session.id, SessionOptions::new("test", "first"))
        .await
        .unwrap();
    client.set_auto_approve(session.id, true).await.unwrap();
    thread.say(Message::user("ready")).await.unwrap();
    timeout(Duration::from_secs(8), async {
        loop {
            if let ServerEvent::Agent(event) = thread.next_event().await.unwrap()
                && matches!(
                    event.kind,
                    EventKind::Idle {
                        reason: IdleReason::TurnComplete
                    }
                )
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    thread
        .send(Command::Configure {
            settings: SettingsChange::model("other:second"),
        })
        .await
        .unwrap();
    timeout(Duration::from_secs(8), async {
        loop {
            if let ServerEvent::Agent(event) = thread.next_event().await.unwrap()
                && matches!(event.kind, EventKind::Configured { .. })
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    thread.say(Message::user("write outside")).await.unwrap();
    let mut denied = false;
    let mut review_denied = false;
    let mut approval = false;
    timeout(Duration::from_secs(8), async {
        loop {
            match thread.next_event().await.unwrap() {
                ServerEvent::Review(ReviewEvent::Finished {
                    decision, reason, ..
                }) => {
                    assert_eq!(decision, ReviewDecision::Deny);
                    assert_eq!(reason, "not permitted");
                    review_denied = true;
                }
                ServerEvent::Approval(_) => approval = true,
                ServerEvent::Agent(event) => match event.kind {
                    EventKind::ToolFinished(result) => {
                        denied = result.is_denied();
                        assert!(result.text().contains("not permitted"));
                    }
                    EventKind::Idle {
                        reason: IdleReason::TurnComplete,
                    } => break,
                    EventKind::Failed { error } => panic!("{error}"),
                    _ => {}
                },
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert!(denied && review_denied && !approval);
    assert!(!outside.exists());
    assert!(called(&calls, "test", "first") >= 1);
    assert!(called(&calls, "other", "second") >= 2);
    let requests = main_handle.requests();
    assert_eq!(requests.len(), 4);
    assert!(requests[2].tools.is_empty());
    stop(service).await;
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn explicit_reviewer_model_can_ask_and_show_its_reason() {
    let config_dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let outside = outside_dir.path().canonicalize().unwrap().join("note");
    let main = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![ToolCall::new(
            "t1",
            "write",
            json!({"path": outside, "content": "accepted"}),
        )]),
        Script::says("Done"),
    ]));
    let reviewer = Arc::new(ScriptedModel::new(vec![Script::says(
        r#"{"decision":"ask","reason":"outside write needs consent"}"#,
    )]));
    let reviewer_handle = reviewer.clone();
    let (client, service, calls) = serve(
        config_dir.path(),
        Some(NamedModel {
            provider: "review".into(),
            model: "guard".into(),
        }),
        main,
        Some(reviewer),
    )
    .await;
    let workspace = client.create_workspace(project.path()).await.unwrap();
    let session = client.create_session(workspace.id, "Review").await.unwrap();
    let mut thread = client
        .create_thread(session.id, SessionOptions::new("test", "main"))
        .await
        .unwrap();
    client.set_auto_approve(session.id, true).await.unwrap();
    thread
        .say(Message::user("write the outside note"))
        .await
        .unwrap();
    let mut asked = false;
    timeout(Duration::from_secs(8), async {
        loop {
            if let ServerEvent::Approval(approval) = thread.next_event().await.unwrap() {
                assert_eq!(approval.call.name, "write");
                assert_eq!(
                    approval.reason.as_deref(),
                    Some("outside write needs consent")
                );
                asked = true;
                thread.decide(approval.id, true).await.unwrap();
                break;
            }
        }
    })
    .await
    .unwrap();
    assert!(asked);
    timeout(Duration::from_secs(8), async {
        loop {
            match thread.next_event().await.unwrap() {
                ServerEvent::Agent(event) => match event.kind {
                    EventKind::Idle {
                        reason: IdleReason::TurnComplete,
                    } => break,
                    EventKind::Failed { error } => panic!("{error}"),
                    _ => {}
                },
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&outside).unwrap(), "accepted");
    assert!(called(&calls, "review", "guard") >= 1);
    let review = &reviewer_handle.requests()[0];
    assert!(review.tools.is_empty());
    let payload = review.messages[0].text();
    assert!(payload.contains("write the outside note"), "{payload}");
    assert!(
        payload.contains(&outside.display().to_string()),
        "{payload}"
    );
    stop(service).await;
}
