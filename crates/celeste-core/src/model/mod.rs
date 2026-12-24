//! The seam over a provider: one trait, one request, one stream.
//!
//! This is deliberately thin. A caller hands over a system prompt, the
//! messages, the tools and a few sampling knobs, and gets back the assistant
//! message the provider produced. Anything a provider offers that this does not
//! model travels in [`CompletionRequest::extra`], so a new provider knob costs
//! a `with_extra` call rather than a change here.
//!
//! The shape of a completion is one operation with two ways to watch it:
//!
//! - [`Model::complete`] waits and returns the whole message, which is what a
//!   oneshot prompt or a test wants;
//! - [`Model::stream`] returns a [`CompletionStream`] that yields [`Delta`]s as
//!   they arrive and keeps the assembled message for
//!   [`CompletionStream::finish`].
//!
//! The stream is the primitive: `complete` is defined in terms of it, so a
//! provider has one thing to implement and a caller can start with the simple
//! call and move to the streamy one without changing provider code.

use std::{collections::BTreeMap, pin::Pin, sync::Arc, task::Poll};

use crate::{Delta, Message, Part, Role, ToolSpec};
use async_trait::async_trait;
use futures_core::Stream;
use futures_util::StreamExt;

#[cfg(any(test, feature = "testing"))]
pub mod scripted;

#[cfg(any(test, feature = "testing"))]
pub use scripted::{Script, ScriptedModel};

/// Something that can answer a request.
///
/// Object safe on purpose: a thread holds `Arc<dyn Model>`, and the same thread
/// may be handed a scripted model in a test and a real one in the app without
/// either type leaking into the runtime. `async_trait` is what makes an async
/// trait object safe; the cost is one boxed future per call, which is nothing
/// next to a round trip to a provider.
#[async_trait]
pub trait Model: Send + Sync {
    fn spec(&self) -> &ModelSpec;

    /// Asks, and waits for the whole answer.
    async fn complete(&self, request: &CompletionRequest) -> Result<Message> {
        self.stream(request).await?.finish().await
    }

    /// Asks, and reports the answer as it arrives.
    async fn stream(&self, request: &CompletionRequest) -> Result<CompletionStream>;
}

/// Where a thread gets a model it was asked to switch to.
///
/// A command cannot carry an `Arc<dyn Model>`: commands
/// are the wire format, and a client on the other side of a socket has no such
/// thing to send. So a command names a model and the thread resolves the name
/// here — which is also the one place that decides what a name means: an alias,
/// a provider, where its key comes from.
///
/// It is a trait rather than a `fn` so that a thread holds one by value and a
/// test can be one.
pub trait ModelSource: Send + Sync {
    fn resolve(&self, name: &str) -> Result<Arc<dyn Model>>;
}

/// Accepted file inputs. Tool execution and history projection both consult this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InputCapabilities {
    pub image: bool,
    pub pdf: bool,
}

impl InputCapabilities {
    pub const ALL: Self = Self {
        image: true,
        pdf: true,
    };
    pub const TEXT: Self = Self {
        image: false,
        pdf: false,
    };
    pub fn supports(self, file: &crate::Attachment) -> bool {
        match file.media_type.as_str() {
            "application/pdf" => self.pdf,
            "image/png" | "image/jpeg" | "image/webp" | "image/gif" => self.image,
            _ => false,
        }
    }
}

/// What this model is, as far as a caller needs to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSpec {
    /// The name the provider knows the model by.
    pub name: String,
    /// The adapter that will be used, for logs and for telling a person.
    pub provider: String,
    /// The most tokens it will read and write together, when the provider says.
    pub context_window: Option<u32>,
    /// Whether tool calls can be asked for at all.
    pub tools: bool,
    pub input: InputCapabilities,
    /// None means the catalog made no claim, not that the feature is disabled.
    pub reasoning: Option<bool>,
    pub reasoning_efforts: Vec<String>,
    pub structured_output: Option<bool>,
    pub temperature: Option<bool>,
    pub max_output_tokens: Option<u32>,
}

