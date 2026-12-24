use super::*;
use celeste_agent::Command;
use celeste_core::{Message, Script, ScriptedModel, ToolCall, ToolExecutor, ToolSpec};
use serde_json::json;
use std::fs;

struct NeverApproved;

#[async_trait::async_trait]
impl ToolExecutor for NeverApproved {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "read".into(),
            description: "Read".into(),
            schema: json!({}),
        }]
    }
    async fn execute(&self, _: &ToolCall, _: &celeste_core::ToolContext) -> celeste_core::ToolResult {
        panic!("unapproved tool was executed")
    }
}

#[test]
fn preferences_are_global_and_favourites_are_independent_of_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut config = ModelConfig {
        provider: "a".into(),
        model: "same".into(),
        reasoning: None,
    };
    let initial = store.preferences().unwrap();
    assert_eq!(initial, Preferences::default());
    store
        .update_preferences(PreferenceChange::Worker(Some(config.clone())))
        .unwrap();
    store
        .update_preferences(PreferenceChange::Favourite(config.clone()))
        .unwrap();
    config.reasoning = Some(celeste_core::Reasoning::High);
    store
        .update_preferences(PreferenceChange::Favourite(config.clone()))
        .unwrap();
    store
        .update_preferences(PreferenceChange::Model(config.clone()))
        .unwrap();
    config.provider = "b".into();
    store
        .update_preferences(PreferenceChange::Favourite(config.clone()))
        .unwrap();
    drop(store);
    let store = Store::open(dir.path()).unwrap();
    let prefs = store.preferences().unwrap();
    assert_eq!(prefs.favourites.len(), 2);
    assert_eq!(prefs.favourites[0], *prefs.model.as_ref().unwrap());
    assert_eq!(prefs.worker.as_ref().unwrap().reasoning, None);
    let updated = store
        .update_preferences(PreferenceChange::Unfavourite(config))
        .unwrap();
    assert_eq!(updated.favourites.len(), 1);
    assert_eq!(prefs.worker, updated.worker);
    assert_eq!(prefs.model, updated.model);
}

