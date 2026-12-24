use super::{arguments, data_url, effort_for, options, same_origin, validate_input};
use crate::{
    ProviderRequest,
    stream::{Assembly, StreamDecoder},
};
use celeste_core::{
    Attachment, CompletionRequest, Delta, InputCapabilities, Message, ModelSpec, Part, Result,
    Role, StopReason,
};
use serde_json::{Value, json};

pub(crate) fn request(model: &ModelSpec, req: &CompletionRequest) -> Result<ProviderRequest> {
    validate_input(model, req)?;
    let inputs = model.input;
    let mut input = vec![];
    for m in &req.messages {
        let role = match m.role {
            Role::Assistant => "assistant",
            Role::System => "system",
            Role::Tool | Role::User => "user",
        };
        let mut chunks = vec![];
        // Interleave encrypted reasoning items with the visible output in their
        // original order. The echo contains indices and opaque items, not text copies.
        let start = input.len();
        for part in &m.parts {
            match part {
                Part::Text { text } if m.role == Role::User => {
                    chunks.push(json!({"type": "input_text", "text": text}));
                }
                Part::Text { text } => input.push(json!({"role": role, "content": text})),
                Part::Attachment(file) => chunks.push(attachment(inputs, file)),
                Part::ToolResult(r) => {
                    let output = if r.output.attachments.is_empty() {
                        json!(r.text())
                    } else {
                        let mut parts = vec![json!({"type":"input_text","text":r.text()})];
                        parts.extend(
                            r.output
                                .attachments
                                .iter()
                                .map(|file| attachment(inputs, file)),
                        );
                        Value::Array(parts)
                    };
                    input.push(
                        json!({"type":"function_call_output", "call_id": r.id, "output":output}),
                    );
                }
                Part::ToolCall(c) => input.push(json!({
                    "type": "function_call", "call_id": c.id,
                    "name": c.name, "arguments": arguments(&c.arguments),
                })),
                Part::Signature { .. } | Part::Reasoning { .. } => {}
            }
        }
        if m.role == Role::Assistant
            && same_origin(m, model)
            && let Some(items) = m.echo.get("responses.reasoning").and_then(Value::as_object)
        {
            let mut ordered = items
                .iter()
                .filter_map(|(k, v)| Some((k.parse::<usize>().ok()?, v)))
                .collect::<Vec<_>>();
            ordered.sort_by_key(|(i, _)| *i);
            for (position, item) in ordered {
                if item["type"] == "reasoning" {
                    input.insert(
                        start.saturating_add(position).min(input.len()),
                        item.clone(),
                    );
                }
            }
        }
        if !chunks.is_empty() {
            let content = if chunks.len() == 1 && chunks[0]["type"] == "input_text" {
                chunks[0]["text"].take()
            } else {
                Value::Array(chunks)
            };
            input.push(json!({"role":"user","content":content}));
        }
    }
    let mut body = json!({"input":input,"store":false,"include":["reasoning.encrypted_content"]});
    if let Some(instructions) = &req.system {
        body["instructions"] = json!(instructions);
    }
    if model.reasoning != Some(false)
        && let Some(level) = req.reasoning
    {
        body["reasoning"] = json!({"effort":effort_for(model,level)});
    }
    options(&mut body, model, req, true);
    Ok(ProviderRequest {
        path: "responses",
        headers: &[],
        body,
    })
}

fn attachment(inputs: InputCapabilities, file: &Attachment) -> Value {
    if !inputs.supports(file) {
        json!({"type":"input_text","text":format!("[{} omitted: unsupported by this model]",file.media_type)})
    } else if file.is_pdf() {
        json!({"type":"input_file","filename":file.name.as_deref().unwrap_or("document.pdf"),"file_data":data_url(file)})
    } else {
        json!({"type":"input_image","image_url":data_url(file)})
    }
}

