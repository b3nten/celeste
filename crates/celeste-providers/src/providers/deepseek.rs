use super::*;
use crate::protocol::chat;
use celeste_core::InputCapabilities;
use serde_json::{Value, json};

pub struct DeepSeek;

impl chat::Dialect for DeepSeek {
    fn replay(&self, message: &celeste_core::Message, wire: &mut Value) {
        if let Some(text) = message.reasoning() {
            wire["reasoning_content"] = json!(text);
        }
    }
}

impl Provider for DeepSeek {
    fn id(&self) -> crate::ProviderId {
        crate::ProviderId::DeepSeek
    }

    fn defaults(&self) -> ProviderDefaults {
        ProviderDefaults {
            endpoint: "https://api.deepseek.com/v1",
            catalog: "deepseek",
            variables: &["DEEPSEEK_API_KEY"],
            model: "deepseek-flash",
        }
    }

    fn inputs(&self, catalog: Option<InputCapabilities>) -> InputCapabilities {
        InputCapabilities {
            pdf: false,
            image: catalog.unwrap_or(InputCapabilities::TEXT).image,
        }
    }

    fn request(&self, model: &ModelSpec, req: &CompletionRequest) -> Result<ProviderRequest> {
        let mut wire = chat::request(self, model, req)?;
        let body = &mut wire.body;
        if model.reasoning != Some(false)
            && let Some(level) = req.reasoning
        {
            let value = crate::protocol::effort(level);
            body["thinking"] = json!({"type":if value=="none" {"disabled"}else{"enabled"}});
            if value != "none" {
                body["reasoning_effort"] = json!(if level == celeste_core::Reasoning::Max {
                    "max"
                } else if model.reasoning_efforts.is_empty() {
                    "high"
                } else {
                    crate::protocol::effort_for(model, level)
                });
            }
        }
        Ok(wire)
    }

    fn decoder(&self, model: &ModelSpec) -> Box<dyn StreamDecoder> {
        chat::Decoder::boxed(Self, model)
    }
}
