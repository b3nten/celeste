//! Explicitly opt in to one billable service at a time. No filesystem tools or user data.
//! CELESTE_LIVE_PROVIDER=mistral CELESTE_LIVE_MODEL=mistral-small-latest cargo test -p celeste-providers --test conformance -- --ignored
use celeste_core::{
    CompletionRequest, Message, Model, Reasoning, Sampling, ToolOutput, ToolResult, ToolSpec,
};
use celeste_providers::{ProviderId, ProviderModel};
use serde_json::json;

#[tokio::test]
#[ignore = "requires a selected live provider, model and credentials"]
async fn tool_continuation_after_reload() {
    let Ok(id) = std::env::var("CELESTE_LIVE_PROVIDER") else {
        return;
    };
    let provider = id.parse::<ProviderId>().unwrap();
    let name = std::env::var("CELESTE_LIVE_MODEL").expect("select a model");
    let model = ProviderModel::new(provider.config(), name).unwrap();
    let lookup = ToolSpec {
        name: "lookup".into(),
        description: "Get a value by key".into(),
        schema: json!({"type":"object","properties":{"key":{"type":"string"}},"required":["key"],"additionalProperties":false}),
    };
    let mut req = CompletionRequest::user(
        "Call lookup once with key 'first'. Its result names the next key. Call lookup with that next key, then reply only with the final value. Never guess the result."
    ).with_tools(vec![lookup])
        .with_sampling(Sampling {max_tokens:Some(1024),..Default::default()})
        .with_reasoning(Reasoning::High);
    for (key, text) in [
        ("first", "Next key: berry"),
        ("berry", "Final value: TOPAZ42"),
    ] {
        let answer = model.complete(&req).await.unwrap();
        let calls: Vec<_> = answer.tool_calls().collect();
        assert_eq!(calls.len(), 1);
        let call = calls[0];
        assert_eq!(call.name, "lookup");
        assert_eq!(call.arguments["key"], key);
        let result = ToolResult::ok(&call.id, &call.name, ToolOutput::text(text));
        req = req.with_messages([answer, Message::answers(vec![result])]);
        req = serde_json::from_slice(&serde_json::to_vec(&req).unwrap()).unwrap();
    }
    let answer = model.complete(&req).await.unwrap();
    assert!(answer.text().contains("TOPAZ42"));
    assert!(!answer.is_tool_use());
    assert!(answer.usage.is_some_and(|u| u.total() > 0));
}
