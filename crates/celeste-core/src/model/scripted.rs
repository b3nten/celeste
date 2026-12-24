//! A model that answers from a script.
//!
//! The thread and the loop need a provider that costs nothing, fails on demand
//! and says exactly what a test needs it to say, including a stream that stops
//! in the middle. This is that provider.

use std::{collections::VecDeque, sync::Mutex};

use crate::{Delta, Message};
use async_trait::async_trait;
use futures_util::{StreamExt, stream};

use super::{CompletionRequest, CompletionStream, Model, ModelSpec, Result, StreamItem};

/// One scripted answer: what the stream says, and what it ends as.
#[derive(Debug, Clone)]
pub struct Script {
    pub deltas: Vec<Delta>,
    /// The message the provider says the turn was. `None` is a stream that
    /// stops without ever saying: what arrived is all there is.
    pub message: Option<Message>,
    /// Never ends. A test uses this to act while a turn is in flight — to
    /// cancel it, to type into it — without racing the provider.
    pub hangs: bool,
}

impl Script {
    /// An answer that says one thing and ends.
    pub fn says(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            deltas: vec![Delta::Text { text: text.clone() }],
            message: Some(Message::assistant(text)),
            hangs: false,
        }
    }

    /// An answer that asks for tools.
    pub fn calls(calls: Vec<crate::ToolCall>) -> Self {
        Self {
            deltas: calls
                .iter()
                .map(|call| Delta::ToolCallStarted {
                    id: call.id.clone(),
                    name: call.name.clone(),
                })
                .collect(),
            message: Some(Message::tool_use(calls)),
            hangs: false,
        }
    }

    /// A stream that says something and then stops before the provider says
    /// how it ended.
    pub fn cut_short(text: impl Into<String>) -> Self {
        Self {
            deltas: vec![Delta::Text { text: text.into() }],
            message: None,
            hangs: false,
        }
    }

    /// A stream that says something and then never ends, so a test can cancel
    /// it or type into it mid-flight.
    pub fn hanging(text: impl Into<String>) -> Self {
        Self {
            deltas: vec![Delta::Text { text: text.into() }],
            message: None,
            hangs: true,
        }
    }
}

/// A model that hands out the scripts it was given, in order, and then fails
/// the request rather than inventing an answer.
pub struct ScriptedModel {
    spec: ModelSpec,
    scripts: Mutex<VecDeque<Script>>,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl ScriptedModel {
    pub fn new(scripts: Vec<Script>) -> Self {
        Self::named("scripted", scripts)
    }

    pub fn named(name: &str, scripts: Vec<Script>) -> Self {
        Self {
            spec: ModelSpec::new(name, "scripted"),
            scripts: Mutex::new(scripts.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Every request the model was handed, in order, so a test can assert on
    /// what the loop actually sent.
    pub fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Model for ScriptedModel {
    fn spec(&self) -> &ModelSpec {
        &self.spec
    }

    async fn stream(&self, request: &CompletionRequest) -> Result<CompletionStream> {
        self.requests.lock().unwrap().push(request.clone());
        let Some(script) = self.scripts.lock().unwrap().pop_front() else {
            return Err(super::ModelError::provider(
                "scripted",
                "the script has no answer left",
            ));
        };
        let items: Vec<Result<StreamItem>> = script
            .deltas
            .into_iter()
            .map(|delta| Ok(StreamItem::Delta(delta)))
            .chain(script.message.map(|message| Ok(StreamItem::End(message))))
            .collect();
        let items = stream::iter(items);
        if script.hangs {
            return Ok(CompletionStream::new(items.chain(stream::pending())));
        }
        Ok(CompletionStream::new(items))
    }
}
