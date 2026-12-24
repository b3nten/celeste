use super::*;
use crate::protocol::chat;
use crate::stream::Assembly;
use celeste_core::{Message, StopReason};
use serde_json::{Value, json};

pub struct OpenRouter;

impl chat::Dialect for OpenRouter {
    fn replay(&self, m: &Message, message: &mut Value) {
        if let Some(details) = m.echo.get("openrouter.reasoning_details") {
            message["reasoning_details"] = details.clone();
        }
    }

    // OpenRouter can repeat the terminal choice with an empty assistant delta
    // on the final usage event. Never accept new content or a changed stop reason.
    fn is_usage_trailer(&self, choice: &Value, stop: &StopReason) -> bool {
        let repeated = matches!(
            (choice["finish_reason"].as_str(), stop),
            (Some("tool_calls"), StopReason::ToolUse)
                | (Some("stop"), StopReason::EndTurn)
                | (Some("length"), StopReason::MaxTokens)
                | (Some("content_filter"), StopReason::ContentFilter)
        );
        repeated
            && choice["delta"].as_object().is_some_and(|delta| {
                delta.iter().all(|(key, value)| match key.as_str() {
                    "content" => value == "" || value.is_null(),
                    "role" => value == "assistant",
                    _ => false,
                })
            })
    }

    fn decode_extra(&self, delta: &Value, state: &mut Assembly) -> Result<()> {
        if let Some(details) = delta["reasoning_details"].as_array() {
            let stored = state
                .message
                .echo
                .0
                .entry("openrouter.reasoning_details")
                .or_insert_with(|| json!([]));
            let blocks = stored.as_array_mut().unwrap();
            for part in details.iter().filter(|v| v.is_object()) {
                if let Some(block) = blocks.iter_mut().find(|b| {
                    !part["index"].is_null()
                        && b["index"] == part["index"]
                        && b["type"] == part["type"]
                }) {
                    for (key, value) in part.as_object().unwrap() {
                        if matches!(key.as_str(), "text" | "data" | "summary")
                            && let (Value::String(old), Some(more)) =
                                (&mut block[key], value.as_str())
                        {
                            old.push_str(more);
                        } else if !value.is_null() {
                            block[key] = value.clone();
                        }
                    }
                } else {
                    blocks.push(part.clone());
                }
            }
        }
        Ok(())
    }
}

impl Provider for OpenRouter {
    fn id(&self) -> crate::ProviderId {
        crate::ProviderId::OpenRouter
    }

    fn defaults(&self) -> ProviderDefaults {
        ProviderDefaults {
            endpoint: "https://openrouter.ai/api/v1",
            catalog: "openrouter",
            variables: &["OPENROUTER_API_KEY", "OPEN_ROUTER_API_KEY"],
            model: "deepseek/deepseek-v4-flash",
        }
    }

    fn request(&self, model: &ModelSpec, req: &CompletionRequest) -> Result<ProviderRequest> {
        let mut wire = chat::request(self, model, req)?;
        let body = &mut wire.body;
        if model.reasoning != Some(false)
            && let Some(level) = req.reasoning
        {
            use celeste_core::Reasoning;
            body["reasoning"] = match level {
                Reasoning::Off | Reasoning::Budget(0) => json!({"enabled":false}),
                Reasoning::Budget(n) => json!({"max_tokens":n}),
                _ => json!({"effort":crate::protocol::effort_for(model,level)}),
            };
        }
        Ok(wire)
    }

    fn decoder(&self, model: &ModelSpec) -> Box<dyn StreamDecoder> {
        chat::Decoder::boxed(Self, model)
    }
}
