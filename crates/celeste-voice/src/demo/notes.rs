//! Local, in-memory notes tools for the voice demo.
//!
//! Notes never touch the filesystem or a network service. The store lives in
//! this process and is discarded when the demo exits.

use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard},
};

use async_trait::async_trait;
use celeste_core::{
    FailureKind, ToolCall, ToolContext, ToolError, ToolExecutor, ToolOutput, ToolResult, ToolSpec,
};
use serde_json::{Map, Value, json};

/// Maximum number of notes kept in memory.
const MAX_NOTES: usize = 100;
/// Maximum number of Unicode scalar values in one note.
const MAX_NOTE_CHARS: usize = 500;
/// Maximum UTF-8 size of one note.
const MAX_NOTE_BYTES: usize = 1024;
/// Maximum UTF-8 size of all notes together.
const MAX_TOTAL_BYTES: usize = 24 * 1024;
/// Maximum size of a JSON-text tool argument string.
const MAX_ARGS_BYTES: usize = 8192;

struct Store {
    next_id: u64,
    notes: BTreeMap<u64, String>,
}

/// In-memory note store exposed to the model as three client tools.
pub struct Notes {
    store: Mutex<Store>,
}

impl Default for Notes {
    fn default() -> Self {
        Self::new()
    }
}

impl Notes {
    pub fn new() -> Self {
        Self {
            store: Mutex::new(Store {
                next_id: 1,
                notes: BTreeMap::new(),
            }),
        }
    }

    fn create(&self, args: &Map<String, Value>) -> Result<ToolOutput, ToolError> {
        expect_keys(args, &["text"])?;
        let text = args
            .get("text")
            .ok_or_else(|| ToolError::invalid("missing required argument \"text\""))?
            .as_str()
            .ok_or_else(|| ToolError::invalid("\"text\" must be a string"))?;
        validate_text(text)?;
        let mut store = lock(&self.store);
        if store.notes.len() >= MAX_NOTES {
            return Err(ToolError::failed(format!(
                "note limit reached ({MAX_NOTES} notes); delete a note before creating another"
            )));
        }
        let total_bytes: usize = store.notes.values().map(String::len).sum();
        if total_bytes.saturating_add(text.len()) > MAX_TOTAL_BYTES {
            return Err(ToolError::failed(format!(
                "note storage limit reached ({MAX_TOTAL_BYTES} bytes total); delete a note before creating another"
            )));
        }
        let id = store.next_id;
        store.next_id = store
            .next_id
            .checked_add(1)
            .ok_or_else(|| ToolError::failed("note id space exhausted"))?;
        store.notes.insert(id, text.to_owned());
        Ok(ToolOutput::text(
            json!({"id": id, "text": text}).to_string(),
        ))
    }

    fn list(&self, args: &Map<String, Value>) -> Result<ToolOutput, ToolError> {
        expect_keys(args, &[])?;
        let store = lock(&self.store);
        let notes: Vec<Value> = store
            .notes
            .iter()
            .map(|(id, text)| json!({"id": id, "text": text}))
            .collect();
        let count = notes.len();
        Ok(ToolOutput::text(
            json!({"notes": notes, "count": count, "capacity": MAX_NOTES}).to_string(),
        ))
    }

    fn delete(&self, args: &Map<String, Value>) -> Result<ToolOutput, ToolError> {
        expect_keys(args, &["id"])?;
        let id = args
            .get("id")
            .ok_or_else(|| ToolError::invalid("missing required argument \"id\""))?
            .as_u64()
            .filter(|id| *id > 0)
            .ok_or_else(|| ToolError::invalid("\"id\" must be a positive integer"))?;
        let mut store = lock(&self.store);
        let text = store.notes.remove(&id).ok_or_else(|| {
            ToolError::failed_with(FailureKind::NotFound, format!("no note with id {id}"))
        })?;
        Ok(ToolOutput::text(
            json!({"deleted": {"id": id, "text": text}}).to_string(),
        ))
    }

    fn dispatch(&self, call: &ToolCall) -> Result<ToolOutput, ToolError> {
        let name = call.name.as_str();
        if !matches!(name, "create_note" | "list_notes" | "delete_note") {
            return Err(ToolError::invalid(format!("unknown tool {name:?}")));
        }
        let args = decode_args(call)?;
        match name {
            "create_note" => self.create(&args),
            "list_notes" => self.list(&args),
            "delete_note" => self.delete(&args),
            _ => unreachable!(),
        }
    }
}

