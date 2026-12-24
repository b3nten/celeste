use crate::{
    Workspace,
    args::{decode, lenient_opt_bool, lenient_opt_i64, lenient_opt_vec},
    fuzzy, schema,
    text::{
        DIFF_SOURCE_BYTES, EDIT_BYTES, Hunk, diff_summary, first_line, plural, shift_note,
        strip_terminator, to_lf, uses_crlf,
    },
};
use async_trait::async_trait;
use celeste_core::{Diff, Tool, ToolContext, ToolError, ToolOutput, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};

const DIFF_BYTES: usize = 4_000;

#[derive(Clone, Debug)]
pub struct Edit {
    workspace: Workspace,
}

impl Edit {
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Replacement {
    old_string: String,
    new_string: String,
    #[serde(default, deserialize_with = "lenient_opt_bool")]
    replace_all: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    #[serde(alias = "file_path")]
    path: String,
    #[serde(default, deserialize_with = "lenient_opt_vec")]
    edits: Option<Vec<Replacement>>,
    #[serde(default, deserialize_with = "lenient_opt_i64")]
    start: Option<i64>,
    #[serde(default, deserialize_with = "lenient_opt_i64")]
    end: Option<i64>,
    #[serde(default)]
    new_string: Option<String>,
    #[serde(default)]
    expect: Option<String>,
}

enum Plan {
    Text(Vec<Change>),
    Lines(Lines),
}

struct Change {
    old: String,
    new: String,
    all: bool,
}

struct Lines {
    start: usize,
    end: usize,
    new: String,
    expect: Option<String>,
}

impl Args {
    fn plan(&self) -> Result<Plan, ToolError> {
        let edits = self.edits.as_ref().filter(|edits| !edits.is_empty());
        let named_lines = self.start.is_some() || self.end.is_some();
        match (edits, named_lines) {
            (Some(_), true) => Err(ToolError::invalid(
                "a call names its change one way: pass \"edits\" for text to replace, or \
                 \"start\" and \"end\" for lines to replace, not both",
            )),
            (Some(edits), false) => {
                let changes: Vec<Change> = edits
                    .iter()
                    .enumerate()
                    .map(|(index, edit)| {
                        check_pair(index, &edit.old_string, &edit.new_string)?;
                        Ok(Change {
                            old: edit.old_string.clone(),
                            new: edit.new_string.clone(),
                            all: edit.replace_all.unwrap_or_default(),
                        })
                    })
                    .collect::<Result<_, ToolError>>()?;
                Ok(Plan::Text(changes))
            }
            (None, true) => Ok(Plan::Lines(self.lines()?)),
            (None, false) => Err(ToolError::invalid(
                "edit needs a change: pass \"edits\": [{\"old_string\": .., \"new_string\": ..}] \
                 to replace text, or \"start\" and \"new_string\" to replace lines",
            )),
        }
    }

