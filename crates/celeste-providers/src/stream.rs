//! Pull-based SSE decoding. Dropping CompletionStream drops the HTTP response too.
use celeste_core::{
    CompletionStream, Delta, Message, ModelError, Part, Result, Role, StopReason, StreamItem,
    ToolCall, Usage,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

use celeste_core::ModelSpec;

pub trait StreamDecoder: Send {
    fn event(&mut self, event: &Value) -> Result<Vec<Delta>>;
    fn complete(&self) -> bool {
        false
    }
    fn finish(self: Box<Self>) -> Result<Message>;
}

pub(super) fn decode(
    provider: &'static str,
    mut state: Box<dyn StreamDecoder>,
    mut response: reqwest::Response,
) -> CompletionStream {
    CompletionStream::new(async_stream::try_stream! {
        let mut remaining = 64 * 1024 * 1024usize;
        let mut sse = Frames::default();
        'read: while let Some(bytes) = response.chunk().await
            .map_err(|e| crate::transport::network_error(provider,e))? {
            remaining = remaining.checked_sub(bytes.len())
                .ok_or_else(|| ModelError::provider(provider, "stream exceeds 64 MiB"))?;
            for byte in bytes {
                let Some(data) = sse.push(byte).map_err(|why| ModelError::provider(provider,why))? else {
                    continue;
                };
                if data == b"[DONE]" {
                    break 'read;
                }
                let event: Value = serde_json::from_slice(&data)
                    .map_err(|e| ModelError::provider(provider,format!("invalid stream event: {e}")))?;
                for delta in state.event(&event)? {
                    yield StreamItem::Delta(delta);
                }
                // Chat can send usage after finish_reason. Responses ends at response.completed.
                if state.complete() {
                    break 'read;
                }
            }
        }
        yield StreamItem::End(state.finish()?);
    })
}

// Frame bytes before decoding UTF-8: network chunks need not end at a code point.
#[derive(Default)]
struct Frames {
    line: Vec<u8>,
    data: Vec<u8>,
    cr: bool,
}

impl Frames {
    fn push(&mut self, b: u8) -> std::result::Result<Option<Vec<u8>>, &'static str> {
        if std::mem::replace(&mut self.cr, b == b'\r') && b == b'\n' {
            return Ok(None);
        }
        if b != b'\r' && b != b'\n' {
            if self.data.len() + self.line.len() >= 16 * 1024 * 1024 {
                return Err("SSE event exceeds 16 MiB");
            }
            self.line.push(b);
        } else if self.line.is_empty() {
            if !self.data.is_empty() {
                return Ok(Some(std::mem::take(&mut self.data)));
            }
        } else {
            if let Some(value) = self.line.strip_prefix(b"data:") {
                if !self.data.is_empty() {
                    self.data.push(b'\n');
                }
                self.data
                    .extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
            }
            self.line.clear();
        }
        Ok(None)
    }
}

#[derive(Default)]
struct Call {
    id: String,
    name: String,
    args: String,
    started: bool,
    last_preview: usize,
}

pub(crate) struct Assembly {
    pub provider: String,
    pub message: Message,
    calls: BTreeMap<u64, Call>,
    deltas: Vec<Delta>,
}

impl Assembly {
    pub fn new(model: &ModelSpec) -> Self {
        let mut message = Message::new(Role::Assistant, vec![]);
        message.echo.insert("source", json!(model.provider));
        message.echo.insert("model", json!(model.name));
        Self {
            provider: model.provider.clone(),
            message,
            calls: BTreeMap::new(),
            deltas: vec![],
        }
    }

    pub fn error(&self, message: impl Into<String>) -> ModelError {
        ModelError::provider(&self.provider, message)
    }

    pub fn check(&self, event: &Value) -> Result<()> {
        if !event["error"].is_null()
            || matches!(event["type"].as_str(), Some("error" | "response.failed"))
        {
            let reason = event["error"]["message"]
                .as_str()
                .or(event["response"]["error"]["message"].as_str())
                .or(event["message"].as_str())
                .or(event["error"].as_str())
                .unwrap_or("inference failed");
            return Err(self.error(reason));
        }
        Ok(())
    }

    pub fn drain(&mut self) -> Vec<Delta> {
        std::mem::take(&mut self.deltas)
    }

