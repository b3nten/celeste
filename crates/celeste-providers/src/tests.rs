use super::{ProviderId::*, *};
use celeste_core::{
    Attachment, CompletionRequest, InputCapabilities, Message, Model, ModelError, ModelSpec, Part,
    Reasoning, ResponseFormat, Role, ToolChoice,
};
use celeste_core::{Delta, Sampling, StopReason, ToolCall, ToolOutput, ToolResult, ToolSpec};
use serde_json::{Value, json};

#[test]
fn native_ids_are_explicit_and_have_one_canonical_spelling() {
    for provider in ProviderId::ALL {
        assert_eq!(provider.id().parse(), Ok(provider));
    }
    assert_eq!("fireworks".parse(), Ok(Fireworks));
    assert_eq!("open-router".parse(), Ok(OpenRouter));
    assert!("anthropic".parse::<ProviderId>().is_err());
    assert!("openai::custom".parse::<ProviderId>().is_err());
}

#[test]
fn protocols_preserve_optional_tool_parameters_and_schema() {
    let schema = json!({"type":"object", "properties":{"path":{"type":"string"},"offset":{"type":"integer"}},"required":["path"]});
    let req = CompletionRequest::user("hello")
        .with_system("rules")
        .with_sampling(Sampling {
            max_tokens: Some(60),
            ..Default::default()
        })
        .with_tools(vec![ToolSpec {
            name: "read".into(),
            description: "open".into(),
            schema: schema.clone(),
        }])
        .with_tool_choice(ToolChoice::Named("read".into()))
        .with_response_format(ResponseFormat::schema("reply", json!({"type":"object"})))
        .with_extra("custom", json!(42));
    for kind in ProviderId::ALL {
        let wire = encode(kind, "model", &req);
        assert_eq!(wire["custom"], 42);
        assert_eq!(wire["stream"], true);
        match kind {
            OpenAi | Codex => {
                assert_eq!(wire["instructions"], "rules");
                assert_eq!(wire["tools"][0]["parameters"], schema);
                assert_eq!(wire["tools"][0]["strict"], false);
                assert_eq!(wire["tool_choice"]["name"], "read");
                assert_eq!(wire["text"]["format"]["name"], "reply");
                assert_eq!(
                    wire["max_output_tokens"].as_u64(),
                    (kind == OpenAi).then_some(60)
                );
            }
            _ => {
                assert_eq!(wire["messages"][0]["content"], "rules");
                assert_eq!(wire["tools"][0]["function"]["parameters"], schema);
                assert_eq!(wire["tool_choice"]["function"]["name"], "read");
                assert_eq!(wire["response_format"]["json_schema"]["name"], "reply");
                assert_eq!(wire["max_tokens"], 60);
            }
        }
    }
}

#[test]
fn codex_restrictions_survive_extra_fields() {
    let req = CompletionRequest::user("hi")
        .with_extra("max_output_tokens", json!(256))
        .with_extra("store", json!(true))
        .with_extra("stream", json!(false));
    let wire = encode(Codex, "test", &req);
    assert_eq!(wire["store"], false);
    assert_eq!(wire["stream"], true);
    assert!(wire.get("max_output_tokens").is_none());
}

#[test]
fn reasoning_options_are_provider_specific() {
    let body = |p, r| encode(p, "test", &CompletionRequest::user("hi").with_reasoning(r));
    assert_eq!(body(OpenAi, Reasoning::Max)["reasoning"]["effort"], "xhigh");
    assert_eq!(
        body(OpenRouter, Reasoning::Budget(2000))["reasoning"]["max_tokens"],
        2000
    );
    assert_eq!(
        body(DeepSeek, Reasoning::Off)["thinking"]["type"],
        "disabled"
    );
    assert_eq!(body(DeepSeek, Reasoning::Max)["reasoning_effort"], "max");
    assert_eq!(
        body(Fireworks, Reasoning::Medium)["reasoning_effort"],
        "medium"
    );
    assert!(
        body(Mistral, Reasoning::High)
            .get("stream_options")
            .is_none()
    );
}

