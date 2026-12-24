#![cfg(unix)]

use std::{fs, path::Path, sync::Arc, time::Duration};

use celeste_client::{Client, EventKind, IdleReason, ServerEvent, Session, SessionOptions};
use celeste_core::{Message, Script, ScriptedModel, ToolCall};
use celeste_server::{Config, Server, config::TitleModel};
use serde_json::json;
use tokio::time::timeout;

fn write_skill(root: &Path, relative: &str, text: &str) {
    let dir = root.join(relative);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("SKILL.md"), text).unwrap();
}

async fn finish(thread: &mut Session) {
    loop {
        match thread.next_event().await.unwrap() {
            ServerEvent::Approval(approval) => {
                panic!("unexpected approval request for {}", approval.call.name)
            }
            ServerEvent::Agent(event) => match event.kind {
                EventKind::Idle {
                    reason: IdleReason::TurnComplete,
                } => return,
                EventKind::Failed { error } => panic!("{error}"),
                _ => {}
            },
            ServerEvent::Settled(_)
            | ServerEvent::Review(_)
            | ServerEvent::SessionUpdated(_)
            | ServerEvent::ThreadUpdated(_)
            | ServerEvent::Item(_) => {}
            ServerEvent::WorkerWarning(error) => panic!("unexpected subagent warning: {error}"),
        }
    }
}

#[tokio::test]
async fn skill_tool_reads_config_and_workspace_skills_and_folder_files_without_approval() {
    let config_dir = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();

    let helper = config_dir.path().join("skills/helper");
    fs::create_dir_all(helper.join("references")).unwrap();
    fs::write(
        helper.join("SKILL.md"),
        "---\nname: helper\ndescription: user helper\n---\nconfig helper body",
    )
    .unwrap();
    fs::write(helper.join("references/notes.md"), "nested config notes").unwrap();

    write_skill(
        config_dir.path(),
        "skills/shared",
        "---\nname: shared\ndescription: user shared\n---\nuser shared body",
    );
    write_skill(
        project.path(),
        ".agents/skills/agent-format",
        "---\nname: agent-format\ndescription: agent format skill\n---\nagent body",
    );
    write_skill(
        project.path(),
        ".skills/shared",
        "---\nname: shared\ndescription: workspace shared\n---\nworkspace shared body",
    );
    write_skill(
        project.path(),
        ".skills/empty",
        "---\nname: empty\ndescription: skipped\n---\n   ",
    );

    Config {
        title_model: TitleModel::Disabled,
        read_only_workspace: Some(project.path().into()),
        ..Config::default()
    }
    .save(&config_dir.path().join(Config::FILE_NAME))
    .unwrap();

    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![ToolCall::new("1", "skill", json!({"name": "shared"}))]),
        Script::calls(vec![ToolCall::new(
            "2",
            "skill",
            json!({"name": "helper", "file": "references/notes.md"}),
        )]),
        Script::calls(vec![ToolCall::new(
            "3",
            "skill",
            json!({"name": "missing"}),
        )]),
        Script::says("done"),
    ]));
    let provider = model.clone();
    let listener = Server::load_or_init_in(config_dir.path())
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::local_in(config_dir.path()).unwrap();
    let service = tokio::spawn(listener.serve());

    timeout(Duration::from_secs(8), async {
        let mut thread = client
            .create(SessionOptions::new("scripted", "main"))
            .await
            .unwrap();
        thread.say(Message::user("use the skills")).await.unwrap();
        finish(&mut thread).await;
    })
    .await
    .unwrap();
    service.abort();

    let requests = model.requests();
    assert_eq!(requests.len(), 4);
    let skill = requests[0]
        .tools
        .iter()
        .find(|tool| tool.name == "skill")
        .expect("skill tool missing from the request");
    assert!(skill.description.contains("<available_skills>"));
    let agent = skill
        .description
        .find("- agent-format: agent format skill")
        .unwrap();
    let helper = skill.description.find("- helper: user helper").unwrap();
    let shared = skill
        .description
        .find("- shared: workspace shared")
        .unwrap();
    assert!(agent < helper && helper < shared, "{}", skill.description);
    assert!(!skill.description.contains("- shared: user shared"));
    assert!(!skill.description.contains("- empty"));

    let results = |index: usize| {
        requests[index]
            .messages
            .iter()
            .flat_map(|message| message.tool_results())
            .map(|result| result.text().to_owned())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let shared = results(1);
    assert!(shared.contains("workspace shared body"), "{shared}");
    assert!(shared.contains("Location: .skills/shared"), "{shared}");
    let notes = results(2);
    assert!(notes.contains("nested config notes"), "{notes}");
    assert!(notes.contains("helper"), "{notes}");
    let missing = results(3);
    assert!(missing.contains("unknown skill"), "{missing}");
    assert!(
        missing.contains("agent-format")
            && missing.contains("helper")
            && missing.contains("shared"),
        "{missing}"
    );
}
