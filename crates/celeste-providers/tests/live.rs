//! Tests that talk to a real provider.
//!
//! They are `#[ignore]`d because they need a network and a key, and they skip
//! themselves when `DEEPSEEK_API_KEY` is not set, so `cargo test -- --ignored`
//! is safe on a machine that has neither:
//!
//! ```text
//! DEEPSEEK_API_KEY=... cargo test -p celeste-providers --test live -- --ignored
//! ```
//!
//! What they are for: the adapter is the one place where our types meet another
//! library's, and the parts that can only be wrong there are the ones no fake
//! model can catch — how a tool call really arrives, whether the stop reason
//! and the usage really come back at the end.

use celeste_core::{CompletionRequest, Model, Reasoning, ResponseFormat, StopReason, ToolSpec};
use celeste_providers::{ProviderId, ProviderModel};

fn model() -> Option<ProviderModel> {
    if std::env::var("DEEPSEEK_API_KEY").is_err() {
        eprintln!("skipped: DEEPSEEK_API_KEY is not set");
        return None;
    }
    let provider = ProviderId::DeepSeek
        .config()
        .with_key_from_env("DEEPSEEK_API_KEY");
    Some(ProviderModel::new(provider, "deepseek-flash").expect("the model should build"))
}

fn read_tool() -> ToolSpec {
    ToolSpec {
        name: "read".to_string(),
        description: "Read a text file from the workspace and return its contents.".to_string(),
        schema: serde_json::json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path of the file to read."
                }
            },
            "required": ["path"],
            "additionalProperties": false
        }),
    }
}

#[tokio::test]
#[ignore = "needs a network and DEEPSEEK_API_KEY"]
async fn a_reply_arrives_with_its_stop_reason_and_its_usage() {
    let Some(model) = model() else { return };
    let answer = model
        .complete(&CompletionRequest::user(
            "Reply with exactly the word: pong",
        ))
        .await
        .expect("the provider should answer");

    assert!(answer.text().to_lowercase().contains("pong"), "{answer:?}");
    assert_eq!(answer.stop, Some(StopReason::EndTurn), "{answer:?}");
    let usage = answer.usage.expect("usage should be reported");
    assert!(usage.input_tokens > 0, "{usage:?}");
    assert!(usage.output_tokens > 0, "{usage:?}");
    assert!(!answer.is_tool_use());
}

#[tokio::test]
#[ignore = "needs a network and DEEPSEEK_API_KEY"]
async fn a_reasoning_setting_is_accepted_and_the_thinking_comes_back() {
    if std::env::var("DEEPSEEK_API_KEY").is_err() {
        eprintln!("skipped: DEEPSEEK_API_KEY is not set");
        return;
    }
    let provider = ProviderId::DeepSeek
        .config()
        .with_key_from_env("DEEPSEEK_API_KEY");
    let model = ProviderModel::new(provider, "deepseek-reasoner").expect("the model should build");
    let answer = model
        .complete(
            &CompletionRequest::user("How many r's are in the word strawberry? Just the number.")
                .with_reasoning(Reasoning::High),
        )
        .await
        .expect("the provider should accept the reasoning setting");

    assert!(answer.text().contains('3'), "{answer:?}");
    // The thinking is kept as its own part, not mixed into the answer, and the
    // provider says how much of it there was.
    assert!(answer.reasoning().is_some(), "{answer:?}");
    let usage = answer.usage.expect("usage should be reported");
    assert!(usage.reasoning_tokens.unwrap_or(0) > 0, "{usage:?}");
}

#[tokio::test]
#[ignore = "needs a network and DEEPSEEK_API_KEY"]
async fn a_tool_call_arrives_whole_with_its_arguments() {
    let Some(model) = model() else { return };
    let answer = model
        .complete(
            &CompletionRequest::user("Read the file notes.txt with the read tool.")
                .with_tools(vec![read_tool()]),
        )
        .await
        .expect("the provider should answer");

    assert_eq!(answer.stop, Some(StopReason::ToolUse), "{answer:?}");
    let call = answer.tool_calls().next().expect("a call should be made");
    assert!(!call.id.is_empty());
    assert_eq!(call.name, "read");
    // The arguments must have arrived as JSON the toolbox can validate, not as
    // a string it has to parse.
    assert!(
        call.arguments.is_object(),
        "arguments arrived as {:?}",
        call.arguments
    );
}

#[tokio::test]
#[ignore = "needs a network and DEEPSEEK_API_KEY"]
async fn a_json_response_format_comes_back_as_json() {
    let Some(model) = model() else { return };
    let answer = model
        .complete(
            &CompletionRequest::user(
                "Name two colours. Answer in JSON as {\"colours\": [\"...\", \"...\"]}.",
            )
            .with_response_format(ResponseFormat::Json),
        )
        .await
        .expect("the provider should accept a JSON format");

    let value: serde_json::Value =
        serde_json::from_str(answer.text().trim()).expect("the answer should be JSON");
    let colours = value["colours"]
        .as_array()
        .unwrap_or_else(|| panic!("no colours in {value}"));
    assert_eq!(colours.len(), 2, "{value}");
}

#[tokio::test]
#[ignore = "needs a network and DEEPSEEK_API_KEY"]
async fn a_stream_says_what_it_says_and_then_what_it_was() {
    use futures_util::StreamExt;

    let Some(model) = model() else { return };
    let mut stream = model
        .stream(&CompletionRequest::user(
            "Count from one to five, digits only.",
        ))
        .await
        .expect("the provider should stream");

    let mut text = String::new();
    while let Some(delta) = stream.next().await {
        if let celeste_core::Delta::Text { text: chunk } = delta.expect("the stream should not fail") {
            text.push_str(&chunk);
        }
    }
    let message = stream.finish().await.expect("the stream should end");
    assert!(!text.trim().is_empty(), "no deltas arrived");
    assert!(!message.text().trim().is_empty(), "the message is empty");
    assert!(message.usage.is_some(), "usage was not captured");
}
