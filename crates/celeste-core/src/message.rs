//! What a model reads and writes.
//!
//! A [`Message`] is one row of a transcript: a role and an ordered list of
//! [`Part`]s. Tool calls and their answers are parts like any other, which is
//! how providers describe them — some put a call in the content, some in a
//! sibling field, some both — so the flat part list is the shape they can all
//! be projected from, and the nesting lives in the adapter and nowhere else.
//!
//! The loop never walks the parts to find calls; it asks
//! [`Message::tool_calls`], which is the same list without the noise.
//!
//! Two rules the runtime depends on, both cheap to state and impossible to
//! check here, because a message does not know what surrounds it:
//!
//! - a message with [`Message::tool_calls`] must be followed by tool results
//!   answering every one of those ids, and
//! - a message with [`Message::tool_results`] must not name a call that no
//!   message made.
//!
//! The history that stores the sequence enforces both.

use serde::{Deserialize, Serialize};

use crate::tools::{Attachment, ToolCall, ToolResult};

/// Who is speaking. `Tool` is a message carrying results, never a turn of its
/// own: it always answers the message before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

/// One piece of a message. An assistant reply may hold several: reasoning that
/// led to the text, the text itself, the calls it wants run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
    },
    /// The model's own thinking. Providers that stream it separately from the
    /// answer keep it separate here, so a UI can fold it away and the request
    /// can put it back.
    Reasoning {
        text: String,
    },
    #[serde(alias = "image")]
    Attachment(Attachment),
    /// A call the model wants run, in the order it asked.
    ToolCall(ToolCall),
    /// What a tool answered. Only ever in a [`Role::Tool`] message.
    ToolResult(ToolResult),
    /// Provider state that must go back where it came from: Gemini's thought
    /// signatures annotate the part that follows them, and a provider rejects
    /// the replay if the annotation is missing or moved.
    ///
    /// It is a part rather than a field of the message because only its
    /// neighbours know which part it belongs to, and it is never shown: it is
    /// bytes to keep, not text to read.
    Signature {
        data: String,
    },
}

impl Part {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn reasoning(text: impl Into<String>) -> Self {
        Self::Reasoning { text: text.into() }
    }

    pub fn signature(data: impl Into<String>) -> Self {
        Self::Signature { data: data.into() }
    }

    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text } | Self::Reasoning { text } => Some(text),
            _ => None,
        }
    }
}

/// Provider state this crate does not model, carried so it can be sent back.
///
/// Gemini's thought signatures and Anthropic's encrypted reasoning are the
/// reason this exists: a provider that hands them out rejects the next turn if
/// they are missing, and inventing a field for each one would put provider
/// details in the middle of the transcript. It is opaque on purpose; only the
/// adapter that filled it reads it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProviderEcho(pub serde_json::Map<String, serde_json::Value>);

impl ProviderEcho {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&serde_json::Value> {
        self.0.get(key)
    }

    pub fn insert(&mut self, key: impl Into<String>, value: serde_json::Value) {
        self.0.insert(key.into(), value);
    }
}

impl From<serde_json::Map<String, serde_json::Value>> for ProviderEcho {
    fn from(map: serde_json::Map<String, serde_json::Value>) -> Self {
        Self(map)
    }
}

/// Tokens one request and its answer cost.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    /// Input tokens served from the provider's prompt cache, when it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_input_tokens: Option<u32>,
    /// Output tokens spent thinking, when the provider counts them apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u32>,
}

impl Usage {
    pub fn total(&self) -> u32 {
        self.input_tokens + self.output_tokens
    }

    /// Adds another measurement of the same request, as a stream that reports
    /// usage more than once would.
    pub fn merge(&mut self, other: &Usage) {
        self.input_tokens = self.input_tokens.max(other.input_tokens);
        self.output_tokens = self.output_tokens.max(other.output_tokens);
        self.cached_input_tokens = self.cached_input_tokens.or(other.cached_input_tokens);
        self.reasoning_tokens = self.reasoning_tokens.or(other.reasoning_tokens);
    }
}

/// Why the model stopped. A turn is over when the assistant said something
/// with no tool calls; the reason says whether it meant to finish or was cut
/// off, which is the difference between an answer and a retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    /// A stop sequence the caller supplied.
    StopSequence,
    /// The output budget ran out, so the text may end mid-sentence.
    MaxTokens,
    /// The model wants a tool run before it goes on.
    ToolUse,
    ContentFilter,
    Other {
        raw: String,
    },
}

impl StopReason {
    /// Whether the text that arrived is the whole text the model meant to
    /// write. A truncated reply wants another round, not a stored answer.
    pub fn is_truncated(&self) -> bool {
        matches!(self, Self::MaxTokens)
    }
}

/// One row of a transcript.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    /// A child report is model input, but not text authored by the user.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subagent_report: bool,
    pub parts: Vec<Part>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "ProviderEcho::is_empty")]
    pub echo: ProviderEcho,
}