    fn lines(&self) -> Result<Lines, ToolError> {
        let Some(start) = self.start else {
            return Err(ToolError::invalid(
                "\"end\" needs a \"start\": the first line to replace",
            ));
        };
        let Some(new) = self.new_string.as_ref() else {
            return Err(ToolError::invalid(
                "replacing lines needs \"new_string\": the text that replaces them, empty to \
                 delete them",
            ));
        };
        if start < 1 {
            return Err(ToolError::invalid(
                "\"start\" is 1-based and must be at least 1",
            ));
        }
        let end = self.end.unwrap_or(start);
        if end < start {
            return Err(ToolError::invalid("\"end\" must not be before \"start\""));
        }
        if self
            .expect
            .as_deref()
            .is_some_and(|expect| expect.contains('\n'))
        {
            return Err(ToolError::invalid(
                "\"expect\" is the text of one line, the one at \"start\", not of several",
            ));
        }
        Ok(Lines {
            start: start as usize,
            end: end as usize,
            new: new.clone(),
            expect: self.expect.clone(),
        })
    }
}

#[async_trait]
impl Tool for Edit {
    fn spec(&self) -> ToolSpec {
        let description = "Change a file. Pass path and exactly ONE of these forms; omit all fields \
            from the other form. Prefer edit over sed, python or shell commands.\n\
            Text: {\"path\":\"file\",\"edits\":[{\"old_string\":\"before\",\"new_string\":\"after\"}]}. \
            Put new_string inside each edit, never at the top level. Edits apply in order, all or \
            nothing. Copy old_string exactly, including indentation, without read's line numbers. \
            It must occur once unless replace_all is true. If the nearest block matches instead, \
            the reply says so; re-read before editing again.\n\
            Lines: {\"path\":\"file\",\"start\":3,\"new_string\":\"after\"}. Omit edits. Optional end \
            defaults to start (1-based, inclusive). Empty new_string deletes the lines. Optional \
            expect must match the current text of the first line.";
        ToolSpec {
            name: "edit".into(),
            description: description.into(),
            schema: schema(
                json!({
                    "path": {
                        "type": "string",
                        "description": self.workspace.path_description(),
                    },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "description": "Text mode only. Apply in order. Omit start, end, expect and top-level new_string.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_string": {
                                    "type": "string",
                                    "description": "exact text to replace; must occur exactly once unless replace_all is true",
                                },
                                "new_string": {
                                    "type": "string",
                                    "description": "replacement text; empty deletes the old text",
                                },
                                "replace_all": {
                                    "type": "boolean",
                                    "description": "replace every occurrence of old_string (default false)",
                                    "default": false,
                                },
                            },
                            "required": ["old_string", "new_string"],
                            "additionalProperties": false,
                        },
                    },
                    "start": {
                        "type": "integer",
                        "description": "first line to replace (1-based), instead of \"edits\"; one past the last line appends",
                        "minimum": 1,
                    },
                    "end": {
                        "type": "integer",
                        "description": "last line to replace, inclusive (default: \"start\")",
                        "minimum": 1,
                    },
                    "new_string": {
                        "type": "string",
                        "description": "the lines that replace \"start\" to \"end\"; empty deletes them",
                    },
                    "expect": {
                        "type": "string",
                        "description": "the current text of line \"start\", as read showed it; a mismatch refuses the edit",
                    },
                }),
                &["path"],
            ),
        }
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = decode(args)?;
        let workspace = self.workspace.clone();
        let cancel = ctx.cancel.clone();
        tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let plan = args.plan()?;
            let before = workspace.read(&args.path)?;
            let applied = match plan {
                Plan::Text(changes) => apply_text(before, &args.path, &changes)?,
                Plan::Lines(lines) => apply_lines(before, &args.path, &lines)?,
            };
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let path = workspace.write_file(&args.path, &applied.after)?;
            let mut output = ToolOutput::text(applied.text);
            output.annotation = Some(applied.annotation);
            output.written = vec![path.clone()];
            if applied.before.len() <= DIFF_SOURCE_BYTES && applied.after.len() <= DIFF_SOURCE_BYTES
            {
                output.diff = Some(Diff {
                    path,
                    before: applied.before,
                    after: applied.after,
                });
            }
            Ok(output)
        })
        .await
        .map_err(|err| ToolError::failed(err.to_string()))?
    }
}

struct Applied {
    text: String,
    annotation: String,
    before: String,
    after: String,
}

fn check_pair(index: usize, old: &str, new: &str) -> Result<(), ToolError> {
    if old.is_empty() {
        return Err(ToolError::invalid(format!(
            "edit {}: \"old_string\" must not be empty",
            index + 1
        )));
    }
    if old == new {
        return Err(ToolError::invalid(format!(
            "edit {}: \"old_string\" and \"new_string\" are identical",
            index + 1
        )));
    }
    Ok(())
}

