use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use celeste_agent::Agent;
use celeste_client::{Client, EventKind, IdleReason, SessionOptions};
use celeste_core::{
    Message, Script, ScriptedModel, Tool, ToolCall, ToolContext, ToolError, ToolOutput, ToolSpec,
    Toolbox,
};
use celeste_server::{Config, Server};
use serde_json::{Value, json};

struct Calendar(String);

#[async_trait]
impl Tool for Calendar {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "next_event".into(),
            description: "Return the next calendar entry".into(),
            schema: json!({"type": "object", "properties": {}}),
        }
    }

    async fn execute(&self, _: &Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(self.0.clone()))
    }
}

#[tokio::test]
async fn local_tools_and_managed_tools_stay_on_their_respective_hosts() {
    let dir = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let project = root.path().to_owned();
    std::fs::write(project.join("notes"), "meeting minutes").unwrap();
    Config {
        read_only_workspace: Some(project),
        title_model: celeste_server::config::TitleModel::Disabled,
        ..Config::default()
    }
    .save(&dir.path().join(Config::FILE_NAME))
    .unwrap();
    let model = Arc::new(ScriptedModel::new(vec![
        Script::calls(vec![ToolCall::new("1", "next_event", json!({}))]),
        Script::says("Lunch"),
        Script::calls(vec![ToolCall::new("2", "read", json!({"path":"notes"}))]),
        Script::says("Minutes"),
    ]));
    let provider = model.clone();
    let listener = Server::load_or_init_in(dir.path())
        .unwrap()
        .with_configured_workspace()
        .unwrap()
        .with_resolver(move |_, _| Ok(provider.clone()))
        .bind()
        .await
        .unwrap();
    let client = Client::local_in(dir.path()).unwrap();
    let server = tokio::spawn(listener.serve());
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut tools = Toolbox::new();
        tools
            .insert(Box::new(Calendar("Lunch at noon".into())))
            .unwrap();
        let local = Agent::builder(Arc::new(client.model("test", "calendar")))
            .tools(Arc::new(tools))
            .build();
        assert_eq!(local.run("What's next?").await.unwrap().text(), "Lunch");
        assert!(client.list().await.unwrap().is_empty());
        let mut session = client
            .create(SessionOptions::new("test", "coding"))
            .await
            .unwrap();
        session.say(Message::user("Read the notes")).await.unwrap();
        loop {
            match session.next().await.unwrap().kind {
                EventKind::Idle {
                    reason: IdleReason::TurnComplete,
                } => break,
                EventKind::Failed { error } => panic!("{error}"),
                _ => {}
            }
        }
        let requests = model.requests();
        assert_eq!(requests[0].tools[0].name, "next_event");
        assert_eq!(
            requests[1].messages[2]
                .tool_results()
                .next()
                .unwrap()
                .text(),
            "Lunch at noon"
        );
        assert_eq!(requests[2].tools[0].name, "read");
        let snapshot = client.attach(session.id()).await.unwrap();
        let history = snapshot.snapshot().messages();
        celeste_core::check(&history).unwrap();
        assert!(
            history[2]
                .tool_results()
                .next()
                .unwrap()
                .text()
                .contains("meeting minutes")
        );
        assert_eq!(history[3].text(), "Minutes");
    })
    .await
    .unwrap();
    server.abort();
}
