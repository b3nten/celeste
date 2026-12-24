//! Model-facing tool definitions, calls and results.

use std::{path::PathBuf, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A tool as a model is told about it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema of the arguments.
    pub schema: Value,
}

/// One tool call as a model wrote it, before anything has looked at it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// The id the result must answer.
    pub id: String,
    pub name: String,
    /// The arguments: a JSON value, or the JSON text itself when the provider
    /// leaves it unparsed (and possibly cut short).
    #[serde(default)]
    pub arguments: Value,
    /// Provider state that belongs to this call specifically, such as a
    /// thought signature the next request must send back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo: Option<Value>,
}

impl ToolCall {
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: Value) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments,
            echo: None,
        }
    }
}

/// Why a well-formed call could not be carried out, for a caller that reacts
/// to it without reading the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    NotFound,
    PermissionDenied,
    IsADirectory,
    NotADirectory,
    /// The sandbox this host offers cannot be applied.
    SandboxUnavailable,
    Other,
}

/// Who refused a call the caller would not run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeniedBy {
    /// A person refused or dismissed the approval.
    User,
    /// An automatic decision: an allowlist, a mode such as plan mode, or an
    /// auto-approver.
    Policy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Ok,
    InvalidArguments,
    Failed,
    TimedOut,
    Cancelled,
    /// The caller refused to run the call. The text should name who refused:
    /// the model's next step differs.
    Denied(DeniedBy),
}

/// What a tool produced: the text the model sees, and what a caller needs
/// beyond it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// What the model sees.
    pub text: String,
    /// A short label for a status line, such as "12 of 100 lines" or "exit 3".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotation: Option<String>,
    /// The files the call wrote.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub written: Vec<PathBuf>,
    /// The one file a call rewrote, before and after, when it is small enough
    /// to keep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<Diff>,
    /// Payloads stay associated with this call, even for parallel results.
    #[serde(
        default,
        alias = "image",
        deserialize_with = "attachments",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub attachments: Vec<Attachment>,
    /// What the tool had before its own limits cut the result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<Truncation>,
    /// What a command exited with, when the call ran one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// How long the call took; filled in by the toolbox.
    #[serde(default)]
    pub duration: Duration,
}

impl ToolOutput {
    /// Nothing but the text the model sees.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            annotation: None,
            written: Vec::new(),
            diff: None,
            attachments: vec![],
            truncated: None,
            exit_code: None,
            duration: Duration::ZERO,
        }
    }
}

/// A file before and after a call rewrote it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diff {
    pub path: PathBuf,
    pub before: String,
    pub after: String,
}

/// What a tool had before its own limits cut the result. A field is `None`
/// where the tool stopped early and never counted: the result is the call's
/// window on a larger source, not the whole source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Truncation {
    pub original_bytes: Option<usize>,
    pub original_lines: Option<usize>,
}

/// A snapshot of an input file, never a path to reopen during replay.
///
/// The bytes are carried as base64 on the wire so a snapshot stays compact
/// enough for the server's frame limit instead of turning into a JSON array
/// of numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<u32>,
    pub media_type: String,
    #[serde(with = "base64_bytes")]
    pub data: Vec<u8>,
}

impl Attachment {
    pub fn new(path: &str, media_type: &str, data: Vec<u8>) -> Self {
        let name = std::path::Path::new(path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned());
        Self {
            name,
            media_type: media_type.into(),
            data,
            pages: None,
        }
    }

    pub fn is_pdf(&self) -> bool {
        self.media_type == "application/pdf"
    }
}

// Old ToolFinished events stored one `image` instead of an array.
fn attachments<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Attachment>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Wire {
        Many(Vec<Attachment>),
        One(Option<Attachment>),
    }
    Ok(match Wire::deserialize(d)? {
        Wire::Many(items) => items,
        Wire::One(item) => item.into_iter().collect(),
    })
}