fn apply_text(before: String, shown: &str, changes: &[Change]) -> Result<Applied, ToolError> {
    let mut buffer = before.clone();
    let crlf = uses_crlf(&buffer);
    let mut hunks = Vec::new();
    let mut count = 0;
    let mut retained = 0;
    let mut approximate = Vec::new();
    for (index, change) in changes.iter().enumerate() {
        let label = |message: String| format!("edit {}: {message}", index + 1);
        let old = &change.old;
        let new = &change.new;
        let found = fuzzy::find(&buffer, old, new, crlf)?;
        if found.is_empty() {
            return Err(ToolError::failed(label(not_found(old, shown, &buffer))));
        }
        if found.iter().all(|found| found.old == found.new) {
            return Err(ToolError::invalid(label(
                "\"old_string\" and \"new_string\" are identical".to_string(),
            )));
        }
        if found.len() > 1 && !change.all {
            let lines: Vec<String> = found
                .iter()
                .take(50)
                .map(|found| line_of(&buffer, found.start).to_string())
                .collect();
            return Err(ToolError::failed(label(format!(
                "{old:?} occurs {} times in {shown} (lines {}); it must occur exactly once. Add \
                 surrounding context, set \"replace_all\", or split the change into several edits \
                 that each resolve one occurrence",
                found.len(),
                lines.join(", ")
            ))));
        }
        if found.iter().any(|found| found.approximate) {
            approximate.push(index + 1);
        }
        count += found.len();
        let mut next = String::with_capacity(buffer.len());
        let mut cursor = 0;
        let mut line = 1;
        for matched in found {
            let unchanged = &buffer[cursor..matched.start];
            next.push_str(unchanged);
            next.push_str(&matched.new);
            cursor = matched.end;
            if retained >= DIFF_BYTES {
                continue;
            }
            retained += 1 + matched.old.len() + matched.new.len();
            line += unchanged.matches('\n').count();
            let start = line;
            line += matched.old.matches('\n').count();
            hunks.push(Hunk {
                line: Some(start),
                old: matched.old,
                new: matched.new,
            });
        }
        next.push_str(&buffer[cursor..]);
        buffer = next;
    }

    let mut title = match count {
        1 => format!("Edited {shown}"),
        count => format!("Edited {shown} ({count} edits)"),
    };
    if !approximate.is_empty() {
        let list: Vec<String> = approximate.iter().map(usize::to_string).collect();
        let list = match list.len() {
            1 => format!("edit {}", list[0]),
            _ => format!("edits {}", list.join(", ")),
        };
        title.push_str(&format!(
            "; {list} matched approximately, re-read {shown} before editing it again"
        ));
    }
    if let Some(note) = shift_note(&before, &buffer) {
        title.push_str(&format!("; {note}"));
    }
    Ok(Applied {
        annotation: plural(count, "edit"),
        text: diff_summary(&title, &hunks, count, DIFF_BYTES),
        before,
        after: buffer,
    })
}

fn apply_lines(before: String, shown: &str, lines: &Lines) -> Result<Applied, ToolError> {
    let total = before.lines().count();
    if lines.start > total + 1 {
        return Err(ToolError::failed(format!(
            "{shown} has {total} lines; there is no line {}",
            lines.start
        )));
    }
    if lines.end > total + 1 {
        return Err(ToolError::failed(format!(
            "{shown} has {total} lines; line {} is past the end",
            lines.end
        )));
    }
    let end = lines.end.min(total);
    let terminator = if uses_crlf(&before) { "\r\n" } else { "\n" };
    let mut rows = before.split_inclusive('\n');
    let start_byte: usize = rows.by_ref().take(lines.start - 1).map(str::len).sum();
    let length: usize = rows.take(end + 1 - lines.start).map(str::len).sum();
    let end_byte = start_byte + length;
    let removed = &before[start_byte..end_byte];
    if let Some(expect) = &lines.expect {
        let line = removed.lines().next().ok_or_else(|| {
            ToolError::failed(format!("{shown} has no line {} to check", lines.start))
        })?;
        check_line(shown, lines.start, line, expect)?;
    }

    let bare_last = total > 0 && !before.ends_with('\n');
    let replacement = block(&lines.new, terminator, end == total && bare_last);
    let separator = if lines.start > total && bare_last {
        terminator
    } else {
        ""
    };
    let bytes = before.len() - removed.len() + replacement.len() + separator.len();
    if bytes > EDIT_BYTES {
        return Err(ToolError::failed(
            "replacement exceeds 64 MiB; narrow the edit",
        ));
    }
    let mut after = String::with_capacity(bytes);
    after.push_str(&before[..start_byte]);
    after.push_str(separator);
    after.push_str(&replacement);
    after.push_str(&before[end_byte..]);

    let (title, annotation) = if removed.is_empty() {
        let count = replacement.lines().count();
        let where_ = match lines.start - 1 {
            0 => format!("at the top of {shown}"),
            after_line => format!("into {shown} after line {after_line}"),
        };
        (
            format!("Inserted {} {where_}", plural(count, "line")),
            plural(count, "line"),
        )
    } else {
        let mut title = format!("Edited {shown} lines {}-{}", lines.start, end);
        if end > lines.start {
            title.push_str(&format!(
                "; line {end} was {:?}",
                first_line(removed.lines().next_back().unwrap_or_default(), 32)
            ));
        }
        (title, format!("lines {}-{end}", lines.start))
    };
    let mut title = title;
    if let Some(note) = shift_note(&before, &after) {
        title.push_str(&format!("; {note}"));
    }
    let hunk = Hunk {
        line: Some(lines.start),
        old: strip_terminator(removed).to_string(),
        new: strip_terminator(&replacement).to_string(),
    };
    Ok(Applied {
        annotation,
        text: diff_summary(&title, &[hunk], 1, DIFF_BYTES),
        before,
        after,
    })
}