    pub fn text(&mut self, text: &str, reasoning: bool) {
        if text.is_empty() {
            return;
        }
        let parts = &mut self.message.parts;
        match (reasoning, parts.last_mut()) {
            (true, Some(Part::Reasoning { text: s })) | (false, Some(Part::Text { text: s })) => {
                s.push_str(text)
            }
            (true, _) => parts.push(Part::reasoning(text)),
            (false, _) => parts.push(Part::text(text)),
        }
        self.deltas.push(if reasoning {
            Delta::Reasoning { text: text.into() }
        } else {
            Delta::Text { text: text.into() }
        });
    }

    pub fn call(
        &mut self,
        index: u64,
        id: Option<&str>,
        name: Option<&str>,
        args: Option<&str>,
        snapshot: bool,
    ) -> Result<()> {
        if index > 65535 || (!self.calls.contains_key(&index) && self.calls.len() >= 128) {
            return Err(self.error("invalid tool call index or too many calls"));
        }
        if let Some(id) = id.filter(|s| !s.is_empty())
            && self.calls.iter().any(|(i, c)| *i != index && c.id == id)
        {
            return Err(self.error("duplicate tool call id"));
        }
        let call = self.calls.entry(index).or_default();
        if let Some(id) = id.filter(|id| !id.is_empty()) {
            if !call.id.is_empty() && id != call.id {
                return Err(self.error("tool call index changed identity"));
            }
            call.id = id.into();
        }
        if let Some(name) = name.filter(|name| !name.is_empty()) {
            if !call.name.is_empty() && name != call.name {
                return Err(self.error("tool call changed name"));
            }
            call.name = name.into();
        }
        if !call.started && !call.id.is_empty() && !call.name.is_empty() {
            call.started = true;
            self.deltas.push(Delta::ToolCallStarted {
                id: call.id.clone(),
                name: call.name.clone(),
            });
        }
        if let Some(args) = args.filter(|a| !a.is_empty()) {
            if snapshot {
                if args == call.args {
                    return Ok(());
                }
                call.args = args.into();
            } else {
                call.args.push_str(args);
            }
            if call.args.len() > 4 * 1024 * 1024 {
                return Err(self.error("tool arguments exceed 4 MiB"));
            }
            // Snapshot deltas grow geometrically; parse the authoritative value at finish.
            if call.started
                && (snapshot || call.args.len() < 1024 || call.args.len() >= 2 * call.last_preview)
            {
                call.last_preview = call.args.len();
                self.deltas.push(Delta::ToolCallArguments {
                    id: call.id.clone(),
                    arguments: parse(&call.args),
                });
            }
        }
        Ok(())
    }

    pub fn usage(&mut self, value: &Value) {
        if !value.is_object() {
            return;
        }
        let number = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
        let usage = self.message.usage.get_or_insert_with(Usage::default);
        if let Some(n) = number(&value["input_tokens"]).or(number(&value["prompt_tokens"])) {
            usage.input_tokens = n;
        }
        if let Some(n) = number(&value["output_tokens"]).or(number(&value["completion_tokens"])) {
            usage.output_tokens = n;
        }
        usage.cached_input_tokens = number(&value["input_tokens_details"]["cached_tokens"])
            .or(number(&value["prompt_tokens_details"]["cached_tokens"]))
            .or(number(&value["prompt_cache_hit_tokens"]))
            .or(usage.cached_input_tokens);
        usage.reasoning_tokens = number(&value["output_tokens_details"]["reasoning_tokens"])
            .or(number(
                &value["completion_tokens_details"]["reasoning_tokens"],
            ))
            .or(usage.reasoning_tokens);
    }

    pub fn finish(mut self) -> Result<Message> {
        if self.message.stop.is_none() {
            return Err(self.error("stream ended without a completion event"));
        }
        if matches!(
            self.message.stop,
            Some(StopReason::EndTurn | StopReason::ToolUse)
        ) {
            for call in self.calls.values() {
                if !call.started {
                    return Err(self.error("tool call missing id or name"));
                }
                let args: Value = serde_json::from_str(&call.args)
                    .map_err(|_| self.error("malformed tool arguments"))?;
                if !args.is_object() {
                    return Err(self.error("tool arguments must be an object"));
                }
                self.message
                    .parts
                    .push(Part::ToolCall(ToolCall::new(&call.id, &call.name, args)));
            }
            if !self.calls.is_empty() {
                self.message.stop = Some(StopReason::ToolUse);
            } else if self.message.stop == Some(StopReason::ToolUse) {
                return Err(self.error("missing tool calls"));
            }
        }
        Ok(self.message)
    }
}

fn parse(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|_| Value::String(s.into()))
}
