//! What the model is told about itself, end to end.

use std::{sync::Arc, time::Duration};

use celeste_agent::{Command, SettingsChange};
use celeste_client::{Client, EventKind, IdleReason, Session, SessionOptions};
use celeste_core::{Message, Script, ScriptedModel};
use celeste_server::{Config, Server, config::TitleModel};
use tokio::time::timeout;

async fn turn(thread: &mut Session, prompt: &str) {
    thread.say(Message::user(prompt)).await.unwrap();
    loop {
        match thread.next().await.unwrap().kind {
            EventKind::Idle {
                reason: IdleReason::TurnComplete,
            } => return,
            EventKind::Failed { error } => panic!("{error}"),
            _ => {}
        }
    }
}

async fn configure(thread: &mut Session, settings: SettingsChange) {
    thread.send(Command::Configure { settings }).await.unwrap();
    loop {
        match thread.next().await.unwrap().kind {
            EventKind::Configured { .. } => return,
            EventKind::ConfigureFailed { reason } => panic!("{reason}"),
            _ => {}
        }
    }
}

/// What the last message of a request says, which is where a context block
/// lands. `None` when the request ended on what the user said.
fn trailing_block(request: &celeste_core::CompletionRequest) -> Option<String> {
    let text = request.messages.last()?.text();
    text.starts_with("<environment>").then_some(text)
}

#[tokio::test]
async fn the_system_prompt_is_the_persona_then_the_state_of_the_session() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("prompt.md"), "Be terse.\n").unwrap();
    let model = Arc::new(ScriptedModel::named("main", vec![Script::says("ok")]));
    let provider = model.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let session = client.create_session(1, "New").await.unwrap();
        let mut thread = client
            .create_thread(session.id, SessionOptions::new("mock", "main"))
            .await
            .unwrap();
        turn(&mut thread, "hello").await;
        let system = model.requests()[0].system.clone().unwrap();
        assert!(
            system.starts_with("Be terse.\n\n<environment>\n"),
            "{system}"
        );
        // The identity is the one the driver reports, so the first turn does
        // not announce a change the system prompt already covers.
        assert!(system.contains("Model: scripted/main"), "{system}");
        assert!(system.contains("Current time: "), "{system}");
        // Nothing has moved since the thread opened, so the turn carries no
        // block of its own. A minute boundary crossed meanwhile is the one
        // thing that may still have produced one, and it may say only that.
        if let Some(block) = trailing_block(&model.requests()[0]) {
            assert!(block.contains("Current time: "), "{block}");
            assert!(!block.contains("Model: "), "{block}");
        }
        // The transcript keeps only what was said.
        let history = client
            .attach(thread.id())
            .await
            .unwrap()
            .snapshot()
            .messages();
        assert_eq!(history[0].text(), "hello");
    })
    .await
    .unwrap();
    service.abort();
}

#[tokio::test]
async fn a_thread_without_prompt_md_uses_the_built_in_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let model = Arc::new(ScriptedModel::named("main", vec![Script::says("ok")]));
    let provider = model.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let session = client.create_session(1, "New").await.unwrap();
        let mut thread = client
            .create_thread(session.id, SessionOptions::new("mock", "main"))
            .await
            .unwrap();
        turn(&mut thread, "hello").await;
        let system = model.requests()[0].system.clone().unwrap();
        assert!(
            system.starts_with(celeste_server::prompt::CHAT),
            "unexpected system prompt: {system}"
        );
        assert!(system.contains("<environment>\n"), "{system}");
    })
    .await
    .unwrap();
    service.abort();
}

#[tokio::test]
async fn a_client_system_prompt_replaces_the_persona_but_not_the_block() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("prompt.md"), "Be terse.\n").unwrap();
    let model = Arc::new(ScriptedModel::named("main", vec![Script::says("ok")]));
    let provider = model.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let session = client.create_session(1, "New").await.unwrap();
        let mut options = SessionOptions::new("mock", "main");
        options.system = Some("Say only what was asked.".into());
        let mut thread = client.create_thread(session.id, options).await.unwrap();
        turn(&mut thread, "hello").await;
        let system = model.requests()[0].system.clone().unwrap();
        assert!(
            system.starts_with("Say only what was asked.\n\n<environment>\n"),
            "{system}"
        );
        assert!(!system.contains("Be terse."), "{system}");
    })
    .await
    .unwrap();
    service.abort();
}