fn block(text: &str, terminator: &str, bare_end: bool) -> String {
    if text.is_empty() {
        return String::new();
    }
    let normalized = to_lf(text);
    let body = normalized.strip_suffix('\n').unwrap_or(&normalized);
    let rows: Vec<&str> = body.split('\n').collect();
    let mut out = String::new();
    for (index, row) in rows.iter().enumerate() {
        out.push_str(row);
        if !(bare_end && index + 1 == rows.len()) {
            out.push_str(terminator);
        }
    }
    out
}

fn check_line(shown: &str, number: usize, line: &str, expect: &str) -> Result<(), ToolError> {
    let current = strip_terminator(line);
    if expect.trim() == current.trim() {
        return Ok(());
    }
    Err(ToolError::failed(format!(
        "line {number} of {shown} is {current:?}, not {expect:?}; the file changed since you read \
         it, so read it again and redo the line numbers"
    )))
}

fn line_of(buffer: &str, at: usize) -> usize {
    1 + buffer[..at].matches('\n').count()
}

fn not_found(old: &str, shown: &str, buffer: &str) -> String {
    let Some((first, lines)) = fuzzy::closest(buffer, old) else {
        return format!("{old:?} does not occur in {shown}");
    };
    let mut message = format!(
        "{old:?} does not occur in {shown}; the closest lines are {first}-{}:",
        first + lines.len() - 1
    );
    for (offset, line) in lines.iter().enumerate() {
        message.push_str(&format!("\n  {}: {line}", first + offset));
    }
    message
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::args::testing::Fixture;

    fn validate(args: &Value) -> Result<(), ToolError> {
        decode::<Args>(args)?.plan().map(|_| ())
    }

    fn one(path: &str, old: &str, new: &str) -> Value {
        json!({"path": path, "edits": [{"old_string": old, "new_string": new}]})
    }

    fn range(path: &str, start: i64, end: i64, new: &str) -> Value {
        json!({"path": path, "start": start, "end": end, "new_string": new})
    }

    #[tokio::test]
    async fn an_edit_needs_exactly_one_match() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo\n");
        let out = fx.run(one("a.txt", "one", "three")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "three\ntwo\n");
        assert_eq!(out, "Edited a.txt\n@@ line 1 @@\n-one\n+three");

        let error = fx.run(one("a.txt", "missing", "x")).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "edit 1: \"missing\" does not occur in a.txt"
        );
        assert_eq!(fx.read("a.txt"), "three\ntwo\n");
    }

    #[tokio::test]
    async fn an_ambiguous_edit_is_refused_until_it_is_made_specific() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "a\na\n");
        let error = fx
            .run(one("a.txt", "a", "b"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("edit 1: \"a\" occurs 2 times in a.txt"),
            "{error}"
        );
        assert_eq!(fx.read("a.txt"), "a\na\n");

        fx.run(one("a.txt", "a\na", "b")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "b\n");

        fx.write("a.txt", "a\na\n");
        let mut args = one("a.txt", "a", "b");
        args["edits"][0]["replace_all"] = json!(true);
        fx.run(args).await.unwrap();
        assert_eq!(fx.read("a.txt"), "b\nb\n");
    }

    #[tokio::test]
    async fn an_edit_can_delete_and_must_say_something() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo\nthree\n");
        fx.run(one("a.txt", "two\n", "")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "one\nthree\n");

        assert!(validate(&one("a.txt", "", "x")).is_err());
        assert!(
            fx.run(one("a.txt", "", "x"))
                .await
                .unwrap_err()
                .to_string()
                .contains("must not be empty")
        );
        assert!(
            fx.run(one("a.txt", "one", "one"))
                .await
                .unwrap_err()
                .to_string()
                .contains("identical")
        );
        assert!(
            fx.run(one("missing.txt", "a", "b"))
                .await
                .unwrap_err()
                .kind()
                == Some(celeste_core::FailureKind::NotFound)
        );
    }

    #[tokio::test]
    async fn an_edit_follows_the_line_endings_of_the_file() {
        let fx = Fixture::new(Edit::new);
        fx.write("crlf.txt", "one\r\ntwo\r\n");
        fx.run(one("crlf.txt", "one\ntwo", "three\nfour"))
            .await
            .unwrap();
        assert_eq!(fx.read("crlf.txt"), "three\r\nfour\r\n");

        fx.write("lf.txt", "one\ntwo\n");
        fx.run(one("lf.txt", "one\r\ntwo", "three\r\nfour"))
            .await
            .unwrap();
        assert_eq!(fx.read("lf.txt"), "three\nfour\n");
    }

    #[tokio::test]
    async fn several_edits_apply_in_order() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo\n");
        let out = fx
            .run(json!({"path": "a.txt", "edits": [
                {"old_string": "one", "new_string": "three"},
                {"old_string": "three", "new_string": "four"},
            ]}))
            .await
            .unwrap();
        assert_eq!(fx.read("a.txt"), "four\ntwo\n");
        assert_eq!(
            out,
            "Edited a.txt (2 edits)\n@@ line 1 @@\n-one\n+three\n@@ line 1 @@\n-three\n+four"
        );
    }

    #[tokio::test]
    async fn a_failing_edit_leaves_the_file_alone() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo\n");
        let error = fx
            .run(json!({"path": "a.txt", "edits": [
                {"old_string": "one", "new_string": "three"},
                {"old_string": "missing", "new_string": "x"},
                {"old_string": "two", "new_string": "four"},
            ]}))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(error, "edit 2: \"missing\" does not occur in a.txt");
        assert_eq!(fx.read("a.txt"), "one\ntwo\n");
    }

    #[tokio::test]
    async fn each_edit_reports_the_lines_it_touched() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo\nthree\nfour\n");
        let out = fx
            .run(json!({"path": "a.txt", "edits": [
                {"old_string": "two", "new_string": "2"},
                {"old_string": "four", "new_string": "4"},
            ]}))
            .await
            .unwrap();
        assert_eq!(
            out,
            "Edited a.txt (2 edits)\n@@ line 2 @@\n-two\n+2\n@@ line 4 @@\n-four\n+4"
        );
    }

    #[test]
    fn the_arguments_must_name_a_change() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\n");
        let error = |args: Value| validate(&args).unwrap_err().to_string();

        let missing = error(json!({"path": "a.txt"}));
        assert!(missing.contains("edit needs a change"), "{missing}");
        assert!(missing.contains("\"edits\""), "{missing}");
        assert!(missing.contains("\"start\""), "{missing}");
        let empty = error(json!({"path": "a.txt", "edits": []}));
        assert!(empty.contains("edit needs a change"), "{empty}");

        let both = error(json!({
            "path": "a.txt",
            "edits": [{"old_string": "one", "new_string": "1"}],
            "start": 1,
            "new_string": "1",
        }));
        assert!(both.contains("not both"), "{both}");

        assert!(
            error(json!({"edits": [{"old_string": "one", "new_string": "2"}]}))
                .contains("missing field `path`")
        );
        assert!(
            error(json!({"path": "a.txt", "edits": [{"old_string": "one"}]}))
                .contains("missing field `new_string`")
        );
        assert!(error(json!({"path": "a.txt", "edits": 5})).contains("invalid type"));
        assert!(error(json!({"path": "a.txt", "edits": [{"old_string": "a", "new_string": "b", "all": true}]})).contains("unknown field"));

        assert!(
            error(json!({"path": "a.txt", "old_string": "one", "new_string": "2"}))
                .contains("unknown field")
        );
        assert_eq!(fx.read("a.txt"), "one\n");
    }

    #[tokio::test]
    async fn the_output_carries_what_was_written() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo\n");
        let out = fx.output(one("a.txt", "one", "three")).await.unwrap();
        assert_eq!(out.annotation.as_deref(), Some("1 edit"));
        assert_eq!(out.written, vec![fx.path("a.txt")]);
        assert_eq!(
            out.diff,
            Some(Diff {
                path: fx.path("a.txt"),
                before: "one\ntwo\n".to_string(),
                after: "three\ntwo\n".to_string(),
            })
        );
    }

    #[tokio::test]
    async fn an_edit_that_is_not_exact_still_applies_and_says_so() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.rs", "fn main() {\n    let x = 1;\n}\n");
        let out = fx
            .run(one("a.rs", "let x = 1;   ", "let x = 2;"))
            .await
            .unwrap();
        assert_eq!(fx.read("a.rs"), "fn main() {\n    let x = 2;\n}\n");
        assert_eq!(
            out,
            "Edited a.rs; edit 1 matched approximately, re-read a.rs before editing it again\n\
             @@ line 2 @@\n-    let x = 1;\n+    let x = 2;"
        );
    }

    #[tokio::test]
    async fn an_approximate_edit_can_replace_every_occurrence() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "  one\n  one\n");
        let mut args = one("a.txt", "one   ", "two");
        args["edits"][0]["replace_all"] = json!(true);
        fx.run(args).await.unwrap();
        assert_eq!(fx.read("a.txt"), "  two\n  two\n");
    }

    #[tokio::test]
    async fn an_approximate_edit_keeps_the_line_endings_of_the_file() {
        let fx = Fixture::new(Edit::new);
        fx.write("crlf.txt", "one\r\ntwo\r\n");
        fx.run(one("crlf.txt", "two   ", "2\n3\n")).await.unwrap();
        assert_eq!(fx.read("crlf.txt"), "one\r\n2\r\n3\r\n");
    }

    #[tokio::test]
    async fn an_ambiguous_edit_names_every_line_it_could_mean() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "a\nb\na\nb\n");
        let error = fx
            .run(one("a.txt", "a", "c"))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("occurs 2 times in a.txt (lines 1, 3)"),
            "{error}"
        );
        assert_eq!(fx.read("a.txt"), "a\nb\na\nb\n");
    }

    #[tokio::test]
    async fn an_edit_that_is_not_found_shows_the_closest_lines() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo\nthree\n");
        let error = fx
            .run(one("a.txt", "two\nthreee", "x"))
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            error,
            "edit 1: \"two\\nthreee\" does not occur in a.txt; the closest lines are 2-3:\n  2: two\n  3: three"
        );
        assert_eq!(fx.read("a.txt"), "one\ntwo\nthree\n");
    }

    #[tokio::test]
    async fn an_edit_that_adds_lines_says_which_lines_moved() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo\nthree\nfour\n");
        let out = fx.run(one("a.txt", "two\n", "2\n2b\n")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "one\n2\n2b\nthree\nfour\n");
        assert!(
            out.starts_with("Edited a.txt; lines after 2 shifted by +1"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_long_diff_is_cut_short() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo\nthree\n");
        let long = "1".repeat(4000);
        let out = fx
            .run(json!({"path": "a.txt", "edits": [
                {"old_string": "one", "new_string": long},
                {"old_string": "two", "new_string": "2"},
                {"old_string": "three", "new_string": "3"},
            ]}))
            .await
            .unwrap();
        assert!(out.ends_with("…3 edits not shown…"), "{out}");
        assert_eq!(fx.read("a.txt"), format!("{long}\n2\n3\n"));
    }

    #[tokio::test]
    async fn huge_replacements_are_rejected_before_writing() {
        let fx = Fixture::new(Edit::new);
        let before = "a".repeat(4096);
        fx.write("a.txt", &before);
        let args = json!({"path": "a.txt", "edits": [{"old_string": "a", "new_string": "b".repeat(16385), "replace_all":true}]});
        assert!(
            fx.run(args)
                .await
                .unwrap_err()
                .to_string()
                .contains("64 MiB")
        );
        assert_eq!(fx.read("a.txt"), before);
    }

    #[tokio::test]
    async fn a_large_result_does_not_attach_a_diff() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "a");
        let out = fx
            .output(one("a.txt", "a", &"b".repeat(DIFF_SOURCE_BYTES + 1)))
            .await
            .unwrap();
        assert!(out.diff.is_none());
        assert!(out.text.len() <= 4000);
    }

    const FIVE: &str = "one\ntwo\nthree\nfour\nfive\n";

    #[tokio::test]
    async fn a_range_of_lines_is_replaced() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", FIVE);
        let out = fx.run(range("a.txt", 2, 3, "2\n3\n")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "one\n2\n3\nfour\nfive\n");
        assert_eq!(
            out,
            "Edited a.txt lines 2-3; line 3 was \"three\"\n@@ line 2 @@\n-two\n-three\n+2\n+3"
        );
    }

    #[tokio::test]
    async fn an_empty_replacement_deletes_the_range() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", FIVE);
        fx.run(range("a.txt", 2, 4, "")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "one\nfive\n");
    }

    #[tokio::test]
    async fn a_range_of_one_line_says_which_line_it_was() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", FIVE);
        let out = fx
            .run(json!({"path": "a.txt", "start": 2, "new_string": "2", "expect": "two"}))
            .await
            .unwrap();
        assert_eq!(fx.read("a.txt"), "one\n2\nthree\nfour\nfive\n");
        assert_eq!(out, "Edited a.txt lines 2-2\n@@ line 2 @@\n-two\n+2");
    }

    #[tokio::test]
    async fn a_range_past_the_end_appends() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo\n");
        fx.run(range("a.txt", 3, 3, "three\n")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "one\ntwo\nthree\n");

        fx.write("empty.txt", "");
        let out = fx.run(range("empty.txt", 1, 1, "first\n")).await.unwrap();
        assert_eq!(fx.read("empty.txt"), "first\n");
        assert_eq!(
            out,
            "Inserted 1 line at the top of empty.txt\n@@ line 1 @@\n+first"
        );

        fx.write("empty.txt", "");
        fx.run(range("empty.txt", 1, 1, "first")).await.unwrap();
        assert_eq!(fx.read("empty.txt"), "first\n");

        fx.write("a.txt", FIVE);
        let out = fx.run(range("a.txt", 6, 6, "six\n")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "one\ntwo\nthree\nfour\nfive\nsix\n");
        assert_eq!(
            out,
            "Inserted 1 line into a.txt after line 5\n@@ line 6 @@\n+six"
        );

        let error = fx.run(range("a.txt", 8, 8, "x")).await.unwrap_err();
        assert_eq!(error.to_string(), "a.txt has 6 lines; there is no line 8");
        let error = fx.run(range("a.txt", 6, 9, "x")).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "a.txt has 6 lines; line 9 is past the end"
        );
    }

    #[tokio::test]
    async fn a_stale_line_number_is_refused() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", FIVE);
        fx.run(json!({"path": "a.txt", "start": 1, "new_string": "1", "expect": "one"}))
            .await
            .unwrap();

        let error = fx
            .run(json!({"path": "a.txt", "start": 2, "end": 2, "new_string": "3", "expect": "three"}),
            ).await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("line 2 of a.txt is \"two\", not \"three\""),
            "{error}"
        );
        assert_eq!(fx.read("a.txt"), "1\ntwo\nthree\nfour\nfive\n");
    }

    #[tokio::test]
    async fn expect_cannot_match_a_missing_line() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\n");
        let err = fx
            .run(json!({"path": "a.txt", "start": 2, "expect": "two", "new_string": "x"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no line 2"));
        assert_eq!(fx.read("a.txt"), "one\n");
    }

    #[tokio::test]
    async fn expect_is_compared_without_indentation() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "fn main() {\n    let x = 1;\n}\n");
        for expect in ["let x = 1;", "    let x = 1;", "let x = 1;   "] {
            fx.write("a.txt", "fn main() {\n    let x = 1;\n}\n");
            fx.run(json!({"path": "a.txt", "start": 2, "new_string": "    let x = 2;", "expect": expect}),
            ).await
            .unwrap();
            assert_eq!(
                fx.read("a.txt"),
                "fn main() {\n    let x = 2;\n}\n",
                "{expect}"
            );
        }
        assert!(
            validate(&json!({"path": "a.txt", "start": 1, "new_string": "x", "expect": "a\nb"}))
                .is_err()
        );
    }

    #[test]
    fn the_arguments_of_a_range_are_checked_before_it_runs() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", FIVE);
        let error = |args: Value| validate(&args).unwrap_err().to_string();

        assert!(error(json!({"path": "a.txt", "start": 0, "new_string": "x"})).contains("1-based"));
        assert!(
            error(json!({"path": "a.txt", "start": 3, "end": 2, "new_string": "x"}))
                .contains("\"end\" must not be before \"start\"")
        );
        assert!(error(json!({"path": "a.txt", "start": 2})).contains("needs \"new_string\""));
        assert!(
            error(json!({"path": "a.txt", "end": 2, "new_string": "x"}))
                .contains("needs a \"start\"")
        );
        assert!(validate(&range("a.txt", 1, 2, "x")).is_ok());

        assert!(
            validate(&json!({"path": "a.txt", "start": "1", "end": "2", "new_string": "x"}))
                .is_ok()
        );
        assert_eq!(fx.read("a.txt"), FIVE);
    }

    #[tokio::test]
    async fn a_trailing_newline_in_the_replacement_is_not_a_blank_line() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo\n");
        fx.run(range("a.txt", 2, 2, "two and a half\n"))
            .await
            .unwrap();
        assert_eq!(fx.read("a.txt"), "one\ntwo and a half\n");

        fx.write("a.txt", "one\n");
        fx.run(range("a.txt", 1, 1, "\n")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "\n");
    }

    #[tokio::test]
    async fn a_file_without_a_final_newline_keeps_none() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\ntwo");
        fx.run(range("a.txt", 3, 3, "three")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "one\ntwo\nthree");

        fx.run(range("a.txt", 1, 1, "1")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "1\ntwo\nthree");

        fx.run(range("a.txt", 3, 3, "")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "1\ntwo\n");
    }

    #[tokio::test]
    async fn a_range_keeps_the_line_endings_of_the_file() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", "one\r\ntwo\r\nthree\r\n");
        fx.run(range("a.txt", 2, 2, "2\n2b\n")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "one\r\n2\r\n2b\r\nthree\r\n");

        fx.run(range("a.txt", 1, 1, "1")).await.unwrap();
        assert_eq!(fx.read("a.txt"), "1\r\n2\r\n2b\r\nthree\r\n");
    }

    #[tokio::test]
    async fn a_range_carries_what_it_wrote() {
        let fx = Fixture::new(Edit::new);
        fx.write("a.txt", FIVE);
        let out = fx.output(range("a.txt", 2, 3, "2\n3\n")).await.unwrap();
        assert_eq!(out.annotation.as_deref(), Some("lines 2-3"));
        assert_eq!(out.written, vec![fx.path("a.txt")]);
        assert_eq!(
            out.diff,
            Some(Diff {
                path: fx.path("a.txt"),
                before: FIVE.to_string(),
                after: "one\n2\n3\nfour\nfive\n".to_string(),
            })
        );
    }
}
