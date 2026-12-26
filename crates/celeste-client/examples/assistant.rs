//! Run with `cargo run -p celeste-client --example assistant` against a running
//! Celeste daemon. Uses the default Fireworks model (billable), no audio or files.
use async_trait::async_trait;
use celeste_client::{AssistantEvent, Client};
use celeste_core::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::io::{self, Write};

struct Selection;

#[async_trait]
impl Tool for Selection {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "get_selection".into(),
            description: "Read the selected code in the active editor.".into(),
            schema: json!({"type":"object", "properties":{}, "additionalProperties":false}),
        }
    }

    async fn execute(&self, args: &Value, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        // A real editor would check authorization here before sharing any text.
        if args != &json!({}) {
            return Err(ToolError::invalid("expected no arguments"));
        }
        Ok(ToolOutput::text(
            "fn first(items: &[u32]) -> Option<u32> { items.first().copied() }",
        ))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut assistant = Client::local()?
        .assistant()
        .instructions("Use get_selection to inspect selected code. Answer briefly.")
        .tool(Selection)
        .connect()
        .await?;

    // The editor can issue commands independently of the transcript panel.
    let editor = assistant.handle();
    editor.set_context("language", "Rust").await?;
    for question in ["What does my selection do?", "What if the input is empty?"] {
        println!("You: {question}");
        editor.say(question).await?;
        while let Some(event) = assistant.next().await? {
            match event {
                AssistantEvent::ToolStarted { name, .. } => eprintln!("[client: {name}]"),
                AssistantEvent::TextDelta(text) => {
                    print!("{text}");
                    io::stdout().flush()?;
                }
                AssistantEvent::Done { .. } => {
                    println!();
                    break;
                }
                AssistantEvent::Error(message) => return Err(message.into()),
                AssistantEvent::Lagged(n) => {
                    return Err(format!("transcript missed {n} events").into());
                }
                _ => {}
            }
        }
    }
    assistant.close().await;
    Ok(())
}