#[async_trait]
impl ToolExecutor for Notes {
    fn specs(&self) -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: "create_note".into(),
                description: format!(
                    "Create a note in this demo's local in-memory notes (at most {MAX_NOTES} notes, {MAX_NOTE_CHARS} characters each, {MAX_TOTAL_BYTES} bytes total). Notes are lost when the demo exits."
                ),
                schema: json!({
                    "type": "object",
                    "properties": {
                        "text": {
                            "type": "string",
                            "minLength": 1,
                            "maxLength": MAX_NOTE_CHARS,
                            "description": "Text to remember."
                        }
                    },
                    "required": ["text"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "list_notes".into(),
                description: "List the notes in this demo's local in-memory notes.".into(),
                schema: json!({
                    "type": "object",
                    "properties": {},
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: "delete_note".into(),
                description: "Delete one note from this demo's local in-memory notes by id.".into(),
                schema: json!({
                    "type": "object",
                    "properties": {
                        "id": {
                            "type": "integer",
                            "minimum": 1,
                            "description": "Id returned by create_note or list_notes."
                        }
                    },
                    "required": ["id"],
                    "additionalProperties": false
                }),
            },
        ]
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
        let outcome = if ctx.cancel.is_cancelled() {
            Err(ToolError::Cancelled)
        } else {
            self.dispatch(call)
        };
        ToolResult::new(&call.id, &call.name, outcome)
    }
}

fn lock(store: &Mutex<Store>) -> MutexGuard<'_, Store> {
    store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn decode_args(call: &ToolCall) -> Result<Map<String, Value>, ToolError> {
    let value: Value = match &call.arguments {
        Value::String(text) => {
            if text.len() > MAX_ARGS_BYTES {
                return Err(ToolError::invalid(format!(
                    "arguments are too large ({} bytes; maximum {MAX_ARGS_BYTES})",
                    text.len()
                )));
            }
            serde_json::from_str(text).map_err(|err| {
                ToolError::invalid(format!(
                    "could not parse arguments ({} bytes): {err}",
                    text.len()
                ))
            })?
        }
        Value::Null => Value::Object(Map::new()),
        value => value.clone(),
    };
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(ToolError::invalid("arguments must be a JSON object")),
    }
}

fn expect_keys(args: &Map<String, Value>, allowed: &[&str]) -> Result<(), ToolError> {
    for key in args.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ToolError::invalid(format!("unexpected argument {key:?}")));
        }
    }
    Ok(())
}