#[test]
fn parallel_results_keep_their_attachments() {
    let mut output = ToolOutput::text("screenshot");
    output.attachments.push(Attachment {
        name: None,
        pages: None,
        media_type: "image/png".into(),
        data: vec![1, 2, 3],
    });
    let req = CompletionRequest::default().with_messages([
        Message::tool_use(vec![
            ToolCall::new("a", "view_image", json!({})),
            ToolCall::new("b", "read", json!({})),
        ]),
        Message::answers(vec![
            ToolResult::ok("a", "view_image", output),
            ToolResult::ok("b", "read", ToolOutput::text("ok")),
        ]),
    ]);
    let chat = encode(Mistral, "test", &req);
    let messages = &chat["messages"];
    assert_eq!(
        messages[1]["tool_call_id"],
        messages[0]["tool_calls"][0]["id"]
    );
    assert_eq!(
        messages[2]["tool_call_id"],
        messages[0]["tool_calls"][1]["id"]
    );
    assert_eq!(messages[1]["tool_call_id"].as_str().unwrap().len(), 9);
    assert_eq!(
        messages[1]["content"][1]["image_url"]["url"],
        "data:image/png;base64,AQID"
    );
    let resp = encode(OpenAi, "test", &req);
    assert_eq!(resp["input"][3]["call_id"], "b");
    assert_eq!(resp["input"][2]["output"][1]["type"], "input_image");
}

#[test]
fn interleaved_calls_are_announced_once_and_keep_late_usage() {
    let mut state = decoder(DeepSeek);
    let deltas = state
        .event(
            &json!({"choices":[{"delta":{"reasoning_content":"plan","tool_calls":[
                {"index":1,"id":"b","function":{"name":"edit","arguments":"{"}},
                {"index":0,"id":"a","function":{"name":"read","arguments":"{\"path\":"}}
            ]}}]}),
        )
        .unwrap();
    assert_eq!(
        deltas
            .iter()
            .filter(|d| matches!(d, Delta::ToolCallStarted { .. }))
            .count(),
        2
    );
    let deltas = state
        .event(
            &json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[
                {"index":0,"function":{"arguments":"\"file\"}"}},
                {"index":1,"function":{"arguments":"}"}}
            ]}}]}),
        )
        .unwrap();
    assert!(
        matches!(&deltas[0], Delta::ToolCallArguments{id,arguments} if id=="a" && arguments["path"]=="file")
    );
    state.event(&json!({"choices":[],"usage":{"prompt_tokens":13,"completion_tokens":7,"prompt_cache_hit_tokens":5,"completion_tokens_details":{"reasoning_tokens":3}}})).unwrap();
    let answer = state.finish().unwrap();
    assert_eq!(answer.stop, Some(StopReason::ToolUse));
    let usage = answer.usage.as_ref().unwrap();
    assert_eq!(usage.cached_input_tokens, Some(5));
    assert_eq!(usage.reasoning_tokens, Some(3));
    assert_eq!(answer.tool_calls().next().unwrap().id, "a");
    let req = CompletionRequest::default().with_messages([answer]);
    assert_eq!(
        encode(DeepSeek, "test", &req)["messages"][0]["reasoning_content"],
        "plan"
    );
    assert!(!encode(Mistral, "test", &req).to_string().contains("plan"));
}

#[test]
fn responses_snapshots_do_not_duplicate_arguments_or_replay_across_backends() {
    let mut state = decoder(Codex);
    let reasoning = json!({"type":"reasoning","encrypted_content":"opaque","summary":[]});
    let call = json!({"type":"function_call","call_id":"a","name":"read","arguments":"{}"});
    state.event(&json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"a","name":"read"}})).unwrap();
    state
        .event(
            &json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{}"}),
        )
        .unwrap();
    let deltas=state.event(&json!({"type":"response.completed","response":{"output":[reasoning,call],"usage":{"input_tokens":100,"input_tokens_details":{"cached_tokens":90}}}})).unwrap();
    assert!(deltas.is_empty());
    let answer = state.finish().unwrap();
    assert_eq!(answer.tool_calls().next().unwrap().arguments, json!({}));
    assert_eq!(answer.usage.as_ref().unwrap().cached_input_tokens, Some(90));
    let req = CompletionRequest::default().with_messages([answer]);
    assert_eq!(encode(Codex, "test", &req)["input"][0], reasoning);
    assert!(!encode(OpenAi, "test", &req).to_string().contains("opaque"));
}

