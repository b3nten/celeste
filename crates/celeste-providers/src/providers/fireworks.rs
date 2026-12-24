use super::*;
use crate::protocol::chat;
use celeste_core::InputCapabilities;
use serde_json::{Value, json};

pub struct Fireworks;

impl chat::Dialect for Fireworks {
    // A usage-only chunk may retain choice zero with a repeated or null finish reason.
    fn is_usage_trailer(&self, choice: &Value, stop: &celeste_core::StopReason) -> bool {
        (choice["finish_reason"].is_null() || chat::repeats_stop(choice, stop))
            && choice["delta"].as_object().is_some_and(|delta| {
                delta.iter().all(|(key, value)| match key.as_str() {
                    "role" => value.is_null() || value == "assistant",
                    "content" | "reasoning" | "reasoning_content" => value.is_null() || value == "",
                    "tool_calls" => value.is_null() || value.as_array().is_some_and(Vec::is_empty),
                    _ => value.is_null(),
                })
            })
    }

    fn replay(&self, message: &celeste_core::Message, wire: &mut Value) {
        if let Some(text) = message.reasoning() {
            wire["reasoning_content"] = json!(text);
        }
    }
}

impl Provider for Fireworks {
    fn id(&self) -> crate::ProviderId {
        crate::ProviderId::Fireworks
    }
    fn defaults(&self) -> ProviderDefaults {
        ProviderDefaults {
            endpoint: "https://api.fireworks.ai/inference/v1",
            catalog: "fireworks-ai",
            variables: &["FIREWORKS_API_KEY"],
            model: "accounts/fireworks/models/deepseek-v4p1-flash",
        }
    }
    fn inputs(&self, catalog: Option<InputCapabilities>) -> InputCapabilities {
        InputCapabilities {
            pdf: false,
            image: catalog.unwrap_or(InputCapabilities::ALL).image,
        }
    }
    fn request(&self, model: &ModelSpec, req: &CompletionRequest) -> Result<ProviderRequest> {
        let mut wire = chat::request(self, model, req)?;
        let body = &mut wire.body;
        if model.reasoning != Some(false)
            && let Some(level) = req.reasoning
        {
            let value = crate::protocol::effort_for(model, level);
            body["reasoning_effort"] =
                json!(if value == "xhigh" && model.reasoning_efforts.is_empty() {
                    "high"
                } else {
                    value
                });
        }
        Ok(wire)
    }
    fn decoder(&self, model: &ModelSpec) -> Box<dyn StreamDecoder> {
        chat::Decoder::boxed(Self, model)
    }
}