enum Output {
    Call(String),
    Text(String),
}
pub(crate) struct Decoder {
    state: Assembly,
    complete: bool,
    order: Vec<Output>,
}
impl Decoder {
    pub fn boxed(model: &ModelSpec) -> Box<dyn StreamDecoder> {
        Box::new(Self {
            state: Assembly::new(model),
            complete: false,
            order: vec![],
        })
    }
}
impl StreamDecoder for Decoder {
    fn finish(self: Box<Self>) -> Result<Message> {
        let mut message = self.state.finish()?;
        if !self.order.is_empty()
            && matches!(
                message.stop,
                Some(StopReason::ToolUse | StopReason::EndTurn)
            )
        {
            let mut ordered: Vec<_> = message
                .parts
                .iter()
                .filter(|p| matches!(p, Part::Reasoning { .. }))
                .cloned()
                .collect();
            let mut calls = message
                .tool_calls()
                .map(|c| (c.id.clone(), c.clone()))
                .collect::<std::collections::BTreeMap<_, _>>();
            for part in self.order {
                match part {
                    Output::Text(text) => ordered.push(Part::text(text)),
                    Output::Call(id) => {
                        let call = calls.remove(&id).ok_or_else(|| {
                            celeste_core::ModelError::provider(
                                "responses",
                                "inconsistent completed call",
                            )
                        })?;
                        ordered.push(Part::ToolCall(call));
                    }
                }
            }
            if !calls.is_empty() {
                return Err(celeste_core::ModelError::provider(
                    "responses",
                    "missing completed call",
                ));
            }
            message.parts = ordered;
        }
        Ok(message)
    }
    fn complete(&self) -> bool {
        self.complete
    }
    fn event(&mut self, e: &Value) -> Result<Vec<Delta>> {
        self.state.check(e)?;
        if self.complete
            || !e["type"].is_string()
            || (!e["output_index"].is_null() && !e["output_index"].is_u64())
        {
            return Err(self.state.error("invalid Responses event"));
        }
        let index = e["output_index"].as_u64().unwrap_or(0);
        let delta = e["delta"].as_str().unwrap_or_default();
        match e["type"].as_str().unwrap_or_default() {
            "response.output_text.delta" | "response.refusal.delta" => {
                self.state.text(delta, false)
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.state.text(delta, true)
            }
            "response.output_item.added" | "response.output_item.done" => {
                self.state.response_item(index, &e["item"])?
            }
            "response.function_call_arguments.delta" => {
                self.state.call(index, None, None, Some(delta), false)?
            }
            "response.function_call_arguments.done" => {
                self.state
                    .call(index, None, None, e["arguments"].as_str(), true)?
            }
            "response.completed" | "response.incomplete" => {
                let response = &e["response"];
                if !response.is_object() {
                    return Err(self.state.error("missing final response"));
                }
                self.state.usage(&response["usage"]);
                if !response["error"].is_null()
                    || !matches!(
                        response["status"].as_str(),
                        None | Some("completed" | "incomplete")
                    )
                {
                    return Err(self.state.error("response did not complete"));
                }
                if let Some(output) = response["output"].as_array() {
                    let need_text = self.state.message.first_text().is_none();
                    for (i, item) in output.iter().enumerate() {
                        self.state.response_item(i as u64, item)?;
                        if item["type"] == "function_call"
                            && let Some(id) = item["call_id"].as_str()
                        {
                            self.order.push(Output::Call(id.into()));
                        }
                        if item["type"] == "message"
                            && let Some(parts) = item["content"].as_array()
                        {
                            let text: String = parts
                                .iter()
                                .filter_map(|part| {
                                    part["text"].as_str().or(part["refusal"].as_str())
                                })
                                .collect();
                            if !text.is_empty() {
                                if need_text {
                                    self.state.text(&text, false);
                                }
                                self.order.push(Output::Text(text));
                            }
                        }
                    }
                }
                self.state.message.stop = Some(
                    if e["type"] == "response.incomplete" || response["status"] == "incomplete" {
                        match response["incomplete_details"]["reason"].as_str() {
                            Some("max_output_tokens") => StopReason::MaxTokens,
                            Some("content_filter") => StopReason::ContentFilter,
                            _ => return Err(self.state.error("incomplete response")),
                        }
                    } else {
                        StopReason::EndTurn
                    },
                );
                self.complete = true;
            }
            _ => {}
        }
        Ok(self.state.drain())
    }
}
impl Assembly {
    fn response_item(&mut self, index: u64, item: &Value) -> Result<()> {
        if item["type"] == "function_call" {
            self.call(
                index,
                item["call_id"].as_str(),
                item["name"].as_str(),
                item["arguments"].as_str(),
                true,
            )?;
        } else if item["type"] == "reasoning" && item["encrypted_content"].is_string() {
            self.message
                .echo
                .0
                .entry("responses.reasoning")
                .or_insert_with(|| json!({}))[index.to_string()] = item.clone();
        }
        Ok(())
    }
}
