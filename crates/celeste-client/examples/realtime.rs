//! Run against a local Celeste server. Uses the configured Fireworks provider;
//! model requests are billable. The selection is synthetic, not read from disk.
use celeste_client::{Client, RealtimeOptions, VoiceEvent};
use celeste_core::ToolSpec;
use celeste_protocol::voice::Event;
use serde_json::json;
use std::io::{self, Write};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = RealtimeOptions {
        instructions: Some("You are an editor assistant. Use get_selection to inspect the user's selection. Be brief.".into()),
        tools: vec![ToolSpec {
            name: "get_selection".into(),
            description: "Read the selected text in the active editor.".into(),
            schema: json!({"type":"object", "properties":{}, "additionalProperties":false}),
        }],
        ..Default::default()
    };
    let (mut tx, mut rx) = Client::local()?.realtime(options).await?.split();
    for question in [
        "What does my selection do?",
        "What happens if the input is empty?",
    ] {
        println!("You: {question}");
        tx.say(question).await?;
        loop {
            let VoiceEvent::Control(event) = rx.next().await? else {
                continue;
            };
            match event {
                Event::ToolCall { request, call } => {
                    // The app, not the server, decides which local actions are safe.
                    let result = if call.name == "get_selection" && call.arguments == json!({}) {
                        eprintln!("[client: get_selection]");
                        Ok(
                            "fn first(items: &[u32]) -> Option<u32> { items.first().copied() }"
                                .into(),
                        )
                    } else {
                        Err("Unsupported tool or arguments".into())
                    };
                    tx.respond(request, result).await?;
                }
                Event::Text { text, .. } => {
                    print!("{text}");
                    io::stdout().flush()?;
                }
                Event::Done { .. } => {
                    println!();
                    break;
                }
                Event::Error { message } => return Err(message.into()),
                _ => {}
            }
        }
    }
    Ok(())
}