#[tokio::test]
async fn a_new_model_is_announced_on_the_next_turn_and_never_stored() {
    let dir = tempfile::tempdir().unwrap();
    let main = Arc::new(ScriptedModel::named("main", vec![Script::says("ok")]));
    let other = Arc::new(ScriptedModel::named("other", vec![Script::says("moved")]));
    let (first, second) = (main.clone(), other.clone());
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, model| {
            Ok(if model == "other" {
                second.clone()
            } else {
                first.clone()
            })
        })
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let session = client.create_session(1, "New").await.unwrap();
        let mut thread = client
            .create_thread(session.id, SessionOptions::new("mock", "main"))
            .await
            .unwrap();
        turn(&mut thread, "hello").await;

        configure(&mut thread, SettingsChange::model("mock:other")).await;
        turn(&mut thread, "and now?").await;

        let block = trailing_block(&other.requests()[0]).expect("no block after the model changed");
        assert!(block.contains("Model: scripted/other"), "{block}");
        assert!(block.ends_with("</environment>"), "{block}");

        // The block was sent, not said: the stored history is just the chat.
        let history = client
            .attach(thread.id())
            .await
            .unwrap()
            .snapshot()
            .messages();
        assert!(
            history
                .iter()
                .all(|message| !message.text().contains("<environment>")),
            "the block reached the transcript"
        );
    })
    .await
    .unwrap();
    service.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn persona_md_is_appended_after_the_prompt_and_before_instructions() {
    let config_dir = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(config_dir.path().join("prompt.md"), "Be terse.\n").unwrap();
    std::fs::write(config_dir.path().join("persona.md"), "Be warm.\n").unwrap();
    std::fs::write(config_dir.path().join("AGENTS.md"), "global guidance\n").unwrap();
    Config {
        title_model: TitleModel::Disabled,
        read_only_workspace: Some(workspace_dir.path().into()),
        ..Config::default()
    }
    .save(&config_dir.path().join(Config::FILE_NAME))
    .unwrap();
    let model = Arc::new(ScriptedModel::named("main", vec![Script::says("ok")]));
    let provider = model.clone();
    let listener = Server::load_or_init_in(config_dir.path())
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let mut thread = client
            .create(SessionOptions::new("mock", "main"))
            .await
            .unwrap();
        turn(&mut thread, "hello").await;
        let system = model.requests()[0].system.clone().unwrap();
        let global_block = format!(
            "<user_instructions path=\"{}\">\nglobal guidance\n</user_instructions>",
            config_dir.path().join("AGENTS.md").display()
        );
        assert!(
            system.starts_with(&format!(
                "Be terse.\n\nBe warm.\n\n{global_block}\n\n<environment>\n"
            )),
            "{system}"
        );
    })
    .await
    .unwrap();
    service.abort();
}

#[tokio::test]
async fn a_client_system_prompt_still_gets_persona_md() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("persona.md"), "Be warm.\n").unwrap();
    Config {
        title_model: TitleModel::Disabled,
        ..Config::default()
    }
    .save(&dir.path().join(Config::FILE_NAME))
    .unwrap();
    let model = Arc::new(ScriptedModel::named("main", vec![Script::says("ok")]));
    let provider = model.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let session = client.create_session(1, "New").await.unwrap();
        let mut options = SessionOptions::new("mock", "main");
        options.system = Some("Say only what was asked.".into());
        let mut thread = client.create_thread(session.id, options).await.unwrap();
        turn(&mut thread, "hello").await;
        let system = model.requests()[0].system.clone().unwrap();
        assert!(
            system.starts_with("Say only what was asked.\n\nBe warm.\n\n<environment>\n"),
            "{system}"
        );
    })
    .await
    .unwrap();
    service.abort();
}

#[cfg(unix)]
#[tokio::test]
async fn agents_md_instructions_follow_the_persona_and_stay_stable_across_turns() {
    let config_dir = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    std::fs::write(config_dir.path().join("prompt.md"), "Be terse.\n").unwrap();
    std::fs::write(config_dir.path().join("AGENTS.md"), "global guidance\n").unwrap();
    std::fs::write(
        workspace_dir.path().join("AGENTS.md"),
        "workspace guidance\n",
    )
    .unwrap();
    Config {
        title_model: TitleModel::Disabled,
        read_only_workspace: Some(workspace_dir.path().into()),
        ..Config::default()
    }
    .save(&config_dir.path().join(Config::FILE_NAME))
    .unwrap();
    let model = Arc::new(ScriptedModel::named(
        "main",
        vec![Script::says("ok"), Script::says("again")],
    ));
    let provider = model.clone();
    let listener = Server::load_or_init_in(config_dir.path())
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::new(listener.endpoint().clone());
    let service = tokio::spawn(listener.serve());
    timeout(Duration::from_secs(5), async {
        let mut thread = client
            .create(SessionOptions::new("mock", "main"))
            .await
            .unwrap();
        turn(&mut thread, "hello").await;
        turn(&mut thread, "again").await;

        let requests = model.requests();
        let system = requests[0].system.clone().unwrap();
        let global_block = format!(
            "<user_instructions path=\"{}\">\nglobal guidance\n</user_instructions>",
            config_dir.path().join("AGENTS.md").display()
        );
        let project_block = format!(
            "<project_instructions path=\"{}\">\nworkspace guidance\n</project_instructions>",
            workspace_dir
                .path()
                .canonicalize()
                .unwrap()
                .join("AGENTS.md")
                .display()
        );
        assert!(
            system.starts_with(&format!(
                "Be terse.\n\n{global_block}\n\n{project_block}\n\n<environment>\n"
            )),
            "{system}"
        );
        assert!(system.ends_with("</environment>"), "{system}");
        assert_eq!(requests[1].system.as_deref(), Some(system.as_str()));

        let history = client
            .attach(thread.id())
            .await
            .unwrap()
            .snapshot()
            .messages();
        assert!(history.iter().all(|message| {
            !message.text().contains("global guidance")
                && !message.text().contains("workspace guidance")
        }));
    })
    .await
    .unwrap();
    service.abort();
}