impl ModelSpec {
    pub fn new(name: impl Into<String>, provider: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            provider: provider.into(),
            context_window: None,
            tools: true,
            input: InputCapabilities::ALL,
            reasoning: None,
            reasoning_efforts: vec![],
            structured_output: None,
            temperature: None,
            max_output_tokens: None,
        }
    }
}

/// The knobs that are not about content.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Sampling {
    pub temperature: Option<f64>,
    pub max_tokens: Option<u32>,
    pub top_p: Option<f64>,
    pub stop: Vec<String>,
}

/// How hard the model should think before it answers.
///
/// A hint, not a command. A provider that always reasons ignores it, one that
/// takes a token budget uses [`Reasoning::Budget`], and one that only knows
/// levels uses those. Leaving a request's `reasoning` as `None` means "no
/// preference", which is deliberately not the same as [`Reasoning::Off`]: the
/// latter asks for reasoning to be turned off where turning it off is a thing a
/// provider can be asked.
///
/// It is a setting of its own rather than a key in
/// [`CompletionRequest::extra`] because every caller wants the same six choices
/// and every provider spells them differently.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Reasoning {
    Off,
    Low,
    Medium,
    High,
    /// As much as the provider will give.
    Max,
    /// An explicit budget, in tokens, for providers that take a number.
    Budget(u32),
}

impl Reasoning {
    /// The setting a person types, so a flag and a config file can be the same
    /// string.
    pub fn parse(text: &str) -> std::result::Result<Self, String> {
        let text = text.trim();
        match text.to_ascii_lowercase().as_str() {
            "off" | "none" | "zero" => Ok(Self::Off),
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "max" | "maximum" | "xhigh" => Ok(Self::Max),
            _ => text.parse::<u32>().map(Self::Budget).map_err(|_| {
                format!("no reasoning level {text:?}: try off, low, medium, high, max, or a token budget")
            }),
        }
    }
}

impl std::fmt::Display for Reasoning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Off => f.write_str("off"),
            Self::Low => f.write_str("low"),
            Self::Medium => f.write_str("medium"),
            Self::High => f.write_str("high"),
            Self::Max => f.write_str("max"),
            Self::Budget(tokens) => write!(f, "{tokens}"),
        }
    }
}

impl std::str::FromStr for Reasoning {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Self, Self::Err> {
        Self::parse(text)
    }
}

/// Written the way a person writes it — `"high"`, or `4000` for a budget — so
/// one value reads the same in a config file, a transcript and a CLI flag.
impl serde::Serialize for Reasoning {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Budget(tokens) => serializer.serialize_u32(*tokens),
            other => serializer.serialize_str(&other.to_string()),
        }
    }
}

impl<'de> serde::Deserialize<'de> for Reasoning {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Reasoning;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a reasoning level or a token budget")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                text: &str,
            ) -> std::result::Result<Self::Value, E> {
                Reasoning::parse(text).map_err(E::custom)
            }

            fn visit_u64<E: serde::de::Error>(
                self,
                tokens: u64,
            ) -> std::result::Result<Self::Value, E> {
                u32::try_from(tokens)
                    .map(Reasoning::Budget)
                    .map_err(|_| E::custom("a token budget that large is not a budget"))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// What shape the answer should come back in.
///
/// A request that says nothing gets prose, so `None` and
/// [`ResponseFormat::Text`] mean the same thing; the provider's default is not
/// overridden. Providers that do not support a format are told not to bother
/// with it: most ignore what they do not know, and the ones that do not are
/// worth failing loudly for.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseFormat {
    /// Prose.
    Text,
    /// Any JSON object. Worth pairing with a word in the prompt, because a
    /// model asked for JSON and given no reason to think about it will
    /// sometimes answer in prose and apologise.
    Json,
    /// JSON that fits a schema, for a caller that will parse it rather than
    /// read it.
    Schema {
        /// The name the provider uses for the format. OpenAI is strict about
        /// the characters allowed here: letters, digits, `-` and `_`.
        name: String,
        description: Option<String>,
        schema: serde_json::Value,
    },
}

impl ResponseFormat {
    pub fn schema(name: impl Into<String>, schema: serde_json::Value) -> Self {
        Self::Schema {
            name: name.into(),
            description: None,
            schema,
        }
    }

