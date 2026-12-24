//! Shared Chat Completions wire conventions. Dialects customize only the pieces they own.
use super::{arguments, data_url, options, same_origin, validate_input};
use crate::{
    ProviderRequest,
    stream::{Assembly, StreamDecoder},
};
use celeste_core::{
    Attachment, CompletionRequest, Delta, Message, ModelSpec, Part, Result, Role, StopReason,
    ToolResult,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) trait Dialect: Send + Sync + 'static {
    fn replay(&self, _message: &Message, _wire: &mut Value) {}

    fn thinking(&self, _text: &str) -> Option<Value> {
        None
    }

    fn pdf(&self, file: &Attachment) -> Value {
        json!({"type":"file","file":{"filename":file.name.as_deref().unwrap_or("document.pdf"),"file_data":data_url(file)}})
    }

    fn tool_output(&self, r: &ToolResult, files: Vec<Value>, following: &mut Vec<Value>) -> Value {
        if !files.is_empty() {
            following
                .push(json!({"type":"text","text":format!("Attachments from tool call {}:",r.id)}));
            following.extend(files);
        }
        json!(r.text())
    }

    fn is_usage_trailer(&self, _choice: &Value, _stop: &StopReason) -> bool {
        false
    }

    fn decode_extra(&self, _delta: &Value, _state: &mut Assembly) -> Result<()> {
        Ok(())
    }
}

pub(crate) fn request(
    d: &dyn Dialect,
    model: &ModelSpec,
    req: &CompletionRequest,
) -> Result<ProviderRequest> {
    validate_input(model, req)?;
    let mut messages = vec![];
    if let Some(system) = &req.system {
        messages.push(json!({"role":"system","content":system}));
    }
    for message in &req.messages {
        append(d, model, message, &mut messages);
    }
    let mut body = json!({"messages":messages});
    body["stream_options"] = json!({"include_usage":true});
    if !req.sampling.stop.is_empty() {
        body["stop"] = json!(req.sampling.stop);
    }
    options(&mut body, model, req, false);
    Ok(ProviderRequest {
        path: "chat/completions",
        headers: &[],
        body,
    })
}

fn append(d: &dyn Dialect, model: &ModelSpec, m: &Message, out: &mut Vec<Value>) {
    let replay = m.role == Role::Assistant && same_origin(m, model);
    let attachment = |file: &Attachment| {
        if !model.input.supports(file) {
            return json!({"type":"text","text":format!("[{} omitted: unsupported by this model]",file.media_type)});
        }
        if file.is_pdf() {
            d.pdf(file)
        } else {
            json!({"type":"image_url","image_url":{"url":data_url(file)}})
        }
    };
    let mut chunks = vec![];
    let mut calls = vec![];
    for part in &m.parts {
        match part {
            Part::ToolResult(r) => {
                let files = r.output.attachments.iter().map(attachment).collect();
                let content = d.tool_output(r, files, &mut chunks);
                out.push(json!({"role":"tool","tool_call_id":r.id,"content":content}));
            }
            Part::ToolCall(c) => calls.push(json!({
                "type": "function", "id": c.id,
                "function": {"name": c.name, "arguments": arguments(&c.arguments)},
            })),
            Part::Attachment(file) => chunks.push(attachment(file)),
            Part::Text { text } => chunks.push(json!({"type": "text", "text": text})),
            Part::Reasoning { text } if replay => chunks.extend(d.thinking(text)),
            _ => {}
        }
    }
    // Legacy tool images are siblings, not associated with individual call IDs.
    // Send them only after all the parallel tool responses have been answered.
    let role = match m.role {
        Role::Tool if chunks.is_empty() => return,
        Role::Tool | Role::User => "user",
        Role::System => "system",
        Role::Assistant => "assistant",
    };
    let content = match chunks.as_slice() {
        [one] if one["type"] == "text" => one["text"].clone(),
        [] => json!(""),
        _ => Value::Array(chunks),
    };
    let mut message = json!({"role":role,"content":content});
    if !calls.is_empty() {
        message["tool_calls"] = Value::Array(calls);
    }
    if replay {
        d.replay(m, &mut message);
    }
    out.push(message);
}