mod base64_bytes {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        STANDARD
            .decode(encoded.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

/// The answer to one tool call. Every call that reaches execution gets one, so
/// a caller can always answer the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    /// The id of the call this answers.
    pub id: String,
    pub tool: String,
    pub status: ToolStatus,
    pub output: ToolOutput,
    /// Why the call failed, when it failed for a reason a caller can act on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureKind>,
}

impl ToolResult {
    /// The answer to a call that succeeded, for the cases where there is no
    /// failure to describe.
    pub fn ok(id: impl Into<String>, tool: impl Into<String>, output: ToolOutput) -> Self {
        Self {
            id: id.into(),
            tool: tool.into(),
            status: ToolStatus::Ok,
            output,
            failure: None,
        }
    }

    /// The answer to a call whose outcome the caller already has.
    pub fn new<E: IntoFailure>(
        id: impl Into<String>,
        tool: impl Into<String>,
        outcome: Result<ToolOutput, E>,
    ) -> Self {
        match outcome {
            Ok(output) => Self {
                id: id.into(),
                tool: tool.into(),
                status: ToolStatus::Ok,
                output,
                failure: None,
            },
            Err(error) => {
                let (status, message, failure) = error.into_failure();
                Self {
                    id: id.into(),
                    tool: tool.into(),
                    status,
                    output: ToolOutput::text(message),
                    failure,
                }
            }
        }
    }

    /// The answer to a call the caller refused to run, for a caller that keeps
    /// its own record of what it allowed.
    pub fn denied(
        id: impl Into<String>,
        tool: impl Into<String>,
        by: DeniedBy,
        text: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            tool: tool.into(),
            status: ToolStatus::Denied(by),
            output: ToolOutput::text(text),
            failure: None,
        }
    }

    /// What the model sees.
    pub fn text(&self) -> &str {
        &self.output.text
    }

    pub fn is_error(&self) -> bool {
        self.status != ToolStatus::Ok
    }

    pub fn is_denied(&self) -> bool {
        matches!(self.status, ToolStatus::Denied(_))
    }

    pub fn is_cancelled(&self) -> bool {
        self.status == ToolStatus::Cancelled
    }
}

/// A failure reduced to what a result records. Implemented by the tooling
/// crate's error type, so this crate can build a [`ToolResult`] without
/// knowing how a tool words its errors.
pub trait IntoFailure {
    /// The status the model sees, the text it reads, and the kind a caller can
    /// act on without reading either.
    fn into_failure(self) -> (ToolStatus, String, Option<FailureKind>);
}

/// The plain answer for code that has a message but no error type of its own.
impl IntoFailure for String {
    fn into_failure(self) -> (ToolStatus, String, Option<FailureKind>) {
        (ToolStatus::Failed, self, Some(FailureKind::Other))
    }
}

impl IntoFailure for &str {
    fn into_failure(self) -> (ToolStatus, String, Option<FailureKind>) {
        (
            ToolStatus::Failed,
            self.to_string(),
            Some(FailureKind::Other),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_bytes_round_trip_as_base64_on_the_wire() {
        let image = Attachment {
            name: None,
            pages: None,
            media_type: "image/png".into(),
            data: vec![0, 1, 254, 255],
        };
        let value = serde_json::to_value(&image).unwrap();
        assert_eq!(value["data"], "AAH+/w==");
        assert_eq!(serde_json::from_value::<Attachment>(value).unwrap(), image);
    }

    #[test]
    fn a_refused_call_says_who_refused_it() {
        let by_user = ToolResult::denied("1", "bash", DeniedBy::User, "the user said no");
        assert_eq!(by_user.status, ToolStatus::Denied(DeniedBy::User));
        assert_eq!(by_user.text(), "the user said no");
        assert!(by_user.is_error());
        assert!(by_user.is_denied());
        assert!(!by_user.is_cancelled());

        let by_policy = ToolResult::denied("2", "write", DeniedBy::Policy, "plan mode");
        assert_eq!(by_policy.status, ToolStatus::Denied(DeniedBy::Policy));
        assert!(by_policy.is_denied());

        let failed = ToolResult::new("3", "read", Err("no such file".to_string()));
        assert_eq!(failed.text(), "no such file");
        assert_eq!(failed.failure, Some(FailureKind::Other));
        assert!(failed.is_error());
        assert!(!failed.is_denied());
    }
}