    pub fn described(mut self, description: impl Into<String>) -> Self {
        if let Self::Schema {
            description: slot, ..
        } = &mut self
        {
            *slot = Some(description.into());
        }
        self
    }
}

/// Whether the model may, must, or must not reach for a tool.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Named(String),
}

/// One question.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CompletionRequest {
    pub system: Option<String>,
    /// The transcript, after the history has decided what is shown.
    pub messages: Vec<Arc<Message>>,
    pub tools: Vec<ToolSpec>,
    pub sampling: Sampling,
    /// How hard to think first, when the provider has a say in it.
    pub reasoning: Option<Reasoning>,
    /// What shape the answer should come back in, when it matters.
    pub response_format: Option<ResponseFormat>,
    pub tool_choice: Option<ToolChoice>,
    /// Provider-specific request fields, merged into whatever the adapter
    /// builds. The escape hatch that keeps this struct from growing a field
    /// per provider.
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl CompletionRequest {
    pub fn new(messages: Vec<Arc<Message>>) -> Self {
        Self {
            messages,
            ..Self::default()
        }
    }

    /// A request that asks one thing and nothing else: no system prompt, no
    /// tools, no history.
    pub fn user(text: impl Into<String>) -> Self {
        Self::new(vec![Arc::new(Message::user(text))])
    }

    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    pub fn with_messages(mut self, messages: impl IntoIterator<Item = Message>) -> Self {
        self.messages.extend(messages.into_iter().map(Arc::new));
        self
    }

    pub fn with_tools(mut self, tools: Vec<ToolSpec>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_sampling(mut self, sampling: Sampling) -> Self {
        self.sampling = sampling;
        self
    }

    pub fn with_reasoning(mut self, reasoning: Reasoning) -> Self {
        self.reasoning = Some(reasoning);
        self
    }

    pub fn with_response_format(mut self, format: ResponseFormat) -> Self {
        self.response_format = Some(format);
        self
    }

    pub fn with_tool_choice(mut self, choice: ToolChoice) -> Self {
        self.tool_choice = Some(choice);
        self
    }

    pub fn with_extra(mut self, key: impl Into<String>, value: serde_json::Value) -> Self {
        self.extra.insert(key.into(), value);
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderErrorKind {
    Authentication,
    PermissionDenied,
    RateLimited,
    InsufficientCredits,
    ContextExceeded,
    InvalidRequest,
    ModelUnavailable,
    ServerError,
    Timeout,
    Disconnected,
    InvalidResponse,
}

/// What went wrong, in terms a caller can act on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    /// The provider refused, timed out or answered with something unreadable.
    #[error("{provider}: {message}")]
    Provider {
        provider: String,
        message: String,
        kind: ProviderErrorKind,
        status: Option<u16>,
        retry_after: Option<std::time::Duration>,
        request_id: Option<String>,
    },
    /// The name does not fit the adapter, or the adapter does not know it.
    #[error("cannot use model {model:?}: {message}")]
    BadModel { model: String, message: String },
    /// No key where one was needed.
    #[error("no api key for {provider}: set {variable}")]
    MissingKey { provider: String, variable: String },
}

impl ModelError {
    pub fn provider(provider: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Provider {
            provider: provider.into(),
            message: message.into(),
            kind: ProviderErrorKind::InvalidResponse,
            status: None,
            retry_after: None,
            request_id: None,
        }
    }
}

pub type Result<T> = std::result::Result<T, ModelError>;

/// One item of a provider's stream: a delta to show, or the assembled message
/// that ends it. Adapters yield these; callers see only the deltas.
#[derive(Debug, Clone)]
pub enum StreamItem {
    Delta(Delta),
    End(Message),
}

/// A completion as it arrives.
///
/// Yields the deltas and nothing else: the message it is assembling is kept
/// aside, so a caller that only wants to show text does not have to rebuild it
/// and a caller that wants the message does not have to watch.
pub struct CompletionStream {
    inner: Pin<Box<dyn Stream<Item = Result<StreamItem>> + Send>>,
    /// What has arrived so far, as a message. Its text is whatever the deltas
    /// have said; tool calls only appear when the stream ends, because a call
    /// is not a call until its arguments are complete.
    partial: Message,
    /// The message the provider said the turn was, once it says so.
    done: Option<Message>,
}

impl CompletionStream {
    pub fn new(inner: impl Stream<Item = Result<StreamItem>> + Send + 'static) -> Self {
        Self {
            inner: Box::pin(inner),
            partial: Message::new(Role::Assistant, Vec::new()),
            done: None,
        }
    }

    /// The message as it stands. Useful for a provider that dies mid-stream:
    /// what arrived is still worth showing.
    pub fn partial(&self) -> &Message {
        &self.partial
    }

    /// Drives the stream to its end and returns the message it assembled.
    pub async fn finish(mut self) -> Result<Message> {
        self.drain().await?;
        Ok(self.done.unwrap_or(self.partial))
    }

    pub async fn finish_confirmed(mut self) -> Result<Option<Message>> {
        self.drain().await?;
        Ok(self.done)
    }

    async fn drain(&mut self) -> Result<()> {
        while let Some(item) = self.next().await {
            item?;
        }
        Ok(())
    }

    fn apply(&mut self, delta: &Delta) {
        match delta {
            Delta::Text { text } => append(&mut self.partial.parts, Part::text(text.clone())),
            Delta::Reasoning { text } => {
                append(&mut self.partial.parts, Part::reasoning(text.clone()))
            }
            Delta::ToolCallStarted { .. } | Delta::ToolCallArguments { .. } => {}
        }
    }
}

/// Appends to the last part of the same kind, so a streamed answer is one text
/// part rather than one per token.
fn append(parts: &mut Vec<Part>, part: Part) {
    match (parts.last_mut(), part) {
        (Some(Part::Text { text: last }), Part::Text { text }) => last.push_str(&text),
        (Some(Part::Reasoning { text: last }), Part::Reasoning { text }) => last.push_str(&text),
        (_, part) => parts.push(part),
    }
}

impl Stream for CompletionStream {
    type Item = Result<Delta>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        if self.done.is_some() {
            return Poll::Ready(None);
        }
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error))),
            Poll::Ready(Some(Ok(StreamItem::Delta(delta)))) => {
                this.apply(&delta);
                Poll::Ready(Some(Ok(delta)))
            }
            Poll::Ready(Some(Ok(StreamItem::End(message)))) => {
                this.done = Some(message);
                Poll::Ready(None)
            }
        }
    }
}