#[test]
fn old_role_names_never_enable_workers() {
    let old =
        json!({"provider":"a", "model":"old", "reasoning":"high", "subagents":["self","reviewer"]});
    let options: SessionOptions = serde_json::from_value(old).unwrap();
    assert_eq!(options.model, "old");
    assert_eq!(options.reasoning, Some(celeste_core::Reasoning::High));
    assert_eq!(options.worker, None);
}
#[tokio::test]
async fn delegated_work_survives_reattach_but_not_a_fork() {
    let config = tempfile::tempdir().unwrap();
    crate::Config {
        max_workers: 1,
        title_model: crate::config::TitleModel::Disabled,
        ..Default::default()
    }
    .save(&config.path().join(crate::Config::FILE_NAME))
    .unwrap();
    fs::write(config.path().join("AGENTS.md"), "Shared instructions").unwrap();
    let dir = config.path().join("agents");
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("reviewer.ron"),
        r#"(
        name: "reviewer", description: "Review changes", prompt: "Child persona",
        model: Some((provider: "other", model: "cheap")), tools: Some(["read"]),
        enabled_by_default: true,
    )"#,
    )
    .unwrap();
    let parent = Arc::new(ScriptedModel::named(
        "expensive",
        vec![
            Script::calls(vec![ToolCall::new(
                "a",
                "spawn_worker",
                json!({"task":"Review this"}),
            )]),
            Script::says("Waiting"),
            Script::calls(vec![ToolCall::new(
                "extra",
                "spawn_worker",
                json!({"task":"Should be rejected"}),
            )]),
            Script::says("Still waiting"),
            Script::says("Final"),
        ],
    ));
    let worker = Arc::new(ScriptedModel::named(
        "cheap",
        vec![
            Script::calls(vec![ToolCall::new("a", "read", json!({"path":"x"}))]),
            Script::says("No access"),
        ],
    ));
    let p = parent.clone();
    let w = worker.clone();
    let server = Server::load_or_init_in(config.path())
        .unwrap()
        .with_executor(Arc::new(NeverApproved))
        .with_resolver(move |provider, model| match (provider, model) {
            ("main", "expensive") => Ok(p.clone()),
            ("other", "cheap") => Ok(w.clone()),
            _ => panic!("unexpected model {provider}:{model}"),
        });
    let sessions = Sessions::new(server).unwrap();
    let mut options = SessionOptions::new("main", "expensive");
    options.system = Some("Parent persona".into());
    options.reasoning = Some(celeste_core::Reasoning::High);
    options.worker = Some(ModelConfig {
        provider: "other".into(),
        model: "cheap".into(),
        reasoning: None,
    });
    let mut thread = sessions.open(None, None, Some(options.clone())).unwrap();
    assert!(thread.preview.is_empty(), "{:?}", thread.preview);
    let id = thread.snapshot.id;
    assert_eq!(thread.snapshot.options.worker, options.worker);
    thread
        .commands
        .send(ClientCommand::Agent(Command::Say {
            message: Message::user("parent task"),
        }))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut waiting = false;
        let mut approval = None;
        while approval.is_none() || !waiting {
            match &*thread.events.recv().await.unwrap() {
                ServerEvent::Approval(request) => {
                    assert!(request.subagent.as_deref().unwrap().ends_with("(worker)"));
                    approval = Some(request.id);
                }
                ServerEvent::Agent(event) => match event.kind {
                    EventKind::SubagentActivity {
                        running: 1,
                        waiting: true,
                        ..
                    } => waiting = true,
                    EventKind::TurnFinished { .. } => panic!("early finish"),
                    _ => (),
                },
                _ => (),
            }
        }
        drop(thread);
        let mut live = sessions.open(Some(id), None, None).unwrap();
        assert!(live.active);
        assert_eq!(live.pending.len(), 1);
        assert!(live.preview.iter().any(|e| matches!(
            e,
            ServerEvent::Agent(Event {
                kind: EventKind::SubagentActivity {
                    running: 1,
                    waiting: true,
                    instances,
                },
                ..
            }) if instances.len() == 1 && instances[0].task == "Review this"
        )));
        let fork = sessions.fork_thread(id).unwrap();
        let copy = sessions.open(Some(fork.id), None, None).unwrap();
        assert!(!copy.active && copy.preview.is_empty() && copy.pending.is_empty());
        assert_eq!(fork.options.worker, live.snapshot.options.worker);
        // Steer the parent out of its wait while the original child still
        // needs approval. It must not be able to allocate a second slot.
        live.commands
            .send(ClientCommand::Agent(Command::Interject {
                message: Message::user("Try another reviewer"),
            }))
            .unwrap();
        let mut rejected = false;
        loop {
            if let ServerEvent::Agent(event) = &*live.events.recv().await.unwrap() {
                match &event.kind {
                    EventKind::ToolFinished(result) if result.id == "extra" => {
                        assert!(result.is_error() && result.text().contains("concurrency limit"));
                        rejected = true;
                    }
                    EventKind::SubagentActivity { waiting: true, .. } if rejected => break,
                    EventKind::TurnFinished { .. } => panic!("parent finished during approval"),
                    _ => (),
                }
            }
        }
        live.commands
            .send(ClientCommand::Decide {
                id: approval.unwrap(),
                allow: false,
            })
            .unwrap();
        loop {
            if let ServerEvent::Agent(Event {
                kind: EventKind::TurnFinished { outcome, .. },
                ..
            }) = &*live.events.recv().await.unwrap()
            {
                assert_eq!(*outcome, TurnOutcome::Completed);
                break;
            }
        }
    })
    .await
    .unwrap();
    let saved = sessions.store.load(id).unwrap().messages();
    assert_eq!(saved.iter().filter(|m| m.subagent_report).count(), 1);
    assert!(saved.last().unwrap().text().contains("Final"));
    assert_eq!(
        sessions.store.thread(id).unwrap().title,
        "parent task · Try another reviewer"
    );
    let requests = worker.requests();
    assert_eq!(requests[0].messages.len(), 1);
    let system = requests[0].system.as_ref().unwrap();
    assert!(
        system.contains("You are a worker")
            && system.contains("ask_parent")
            && system.contains("Shared instructions")
            && system.contains("scripted/cheap")
    );
    assert!(!system.contains("Parent persona"));
    assert!(
        parent
            .requests()
            .last()
            .unwrap()
            .messages
            .last()
            .unwrap()
            .text()
            .contains("No access")
    );
    assert_eq!(requests[0].reasoning, None);
    assert!(requests[0].tools.iter().any(|t| t.name == "ask_parent"));
    assert!(!requests[0].tools.iter().any(|t| t.name == "spawn_worker"));
    let advertised = parent.requests();
    let schema = &advertised[0]
        .tools
        .iter()
        .find(|t| t.name == "spawn_worker")
        .unwrap()
        .schema;
    assert_eq!(schema["required"], json!(["task"]));
    assert!(schema["properties"].get("agent").is_none());
    options.worker = None;
    let disabled = sessions.open(None, None, Some(options)).unwrap();
    assert!(disabled.snapshot.options.worker.is_none());
    assert!(dir.join("reviewer.ron").is_file());
}