pub(crate) fn repeats_stop(choice: &Value, stop: &StopReason) -> bool {
    matches!(
        (choice["finish_reason"].as_str(), stop),
        (Some("tool_calls"), StopReason::ToolUse)
            | (Some("stop"), StopReason::EndTurn)
            | (Some("length"), StopReason::MaxTokens)
            | (Some("content_filter"), StopReason::ContentFilter)
    )
}

// Decode the envelope strictly; leave vendor-specific delta fields to the dialect.
#[derive(serde::Deserialize)]
struct Chunk<'a> {
    #[serde(default, borrow)]
    choices: Vec<Choice<'a>>,
}

#[derive(serde::Deserialize)]
struct Choice<'a> {
    index: Option<u32>,
    #[serde(borrow)]
    finish_reason: Option<&'a str>,
}

pub(crate) struct Decoder<D> {
    dialect: D,
    state: Assembly,
}

impl<D: Dialect> Decoder<D> {
    pub fn boxed(dialect: D, model: &ModelSpec) -> Box<dyn StreamDecoder> {
        Box::new(Self {
            dialect,
            state: Assembly::new(model),
        })
    }
}

impl<D: Dialect> StreamDecoder for Decoder<D> {
    fn finish(self: Box<Self>) -> Result<Message> {
        self.state.finish()
    }

    fn event(&mut self, event: &Value) -> Result<Vec<Delta>> {
        let state = &mut self.state;
        state.check(event)?;
        let chunk = Chunk::deserialize(event)
            .map_err(|_| state.error("invalid Chat Completions envelope"))?;
        state.usage(&event["usage"]);
        let Some(first) = chunk.choices.first() else {
            return Ok(state.drain());
        };
        if chunk.choices.len() != 1 || first.index.is_some_and(|i| i != 0) {
            return Err(state.error("expected a single completion choice"));
        }
        let choice = &event["choices"][0];
        let delta = &choice["delta"];
        if !choice["error"].is_null() {
            return Err(state.error(
                choice["error"]["message"]
                    .as_str()
                    .unwrap_or("streaming choice failed"),
            ));
        }
        if let Some(stop) = &state.message.stop {
            if event["usage"].is_object() && self.dialect.is_usage_trailer(choice, stop) {
                return Ok(state.drain());
            }
            return Err(state.error("choice after finish_reason"));
        }
        if !delta["tool_calls"].is_null() && !delta["tool_calls"].is_array() {
            return Err(state.error("invalid tool call delta"));
        }
        if let Some(text) = delta["reasoning_content"]
            .as_str()
            .or(delta["reasoning"].as_str())
        {
            state.text(text, true);
        }
        self.dialect.decode_extra(delta, state)?;
        if let Some(text) = delta["content"].as_str() {
            state.text(text, false);
        }
        if let Some(calls) = delta["tool_calls"].as_array() {
            for (i, call) in calls.iter().enumerate() {
                if !call["index"].is_null() && !call["index"].is_u64() {
                    return Err(state.error("invalid tool call index"));
                }
                let f = &call["function"];
                let args = f.get("arguments").filter(|a| !a.is_null()).map(arguments);
                state.call(
                    call["index"].as_u64().unwrap_or(i as u64),
                    call["id"].as_str(),
                    f["name"].as_str(),
                    args.as_deref(),
                    false,
                )?;
            }
        }
        if let Some(reason) = first.finish_reason {
            state.message.stop = Some(match reason {
                "stop" => StopReason::EndTurn,
                "tool_calls" | "function_call" => StopReason::ToolUse,
                "length" | "model_length" => StopReason::MaxTokens,
                "content_filter" => StopReason::ContentFilter,
                "error" | "model_error" | "insufficient_system_resource" => {
                    return Err(state.error(reason));
                }
                raw => StopReason::Other { raw: raw.into() },
            });
        }
        Ok(state.drain())
    }
}
