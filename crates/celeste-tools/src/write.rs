use crate::text::DIFF_SOURCE_BYTES;
use crate::{Workspace, args::decode, schema, text::plural};
use async_trait::async_trait;
use celeste_core::{Diff, Tool, ToolContext, ToolError, ToolOutput, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Clone, Debug)]
pub struct Write {
    workspace: Workspace,
}

impl Write {
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    #[serde(alias = "file_path")]
    path: String,
    content: String,
}

#[async_trait]
impl Tool for Write {
    fn spec(&self) -> ToolSpec {
        let description = "Write content to a file, replacing what is there. Missing parent directories are \
            created. Prefer edit for changing part of a file that already exists: it leaves the rest \
            alone and says so when the text it was given does not match.";
        ToolSpec {
            name: "write".into(),
            description: description.into(),
            schema: schema(
                json!({
                    "path": {
                        "type": "string",
                        "description": self.workspace.path_description(),
                    },
                    "content": {"type": "string", "description": "The complete file content"},
                }),
                &["path", "content"],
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
            let before = workspace.read(&args.path).ok();
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let path = workspace.write_file(&args.path, &args.content)?;
            let mut output = ToolOutput::text(match &before {
                Some(text) => format!("Replaced {} ({} bytes before)", args.path, text.len()),
                None => format!("Wrote {}", args.path),
            });
            output.annotation = Some(plural(args.content.len(), "byte"));
            output.written = vec![path.clone()];
            output.diff = before
                .filter(|text| {
                    text.len() <= DIFF_SOURCE_BYTES && args.content.len() <= DIFF_SOURCE_BYTES
                })
                .map(|before| Diff {
                    path,
                    before,
                    after: args.content,
                });
            Ok(output)
        })
        .await
        .map_err(|err| ToolError::failed(err.to_string()))?
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::args::testing::Fixture;

    #[tokio::test]
    async fn a_new_file_is_written_with_its_parents() {
        let fx = Fixture::new(Write::new);
        assert_eq!(
            fx.run(json!({"path": "src/deep/a.rs", "content": "fn main() {}\n"}))
                .await
                .unwrap(),
            "Wrote src/deep/a.rs"
        );
        assert_eq!(fx.read("src/deep/a.rs"), "fn main() {}\n");
    }

    #[tokio::test]
    async fn an_existing_file_is_replaced_and_says_so() {
        let fx = Fixture::new(Write::new);
        fx.write("a.txt", "0123456789");
        assert_eq!(
            fx.run(json!({"path": "a.txt", "content": "new"}))
                .await
                .unwrap(),
            "Replaced a.txt (10 bytes before)"
        );
        assert_eq!(fx.read("a.txt"), "new");
    }

    #[tokio::test]
    async fn content_is_written_exactly_as_given() {
        let fx = Fixture::new(Write::new);
        let content = "one\r\ntwo\n\nno newline at the end";
        fx.run(json!({"path": "a.txt", "content": content}))
            .await
            .unwrap();
        assert_eq!(fx.read("a.txt"), content);
        fx.run(json!({"path": "empty.txt", "content": ""}))
            .await
            .unwrap();
        assert_eq!(fx.read("empty.txt"), "");
    }

    #[tokio::test]
    async fn the_output_carries_what_was_written() {
        let fx = Fixture::new(Write::new);
        fx.write("a.txt", "old");
        let replaced = fx
            .output(json!({"path": "a.txt", "content": "new"}))
            .await
            .unwrap();
        assert_eq!(replaced.annotation.as_deref(), Some("3 bytes"));
        assert_eq!(replaced.written, vec![fx.path("a.txt")]);
        assert_eq!(
            replaced.diff,
            Some(Diff {
                path: fx.path("a.txt"),
                before: "old".to_string(),
                after: "new".to_string(),
            })
        );

        let created = fx
            .output(json!({"path": "b.txt", "content": "new"}))
            .await
            .unwrap();
        assert_eq!(created.written, vec![fx.path("b.txt")]);
        assert_eq!(created.diff, None);

        fx.write("a.txt", &"x".repeat(DIFF_SOURCE_BYTES + 1));
        let big = fx
            .output(json!({"path": "a.txt", "content": "new"}))
            .await
            .unwrap();
        assert_eq!(big.text, "Replaced a.txt (1048577 bytes before)");
        assert_eq!(big.diff, None);
        let big_after = fx
            .output(json!({"path": "a.txt", "content": "x".repeat(DIFF_SOURCE_BYTES+1)}))
            .await
            .unwrap();
        assert_eq!(big_after.diff, None);
    }

    #[tokio::test]
    async fn cancellation_leaves_the_file_unchanged() {
        let fx = Fixture::new(Write::new);
        fx.write("a.txt", "old");
        fx.ctx.cancel.cancel();
        assert_eq!(
            fx.run(json!({"path": "a.txt", "content": "new"}))
                .await
                .unwrap_err(),
            ToolError::Cancelled
        );
        assert_eq!(fx.read("a.txt"), "old");
    }

    #[tokio::test]
    async fn what_cannot_be_written_is_explained() {
        let fx = Fixture::new(Write::new);
        fx.write("dir/file", "");
        assert!(fx.run(json!({"path": "dir","content":"x"})).await.is_err());
        assert!(
            fx.run(json!({"path": "dir/file", "content": 1}))
                .await
                .is_err()
        );
        assert!(fx.run(json!({"path": "a.txt"})).await.is_err());
        assert!(
            fx.run(json!({"path": "a.txt", "content": "x", "append": true}))
                .await
                .is_err()
        );
        assert!(fx.run(json!({"path": "", "content": "x"})).await.is_err());
    }
}