#[test]
fn mistral_thinking_chunks_and_router_details_round_trip() {
    let mut state = decoder(Mistral);
    let chunks = json!([{"type":"thinking","thinking":[{"type":"text","text":"plan"}]},{"type":"text","text":"hello"}]);
    state
        .event(&json!({"choices":[{"delta":{"content":chunks},"finish_reason":"stop"}]}))
        .unwrap();
    let req = CompletionRequest::default().with_messages([state.finish().unwrap()]);
    assert_eq!(
        encode(Mistral, "test", &req)["messages"][0]["content"],
        chunks
    );
    let mut state = decoder(OpenRouter);
    for text in ["hel", "lo"] {
        state.event(&json!({"choices":[{"delta":{"reasoning_details":[{"index":0,"type":"reasoning.text","text":text}]}}]})).unwrap();
    }
    state
        .event(&json!({"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}))
        .unwrap();
    let req = CompletionRequest::default().with_messages([state.finish().unwrap()]);
    assert_eq!(
        encode(OpenRouter, "test", &req)["messages"][0]["reasoning_details"][0]["text"],
        "hello"
    );
}

#[test]
fn failed_or_cut_off_streams_do_not_produce_executable_tools() {
    assert!(decoder(Mistral).finish().is_err());
    assert!(
        decoder(Fireworks)
            .event(&json!({"error":{"message":"overloaded"}}))
            .is_err()
    );
    let mut state = decoder(OpenAi);
    state.event(&json!({"type":"response.output_item.added","item":{"type":"function_call","name":"edit","call_id":"danger"}})).unwrap();
    state.event(&json!({"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}})).unwrap();
    let answer = state.finish().unwrap();
    assert_eq!(answer.stop, Some(StopReason::MaxTokens));
    assert!(!answer.is_tool_use());
}

#[test]
fn pdf_tool_outputs_use_native_wire_formats_and_survive_model_switches() {
    let mut output = ToolOutput::text("read paper.pdf");
    output.attachments.push(Attachment::new(
        "private/paper.pdf",
        "application/pdf",
        vec![1, 2, 3],
    ));
    let req = CompletionRequest::default()
        .with_messages([Message::answers(vec![ToolResult::ok("id", "read", output)])]);
    let url = "data:application/pdf;base64,AQID";
    let mistral = encode(Mistral, "test", &req);
    assert_eq!(
        mistral["messages"][0]["content"][1],
        json!({"type":"document_url","document_url":url})
    );
    assert_eq!(mistral["messages"].as_array().unwrap().len(), 1);
    let router = encode(OpenRouter, "test", &req);
    assert_eq!(router["messages"][0]["role"], "tool");
    assert_eq!(router["messages"][1]["role"], "user");
    assert_eq!(
        router["messages"][1]["content"][1]["file"],
        json!({"filename":"paper.pdf","file_data":url})
    );
    for kind in ProviderId::ALL {
        let wire = wire(kind, "text-only", &req, InputCapabilities::TEXT).to_string();
        assert!(!wire.contains("AQID"));
        assert!(wire.contains("unsupported by this model"));
    }
    for kind in [Codex, Fireworks, DeepSeek] {
        assert!(!encode(kind, "test", &req).to_string().contains("AQID"));
    }
    let openai = encode(OpenAi, "test", &req);
    assert_eq!(
        openai["input"][0]["output"][1],
        json!({"type":"input_file","filename":"paper.pdf","file_data":url})
    );
}

#[test]
fn chat_rejects_duplicate_ids_changed_names_and_malformed_completed_calls() {
    for kind in [Mistral, DeepSeek, OpenRouter, Fireworks] {
        let call = |index, name, args| {
            json!({"choices":[{"delta":{"tool_calls":[{
                "index":index,"id":"abc123xyz","function":{"name":name,"arguments":args}
            }]}}]})
        };
        for invalid in [
            call(1, "read", "{}"),
            call(0, "write", "{}"),
            call(-1, "read", "{}"),
        ] {
            let mut state = decoder(kind);
            state.event(&call(0, "read", "{}")).unwrap();
            assert!(state.event(&invalid).is_err());
        }
        for args in ["{", "[]", "null", "\"oops\""] {
            let mut state = decoder(kind);
            state.event(&call(0, "read", args)).unwrap();
            state
                .event(&json!({"choices":[{"finish_reason":"tool_calls"}]}))
                .unwrap();
            assert!(state.finish().is_err());
        }
    }
}

#[test]
fn responses_replay_interleaves_reasoning_and_calls_only_on_the_original_model() {
    for kind in [Codex, OpenAi] {
        let mut state = decoder(kind);
        let output = json!([
            {"type":"message","content":[{"type":"output_text","text":"checking"}]},
            {"type":"reasoning","summary":[],"encrypted_content":"private-one"},
            {"type":"function_call","call_id":"a","name":"read","arguments":"{}"},
            {"type":"reasoning","summary":[],"encrypted_content":"private-two"},
            {"type":"function_call","call_id":"b","name":"read","arguments":"{}"}
        ]);
        state
            .event(&json!({"type":"response.completed","response":{"output":output}}))
            .unwrap();
        let message = state.finish().unwrap();
        let reloaded =
            serde_json::from_slice::<Message>(&serde_json::to_vec(&message).unwrap()).unwrap();
        let req = CompletionRequest::default().with_messages([reloaded]);
        let input = &encode(kind, "test", &req)["input"];
        assert_eq!(input[0]["content"], "checking");
        for i in 1..5 {
            assert_eq!(input[i], output[i]);
        }
        let switched = encode(kind, "other", &req);
        assert!(!switched.to_string().contains("private-"));
        assert_eq!(switched["input"][2]["call_id"], "b");
    }
}

#[test]
fn fireworks_accepts_only_empty_usage_choices_after_stop() {
    let started = || {
        let mut state = decoder(Fireworks);
        state
            .event(&json!({"choices":[{"finish_reason":"stop","delta":{"content":"ok"}}]}))
            .unwrap();
        state
    };
    let mut trailer = json!({"choices":[{"index":0,"finish_reason":"stop",
        "delta":{"role":"assistant","content":"","tool_calls":null}}],
        "usage":{"prompt_tokens":10,"completion_tokens":3}});
    for reason in [json!("stop"), json!(null)] {
        trailer["choices"][0]["finish_reason"] = reason;
        let mut state = started();
        assert!(state.event(&trailer).unwrap().is_empty());
        let answer = state.finish().unwrap();
        assert_eq!(answer.stop, Some(StopReason::EndTurn));
        assert_eq!(answer.usage.unwrap().total(), 13);
    }
    for choice in [
        json!({"finish_reason":"length","delta":{}}),
        json!({"delta":{"content":"late"}}),
        json!({"delta":{"tool_calls":[{}]}}),
        json!({"delta":{"reasoning_content":"late"}}),
    ] {
        trailer["choices"][0] = choice;
        assert!(started().event(&trailer).is_err());
    }
    assert!(started().event(&json!({"choices":[{"delta":{}}]})).is_err());
}

#[test]
fn router_usage_can_repeat_a_terminal_choice_but_not_add_output() {
    let mut state = decoder(OpenRouter);
    state
        .event(
            &json!({"choices":[{"finish_reason":"tool_calls","delta":{"tool_calls":[
                {"index":0,"id":"call_1","function":{"name":"lookup","arguments":"{}"}}
            ]}}]}),
        )
        .unwrap();
    let trailer = json!({"choices":[{"index":0,"finish_reason":"tool_calls",
        "native_finish_reason":"tool_calls","delta":{"role":"assistant","content":""}}],
        "usage":{"prompt_tokens":10,"completion_tokens":3}});
    assert!(state.event(&trailer).unwrap().is_empty());
    let answer = state.finish().unwrap();
    assert_eq!(answer.usage.unwrap().total(), 13);
    assert_eq!(answer.stop, Some(StopReason::ToolUse));
    for delta in [
        json!({"content":"late"}),
        json!({"tool_calls":[{}]}),
        json!({}),
    ] {
        let mut state = decoder(OpenRouter);
        state
            .event(&json!({"choices":[{"finish_reason":"stop","delta":{"content":"ok"}}]}))
            .unwrap();
        let mut late = trailer.clone();
        if delta != json!({}) {
            late["choices"][0]["finish_reason"] = json!("stop");
        }
        late["choices"][0]["delta"] = delta;
        assert!(state.event(&late).is_err());
    }
}

#[test]
fn router_details_are_scoped_to_one_model_even_on_the_same_provider() {
    let mut state = decoder(OpenRouter);
    state.event(&json!({"choices":[{"delta":{"content":"ok","reasoning_details":[{"type":"reasoning.encrypted","data":"private"}]},"finish_reason":"stop"}]})).unwrap();
    let req = CompletionRequest::default().with_messages([state.finish().unwrap()]);
    assert!(
        !encode(OpenRouter, "other", &req)
            .to_string()
            .contains("private")
    );
    assert!(
        encode(OpenRouter, "test", &req)
            .to_string()
            .contains("private")
    );
}

fn encode(kind: ProviderId, model: &str, req: &CompletionRequest) -> Value {
    wire(kind, model, req, kind.inputs(None))
}

fn decoder(id: ProviderId) -> Box<dyn StreamDecoder> {
    id.implementation()
        .decoder(&ModelSpec::new("test", id.id()))
}

fn wire(id: ProviderId, name: &str, req: &CompletionRequest, input: InputCapabilities) -> Value {
    build(id, name, req, input).unwrap().body
}

fn build(
    id: ProviderId,
    name: &str,
    req: &CompletionRequest,
    input: InputCapabilities,
) -> celeste_core::Result<ProviderRequest> {
    let mut spec = ModelSpec::new(name, id.id());
    spec.input = input;
    id.implementation().request(&spec, req)
}

fn build_err(
    id: ProviderId,
    name: &str,
    req: &CompletionRequest,
    input: InputCapabilities,
) -> ModelError {
    match build(id, name, req, input) {
        Err(error) => error,
        Ok(_) => panic!("expected {id:?} to reject the request for {name}"),
    }
}

fn attachment(name: &str, media_type: &str) -> Attachment {
    Attachment::new(name, media_type, vec![1, 2, 3])
}

fn user_with(name: &str, media_type: &str) -> Message {
    Message::new(
        Role::User,
        vec![
            Part::text("look at this"),
            Part::Attachment(attachment(name, media_type)),
        ],
    )
}

#[test]
fn fresh_user_attachments_fail_clearly_when_unsupported() {
    for kind in ProviderId::ALL {
        for (name, media_type, input, reason) in [
            (
                "photo.png",
                "image/png",
                InputCapabilities::TEXT,
                "image input",
            ),
            (
                "paper.pdf",
                "application/pdf",
                InputCapabilities::TEXT,
                "PDF input",
            ),
            (
                "clip.wav",
                "audio/wav",
                InputCapabilities::ALL,
                "media type is not supported",
            ),
        ] {
            let req = CompletionRequest::default().with_messages([
                Message::assistant("earlier"),
                user_with(name, media_type),
                Message::user("<environment>facts</environment>"),
            ]);
            let err = build_err(kind, "text-only", &req, input);
            assert!(
                matches!(&err, ModelError::BadModel { model, .. } if model == "text-only"),
                "{kind:?}: {err}"
            );
            let text = err.to_string();
            for needle in [name, media_type, reason, "remove the attachment"] {
                assert!(text.contains(needle), "{kind:?}: {text}");
            }
            assert!(!text.contains("AQID"), "{kind:?}: leaked attachment bytes");
        }
    }
}

#[test]
fn historical_user_attachments_are_omitted_after_an_assistant_turn() {
    for kind in ProviderId::ALL {
        let req = CompletionRequest::default().with_messages([
            user_with("photo.png", "image/png"),
            Message::assistant("seen"),
            Message::user("what changed?"),
        ]);
        let text = wire(kind, "text-only", &req, InputCapabilities::TEXT).to_string();
        assert!(!text.contains("AQID"), "{kind:?}: {text}");
        assert!(text.contains("omitted"), "{kind:?}: {text}");
    }
}

#[tokio::test]
async fn provider_model_reports_fresh_unsupported_attachments_before_transport() {
    for kind in ProviderId::ALL {
        let config = kind
            .config()
            .with_endpoint("http://127.0.0.1:9")
            .with_key("unused");
        let model = ProviderModel::new(config, "text-only")
            .unwrap()
            .with_inputs(InputCapabilities::TEXT);
        let req = CompletionRequest::default().with_messages([user_with("photo.png", "image/png")]);
        let err = model.complete(&req).await.unwrap_err();
        assert!(
            matches!(&err, ModelError::BadModel { model, .. } if model == "text-only"),
            "{kind:?}: {err}"
        );
        assert!(err.to_string().contains("image input"), "{kind:?}: {err}");
    }
}
