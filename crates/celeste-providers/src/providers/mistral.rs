use super::*;
use crate::{
    protocol::{chat, data_url},
    stream::Assembly,
};
use celeste_core::{Attachment, ToolResult};
use serde_json::{Value, json};

pub struct Mistral;

impl chat::Dialect for Mistral {
    fn pdf(&self, file: &Attachment) -> Value {
        json!({"type":"document_url","document_url":data_url(file)})
    }

    fn tool_output(&self, r: &ToolResult, files: Vec<Value>, _: &mut Vec<Value>) -> Value {
        if files.is_empty() {
            return json!(r.text());
        }
        let mut parts = vec![json!({"type":"text","text":r.text()})];
        parts.extend(files);
        Value::Array(parts)
    }

    fn thinking(&self, text: &str) -> Option<Value> {
        Some(json!({"type":"thinking","thinking":[{"type":"text","text":text}]}))
    }

    fn decode_extra(&self, delta: &Value, state: &mut Assembly) -> Result<()> {
        if let Some(parts) = delta["content"].as_array() {
            for part in parts {
                if let Some(text) = part["text"].as_str() {
                    state.text(text, false);
                }
                if let Some(thinking) = part["thinking"].as_array() {
                    for chunk in thinking {
                        if let Some(text) = chunk["text"].as_str() {
                            state.text(text, true);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

impl Provider for Mistral {
    fn id(&self) -> crate::ProviderId {
        crate::ProviderId::Mistral
    }

    fn defaults(&self) -> ProviderDefaults {
        ProviderDefaults {
            endpoint: "https://api.mistral.ai/v1",
            catalog: "mistral",
            variables: &["MISTRAL_API_KEY"],
            model: "mistral-small-latest",
        }
    }

    fn request(&self, model: &ModelSpec, req: &CompletionRequest) -> Result<ProviderRequest> {
        let mut wire = chat::request(self, model, req)?;
        let body = &mut wire.body;
        // A transcript imported from another provider may contain long or punctuated
        // IDs. Mistral needs nine alphanumeric characters on both sides of the call.
        normalize_ids(&mut body["messages"]);
        body.as_object_mut().unwrap().remove("stream_options");
        if let Some(seed) = body.as_object_mut().unwrap().remove("seed") {
            body["random_seed"] = seed;
        }
        if model.reasoning != Some(false)
            && let Some(level) = req.reasoning
        {
            let value = crate::protocol::effort(level);
            body["reasoning_effort"] = json!(if value == "none" {
                "none"
            } else if model.reasoning_efforts.is_empty() {
                "high"
            } else {
                crate::protocol::effort_for(model, level)
            });
        }
        Ok(wire)
    }
    fn decoder(&self, model: &ModelSpec) -> Box<dyn StreamDecoder> {
        chat::Decoder::boxed(Self, model)
    }
}

fn normalize_ids(messages: &mut Value) {
    use std::collections::{HashMap, HashSet};
    let Some(messages) = messages.as_array_mut() else {
        return;
    };
    let mut used = HashSet::new();
    for message in messages.iter() {
        for call in message["tool_calls"].as_array().into_iter().flatten() {
            if let Some(id) = call["id"].as_str() {
                used.insert(id.to_owned());
            }
        }
    }
    let mut ids = HashMap::new();
    let mut next = 0usize;
    for message in messages {
        if let Some(calls) = message.get_mut("tool_calls").and_then(Value::as_array_mut) {
            for call in calls {
                let Some(id) = call["id"].as_str() else {
                    continue;
                };
                if id.len() == 9 && id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    continue;
                }
                let replacement = ids.entry(id.to_owned()).or_insert_with(|| {
                    loop {
                        next += 1;
                        let id = format!("c{next:08}");
                        if used.insert(id.clone()) {
                            break id;
                        }
                    }
                });
                call["id"] = json!(replacement);
            }
        }
        if let Some(id) = message["tool_call_id"].as_str()
            && let Some(mapped) = ids.get(id)
        {
            message["tool_call_id"] = json!(mapped);
        }
    }
}