impl Message {
    pub fn new(role: Role, parts: Vec<Part>) -> Self {
        Self {
            role,
            subagent_report: false,
            parts,
            stop: None,
            usage: None,
            echo: ProviderEcho::default(),
        }
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self::new(Role::System, vec![Part::text(text)])
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![Part::text(text)])
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::new(Role::Assistant, vec![Part::text(text)])
    }

    /// An assistant message that asked for tools instead of answering.
    pub fn tool_use(calls: Vec<ToolCall>) -> Self {
        debug_assert!(
            calls.iter().all(|call| !call.id.is_empty()),
            "a tool call must carry the id its answer will name"
        );
        Self::new(
            Role::Assistant,
            calls.into_iter().map(Part::ToolCall).collect(),
        )
    }

    /// The answers to the calls of the message before it.
    pub fn answers(results: Vec<ToolResult>) -> Self {
        debug_assert!(
            results.iter().all(|result| !result.id.is_empty()),
            "a tool result must name the call it answers"
        );
        Self::new(
            Role::Tool,
            results.into_iter().map(Part::ToolResult).collect(),
        )
    }

    pub fn with_part(mut self, part: Part) -> Self {
        self.parts.push(part);
        self
    }

    pub fn with_attachment(self, file: Attachment) -> Self {
        self.with_part(Part::Attachment(file))
    }

    /// User-authored input for an interactive or one-shot turn. Images can
    /// stand alone; tool traffic and internal child reports cannot.
    pub fn is_user_input(&self) -> bool {
        self.role == Role::User
            && !self.subagent_report
            && !self.is_tool_use()
            && !self.is_tool_answer()
            && self.parts.iter().any(|part| match part {
                Part::Text { text } => !text.trim().is_empty(),
                Part::Attachment(_) => true,
                _ => false,
            })
    }

    pub fn with_stop(mut self, stop: StopReason) -> Self {
        self.stop = Some(stop);
        self
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(usage);
        self
    }

    /// The text parts joined, which is what a UI shows and what a caller who
    /// only wants the answer reads.
    pub fn text(&self) -> String {
        let mut text = String::new();
        for part in &self.parts {
            if let Part::Text { text: chunk } = part {
                text.push_str(chunk);
            }
        }
        text
    }

    /// The reasoning parts joined, when the model thought out loud.
    pub fn reasoning(&self) -> Option<String> {
        let reasoning: String = self
            .parts
            .iter()
            .filter_map(|part| match part {
                Part::Reasoning { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        (!reasoning.is_empty()).then_some(reasoning)
    }

    /// The first text part, without copying, for the common single-part case.
    pub fn first_text(&self) -> Option<&str> {
        self.parts.iter().find_map(|part| match part {
            Part::Text { text } => Some(text.as_str()),
            _ => None,
        })
    }

    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolCall> {
        self.parts.iter().filter_map(|part| match part {
            Part::ToolCall(call) => Some(call),
            _ => None,
        })
    }

    pub fn tool_results(&self) -> impl Iterator<Item = &ToolResult> {
        self.parts.iter().filter_map(|part| match part {
            Part::ToolResult(result) => Some(result),
            _ => None,
        })
    }

    pub fn is_tool_use(&self) -> bool {
        self.tool_calls().next().is_some()
    }

    pub fn is_tool_answer(&self) -> bool {
        self.tool_results().next().is_some()
    }

    /// An assistant message that carries nothing the model could act on. A
    /// turn that ends on one of these has failed rather than finished, so the
    /// loop treats it as an error instead of storing an empty answer.
    pub fn is_blank(&self) -> bool {
        self.text().is_empty() && !self.is_tool_use()
    }

    /// Whether this message is what the model said, as opposed to something
    /// the harness put in the transcript.
    pub fn is_model_output(&self) -> bool {
        self.role == Role::Assistant
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ToolOutput, ToolStatus};

    #[test]
    fn a_user_message_says_what_the_person_typed() {
        let message = Message::user("hello");
        assert_eq!(message.role, Role::User);
        assert_eq!(message.text(), "hello");
        assert_eq!(message.first_text(), Some("hello"));
        assert!(!message.is_tool_use());
        assert!(!message.is_tool_answer());
        assert!(!message.is_blank());
    }

    #[test]
    fn user_input_can_be_an_attachment_without_text() {
        let file = Attachment::new("image.png", "image/png", vec![1]);
        let mut message = Message::new(Role::User, vec![]).with_attachment(file);
        assert!(message.is_user_input());
        message.subagent_report = true;
        assert!(!message.is_user_input());
        assert!(!Message::user("  ").is_user_input());
        assert!(!Message::assistant("hello").is_user_input());
    }

    #[test]
    fn an_assistant_turn_keeps_its_reasoning_apart_from_its_answer() {
        let message = Message::new(
            Role::Assistant,
            vec![Part::reasoning("thinking"), Part::text("done")],
        );
        assert_eq!(message.text(), "done");
        assert_eq!(message.reasoning().as_deref(), Some("thinking"));
        assert_eq!(message.parts.len(), 2);
        assert_eq!(message.parts[0].as_text(), Some("thinking"));
    }

    #[test]
    fn a_tool_round_is_a_call_then_its_answer() {
        let call = ToolCall::new("c1", "read", serde_json::json!({"path": "a.txt"}));
        let use_msg = Message::tool_use(vec![call]);
        assert!(use_msg.is_tool_use());
        assert!(!use_msg.is_blank(), "a call is content, even with no text");
        assert_eq!(use_msg.tool_calls().count(), 1);

        let result = ToolResult::ok("c1", "read", ToolOutput::text("ok"));
        let answer = Message::answers(vec![result]);
        assert_eq!(answer.role, Role::Tool);
        assert!(answer.is_tool_answer());
        assert_eq!(answer.tool_results().next().unwrap().status, ToolStatus::Ok);
        assert!(!answer.is_tool_use());
    }

    #[test]
    fn old_image_parts_and_tool_outputs_still_deserialize() {
        let image = serde_json::json!({"media_type":"image/png","data":"AQID"});
        let mut old = image.clone();
        old["kind"] = serde_json::json!("image");
        let Part::Attachment(file) = serde_json::from_value::<Part>(old).unwrap() else {
            panic!()
        };
        let out: ToolOutput =
            serde_json::from_value(serde_json::json!({"text":"caption", "image":image})).unwrap();
        assert_eq!(out.attachments, [file]);
        let encoded = serde_json::to_value(&out).unwrap();
        assert!(encoded.get("image").is_none());
        assert_eq!(encoded["attachments"][0]["data"], "AQID");
        assert_eq!(serde_json::from_value::<ToolOutput>(encoded).unwrap(), out);
    }

    #[test]
    fn attachments_stay_with_the_call_that_produced_them() {
        let mut output = ToolOutput::text("[image: pic.png 1KB 4x2]");
        output.attachments.push(Attachment {
            name: None,
            pages: None,
            media_type: "image/png".to_string(),
            data: vec![1, 2, 3],
        });
        let answer = Message::answers(vec![
            ToolResult::ok("c1", "view_image", output),
            ToolResult::ok("c2", "read", ToolOutput::text("ok")),
        ]);
        let results: Vec<_> = answer.tool_results().collect();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].text(), "[image: pic.png 1KB 4x2]");
        assert_eq!(answer.parts.len(), 2);
        assert_eq!(results[0].output.attachments[0].data, [1, 2, 3]);
        assert!(results[1].output.attachments.is_empty());
        assert!(matches!(answer.parts[0], Part::ToolResult(_)));
        assert!(matches!(answer.parts[1], Part::ToolResult(_)));
    }

    #[test]
    fn calls_keep_the_order_the_model_asked_in() {
        let message = Message::new(
            Role::Assistant,
            vec![
                Part::text("two at once"),
                Part::ToolCall(ToolCall::new("a", "read", serde_json::json!({}))),
                Part::ToolCall(ToolCall::new("b", "write", serde_json::json!({}))),
            ],
        );
        let ids: Vec<&str> = message.tool_calls().map(|call| call.id.as_str()).collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(message.text(), "two at once");
    }

    #[test]
    fn a_signature_stays_where_the_provider_put_it() {
        let message = Message::new(
            Role::Assistant,
            vec![
                Part::reasoning("thinking"),
                Part::signature("c2ln"),
                Part::ToolCall(ToolCall::new("c1", "read", serde_json::json!({}))),
            ],
        );
        assert_eq!(message.parts.len(), 3);
        assert_eq!(
            message.parts[1],
            Part::Signature {
                data: "c2ln".to_string()
            }
        );
        // It is not text, so it never leaks into what a person reads.
        assert_eq!(message.text(), "");
        assert_eq!(message.reasoning().as_deref(), Some("thinking"));
        // ...and it survives the transcript being written down.
        let json = serde_json::to_string(&message).unwrap();
        let back: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(back, message);
    }

    #[test]
    fn a_truncated_reply_says_so() {
        assert!(StopReason::MaxTokens.is_truncated());
        assert!(!StopReason::EndTurn.is_truncated());
        assert!(!StopReason::ToolUse.is_truncated());
    }

    #[test]
    fn provider_state_rides_along_untouched() {
        let mut echo = ProviderEcho::default();
        assert!(echo.is_empty());
        echo.insert("thought_signature", serde_json::json!("c2lnbmF0dXJl"));

        let mut message = Message::assistant("hi");
        message.echo = echo;
        let json = serde_json::to_string(&message).unwrap();
        assert!(json.contains("thought_signature"));
        let back: Message = serde_json::from_str(&json).unwrap();
        assert_eq!(back, message);
        assert!(!back.echo.is_empty());
    }

    #[test]
    fn usage_is_added_up_the_way_a_provider_reports_it() {
        let mut usage = Usage {
            input_tokens: 10,
            output_tokens: 3,
            ..Usage::default()
        };
        assert_eq!(usage.total(), 13);
        usage.merge(&Usage {
            input_tokens: 10,
            output_tokens: 7,
            cached_input_tokens: Some(4),
            reasoning_tokens: None,
        });
        assert_eq!(usage.output_tokens, 7);
        assert_eq!(usage.cached_input_tokens, Some(4));
    }
}