/// A model's answer to one thing, with nothing else around it.
///
/// The shortest path through the seam, and the one a CLI or a test uses:
///
/// ```ignore
/// let answer = ask(model.as_ref(), "what is a monad, in one line?").await?;
/// println!("{}", answer.text());
/// ```
pub async fn ask(model: &dyn Model, prompt: impl Into<String>) -> Result<Message> {
    model.complete(&CompletionRequest::user(prompt)).await
}

/// Whether a reply is a finished turn: something said, and nothing asked for.
/// A blank reply is not finished, it is broken, which is why this is not just
/// "no tool calls".
pub fn is_finished(message: &Message) -> bool {
    !message.is_tool_use() && !message.is_blank()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolCall;
    use futures_util::StreamExt;

    #[tokio::test]
    async fn a_stream_yields_its_deltas_and_keeps_the_message_they_add_up_to() {
        let model = ScriptedModel::new(vec![Script {
            deltas: vec![
                Delta::Text {
                    text: "he".to_string(),
                },
                Delta::text("llo"),
            ],
            message: Some(Message::assistant("hello")),
            hangs: false,
        }]);

        let mut stream = model.stream(&CompletionRequest::user("hi")).await.unwrap();
        let mut seen = Vec::new();
        while let Some(delta) = stream.next().await {
            seen.push(delta.unwrap());
        }
        assert_eq!(seen.len(), 2);
        assert_eq!(stream.partial().text(), "hello");

        let message = stream.finish().await.unwrap();
        assert_eq!(message.text(), "hello");
        assert!(is_finished(&message));
    }

    #[tokio::test]
    async fn a_stream_that_stops_early_keeps_what_arrived() {
        let model = ScriptedModel::new(vec![Script::cut_short("half a sent")]);
        let message = model
            .stream(&CompletionRequest::user("hi"))
            .await
            .unwrap()
            .finish()
            .await
            .unwrap();
        assert_eq!(message.text(), "half a sent");
        // With no stop reason from the provider, a partial answer is not a
        // finished turn: the caller has to decide what to do about it.
        assert_eq!(message.stop, None);
    }

    #[tokio::test]
    async fn asking_sends_one_user_message_and_returns_the_answer() {
        let model = ScriptedModel::new(vec![Script::says("a monad is a burrito")]);
        let answer = ask(&model, "what is a monad?").await.unwrap();
        assert_eq!(answer.text(), "a monad is a burrito");

        let requests = model.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].messages.len(), 1);
        assert_eq!(requests[0].messages[0].text(), "what is a monad?");
    }

    #[tokio::test]
    async fn a_model_with_nothing_left_says_so() {
        let model = ScriptedModel::new(Vec::new());
        let error = ask(&model, "hi").await.unwrap_err();
        assert!(matches!(error, ModelError::Provider { .. }));
    }

    #[tokio::test]
    async fn a_turn_that_asks_for_a_tool_is_not_finished() {
        let model = ScriptedModel::new(vec![Script::calls(vec![ToolCall::new(
            "c1",
            "read",
            serde_json::json!({"path": "a.txt"}),
        )])]);
        let message = ask(&model, "read the file").await.unwrap();
        assert!(message.is_tool_use());
        assert!(!is_finished(&message));
        let id: String = message.tool_calls().next().unwrap().id.clone();
        assert_eq!(id, "c1");
    }

    #[test]
    fn a_reasoning_setting_is_written_the_way_a_person_writes_it() {
        assert_eq!(Reasoning::parse("HIGH").unwrap(), Reasoning::High);
        assert_eq!(Reasoning::parse("medium").unwrap(), Reasoning::Medium);
        assert_eq!(Reasoning::parse("none").unwrap(), Reasoning::Off);
        assert_eq!(Reasoning::parse("8000").unwrap(), Reasoning::Budget(8000));
        assert!(Reasoning::parse("a lot").is_err());
        assert_eq!(Reasoning::Budget(8000).to_string(), "8000");
        assert_eq!("high".parse::<Reasoning>().unwrap(), Reasoning::High);
    }

    #[test]
    fn a_reasoning_setting_survives_json_as_a_word_or_a_number() {
        let high: Reasoning = serde_json::from_str("\"high\"").unwrap();
        assert_eq!(high, Reasoning::High);
        let budget: Reasoning = serde_json::from_str("4000").unwrap();
        assert_eq!(budget, Reasoning::Budget(4000));
        assert_eq!(serde_json::to_string(&Reasoning::Max).unwrap(), "\"max\"");
        assert_eq!(serde_json::to_string(&budget).unwrap(), "4000");
    }

    #[test]
    fn a_response_format_can_name_its_schema_or_describe_it() {
        let plain = ResponseFormat::schema("answer", serde_json::json!({"type": "object"}));
        let described = plain.clone().described("the answer, as JSON");
        assert_ne!(plain, described);
        assert!(
            matches!(&described, ResponseFormat::Schema { description: Some(text), .. } if text == "the answer, as JSON")
        );
        // Only a schema carries a description; the others are what they are.
        assert_eq!(
            ResponseFormat::Json.described("ignored"),
            ResponseFormat::Json
        );
    }

    #[test]
    fn a_request_carries_the_system_prompt_tools_and_provider_extras() {
        let request = CompletionRequest::user("hi")
            .with_system("be brief")
            .with_tools(vec![ToolSpec {
                name: "read".to_string(),
                description: "read a file".to_string(),
                schema: serde_json::json!({"type": "object"}),
            }])
            .with_tool_choice(ToolChoice::Auto)
            .with_extra("reasoning_effort", serde_json::json!("high"));
        assert_eq!(request.system.as_deref(), Some("be brief"));
        assert_eq!(request.tools.len(), 1);
        assert_eq!(
            request.extra.get("reasoning_effort"),
            Some(&serde_json::json!("high"))
        );
    }
}
