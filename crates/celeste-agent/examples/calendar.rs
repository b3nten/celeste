use std::sync::Arc;

use async_trait::async_trait;
use celeste_agent::Agent;
use celeste_core::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec, Toolbox};
use celeste_providers::{ProviderId, ProviderModel};
use serde_json::{Value, json};

struct Calendar {
    events: Vec<String>,
}

#[async_trait]
impl Tool for Calendar {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_events".into(),
            description: "List today's events in chronological order".into(),
            schema: json!({"type": "object", "properties": {}, "additionalProperties": false}),
        }
    }

    async fn execute(&self, _: &Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(self.events.join("\n")))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let model = ProviderModel::new(ProviderId::DeepSeek.config(), "deepseek-chat")?;
    let mut tools = Toolbox::new();
    tools.insert(Box::new(Calendar {
        events: vec!["10:00 Design review".into(), "12:30 Lunch with Sam".into()],
    }))?;
    let agent = Agent::builder(Arc::new(model))
        .system("Use the calendar to answer schedule questions.")
        .tools(Arc::new(tools))
        .build();
    println!(
        "{}",
        agent.run("What is on my calendar today?").await?.text()
    );
    Ok(())
}