fn validate_text(text: &str) -> Result<(), ToolError> {
    if text.trim().is_empty() {
        return Err(ToolError::invalid("note text must not be blank"));
    }
    let chars = text.chars().count();
    if chars > MAX_NOTE_CHARS {
        return Err(ToolError::invalid(format!(
            "note text is too long ({chars} characters; maximum {MAX_NOTE_CHARS})"
        )));
    }
    if text.len() > MAX_NOTE_BYTES {
        return Err(ToolError::invalid(format!(
            "note text is too large ({} bytes; maximum {MAX_NOTE_BYTES})",
            text.len()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use celeste_core::ToolStatus;

    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall::new("call-1", name, arguments)
    }

    async fn run(notes: &Notes, name: &str, arguments: Value) -> ToolResult {
        notes
            .execute(&call(name, arguments), &ToolContext::default())
            .await
    }

    fn json_output(result: &ToolResult) -> Value {
        assert_eq!(result.status, ToolStatus::Ok, "{}", result.text());
        serde_json::from_str(result.text()).expect("tool output should be JSON")
    }

    #[test]
    fn specs_expose_the_three_notes_tools() {
        let specs = Notes::new().specs();
        let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
        assert_eq!(names, vec!["create_note", "list_notes", "delete_note"]);
        for spec in &specs {
            assert!(!spec.description.is_empty());
            assert_eq!(spec.schema["type"], "object");
        }
    }

    #[tokio::test]
    async fn create_list_and_delete_round_trip() {
        let notes = Notes::new();
        let created = run(&notes, "create_note", json!({"text": "buy milk"})).await;
        assert_eq!(created.id, "call-1");
        assert_eq!(created.tool, "create_note");
        let created = json_output(&created);
        assert_eq!(created["id"].as_u64(), Some(1));
        assert_eq!(created["text"], "buy milk");

        let listed = json_output(&run(&notes, "list_notes", json!({})).await);
        assert_eq!(listed["count"].as_u64(), Some(1));
        assert_eq!(listed["capacity"].as_u64(), Some(MAX_NOTES as u64));
        assert_eq!(listed["notes"][0]["id"].as_u64(), Some(1));
        assert_eq!(listed["notes"][0]["text"], "buy milk");

        let deleted = json_output(&run(&notes, "delete_note", json!({"id": 1})).await);
        assert_eq!(deleted["deleted"]["id"].as_u64(), Some(1));
        assert_eq!(deleted["deleted"]["text"], "buy milk");

        let listed = json_output(&run(&notes, "list_notes", Value::Null).await);
        assert_eq!(listed["count"].as_u64(), Some(0));
        assert_eq!(listed["notes"].as_array().unwrap().len(), 0);

        let missing = run(&notes, "delete_note", json!({"id": 1})).await;
        assert_eq!(missing.status, ToolStatus::Failed);
        assert_eq!(missing.failure, Some(FailureKind::NotFound));
        assert!(missing.text().contains("no note with id 1"));

        let next = json_output(&run(&notes, "create_note", json!({"text": "second"})).await);
        assert_eq!(next["id"].as_u64(), Some(2));
    }

    #[tokio::test]
    async fn invalid_arguments_are_rejected_without_changing_notes() {
        let notes = Notes::new();
        let too_long = "x".repeat(MAX_NOTE_CHARS + 1);
        let too_many_bytes = "😀".repeat(MAX_NOTE_BYTES / 4 + 1);
        for args in [
            json!({}),
            json!({"text": ""}),
            json!({"text": "   \n\t"}),
            json!({"text": 42}),
            json!({"text": "ok", "extra": true}),
            json!({"text": too_long}),
            json!({"text": too_many_bytes}),
            json!("{"),
            json!([]),
        ] {
            let result = run(&notes, "create_note", args).await;
            assert_eq!(
                result.status,
                ToolStatus::InvalidArguments,
                "{}",
                result.text()
            );
            assert_eq!(result.id, "call-1");
            assert_eq!(result.tool, "create_note");
        }

        for args in [
            json!({}),
            json!({"id": 0}),
            json!({"id": -1}),
            json!({"id": 1.5}),
            json!({"id": "1"}),
            json!({"id": 1, "extra": true}),
        ] {
            let result = run(&notes, "delete_note", args).await;
            assert_eq!(
                result.status,
                ToolStatus::InvalidArguments,
                "{}",
                result.text()
            );
        }

        let result = run(&notes, "list_notes", json!({"extra": true})).await;
        assert_eq!(result.status, ToolStatus::InvalidArguments);

        let result = run(&notes, "unknown_tool", json!({})).await;
        assert_eq!(result.status, ToolStatus::InvalidArguments);
        assert!(result.text().contains("unknown tool"));
        assert_eq!(result.tool, "unknown_tool");

        let listed = json_output(&run(&notes, "list_notes", json!({})).await);
        assert_eq!(listed["count"].as_u64(), Some(0));

        let result = run(&notes, "create_note", json!(r#"{"text":"from json text"}"#)).await;
        let created = json_output(&result);
        assert_eq!(created["text"], "from json text");
    }

    #[tokio::test]
    async fn capacity_is_bounded_and_deleting_frees_a_slot() {
        let notes = Notes::new();
        for index in 0..MAX_NOTES {
            let result = run(
                &notes,
                "create_note",
                json!({"text": format!("note {index}")}),
            )
            .await;
            assert_eq!(result.status, ToolStatus::Ok, "{}", result.text());
        }

        let full = run(&notes, "create_note", json!({"text": "one too many"})).await;
        assert_eq!(full.status, ToolStatus::Failed);
        assert_eq!(full.failure, Some(FailureKind::Other));
        assert!(full.text().contains("limit"));

        let listed = json_output(&run(&notes, "list_notes", json!({})).await);
        assert_eq!(listed["notes"].as_array().unwrap().len(), MAX_NOTES);

        let deleted = run(&notes, "delete_note", json!({"id": 1})).await;
        assert_eq!(deleted.status, ToolStatus::Ok);
        let created =
            json_output(&run(&notes, "create_note", json!({"text": "replacement"})).await);
        assert_eq!(created["id"].as_u64(), Some(MAX_NOTES as u64 + 1));
    }

    #[tokio::test]
    async fn total_note_bytes_are_bounded() {
        let notes = Notes::new();
        let note = "😀".repeat(MAX_NOTE_BYTES / 4);
        let per_note = MAX_TOTAL_BYTES / MAX_NOTE_BYTES;
        for _ in 0..per_note {
            let result = run(&notes, "create_note", json!({"text": note.clone()})).await;
            assert_eq!(result.status, ToolStatus::Ok, "{}", result.text());
        }

        let full = run(&notes, "create_note", json!({"text": note.clone()})).await;
        assert_eq!(full.status, ToolStatus::Failed);
        assert_eq!(full.failure, Some(FailureKind::Other));
        assert!(full.text().contains("storage limit"));

        let deleted = run(&notes, "delete_note", json!({"id": 1})).await;
        assert_eq!(deleted.status, ToolStatus::Ok);
        let created = run(&notes, "create_note", json!({"text": note})).await;
        assert_eq!(created.status, ToolStatus::Ok, "{}", created.text());
    }

    #[tokio::test]
    async fn cancelled_calls_do_not_change_notes() {
        let notes = Notes::new();
        let ctx = ToolContext::default();
        ctx.cancel.cancel();
        let result = notes
            .execute(&call("create_note", json!({"text": "never"})), &ctx)
            .await;
        assert_eq!(result.status, ToolStatus::Cancelled);
        assert!(result.is_cancelled());
        assert_eq!(result.id, "call-1");
        assert_eq!(result.tool, "create_note");

        let listed = json_output(&run(&notes, "list_notes", json!({})).await);
        assert_eq!(listed["count"].as_u64(), Some(0));
    }
}
